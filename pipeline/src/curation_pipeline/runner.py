"""Out-of-core DuckDB execution orchestrator for Phase 1 curation & distillation."""

from __future__ import annotations

import json
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import duckdb

from .config import CurationConfig, PipelineInputs
from .sources import (
    CONTAINER_OFFSETS_SCHEMA,
    OPENALEX_SCHEMA,
    OPENLIBRARY_SCHEMA,
    OPENSYLLABUS_SCHEMA,
    WIKIDATA_SCHEMA,
    register_catalog_sources,
    register_optional_source,
)

SQL_DIR = Path(__file__).resolve().parents[2] / "sql"


@dataclass(slots=True)
class DistillationResult:
    core_manifest_path: Path
    work_clusters_path: Path
    stats_path: Path
    stats: dict[str, Any]


def _sql_quote(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def _configure_duckdb(con: duckdb.DuckDBPyConnection, cfg: CurationConfig) -> None:
    con.execute(f"SET memory_limit = {_sql_quote(cfg.runtime.memory_limit)}")
    if cfg.runtime.threads > 0:
        con.execute(f"SET threads = {int(cfg.runtime.threads)}")
    if cfg.runtime.temp_directory is not None:
        cfg.runtime.temp_directory.mkdir(parents=True, exist_ok=True)
        con.execute(f"SET temp_directory = {_sql_quote(str(cfg.runtime.temp_directory))}")
    preserve = "true" if cfg.runtime.preserve_insertion_order else "false"
    con.execute(f"SET preserve_insertion_order = {preserve}")

    # Bind parameterized curation variables read by `03_score.sql`.
    con.execute(f"SET VARIABLE cfg_target_budget_bytes = {int(cfg.budget.target_budget_bytes)}::BIGINT")
    con.execute(f"SET VARIABLE cfg_max_files_per_work = {int(cfg.budget.max_files_per_work)}::INTEGER")
    con.execute(f"SET VARIABLE cfg_min_filesize_bytes = {int(cfg.filters.min_filesize_bytes)}::BIGINT")
    con.execute(f"SET VARIABLE cfg_max_filesize_bytes = {int(cfg.filters.max_filesize_bytes)}::BIGINT")
    con.execute(f"SET VARIABLE cfg_min_paper_citations = {int(cfg.filters.min_paper_citations)}::BIGINT")
    con.execute(f"SET VARIABLE cfg_min_demand_score = {float(cfg.filters.min_demand_score)}::DOUBLE")
    con.execute(f"SET VARIABLE cfg_w_syllabus = {float(cfg.weights.w_syllabus)}::DOUBLE")
    con.execute(f"SET VARIABLE cfg_w_openalex = {float(cfg.weights.w_openalex)}::DOUBLE")
    con.execute(f"SET VARIABLE cfg_w_openlibrary = {float(cfg.weights.w_openlibrary)}::DOUBLE")
    con.execute(f"SET VARIABLE cfg_w_wikidata = {float(cfg.weights.w_wikidata)}::DOUBLE")
    con.execute(f"SET VARIABLE cfg_w_oa_bonus = {float(cfg.weights.w_oa_bonus)}::DOUBLE")
    con.execute(f"SET VARIABLE cfg_w_quality_tiebreak = {float(cfg.weights.w_quality_tiebreak)}::DOUBLE")

    con.execute("CREATE OR REPLACE TEMP TABLE excluded_collections (collection VARCHAR)")
    if cfg.filters.excluded_collections:
        con.executemany(
            "INSERT INTO excluded_collections VALUES (?)",
            [(c,) for c in cfg.filters.excluded_collections],
        )


def _execute_sql_file(con: duckdb.DuckDBPyConnection, filename: str) -> None:
    sql_path = SQL_DIR / filename
    if not sql_path.is_file():
        raise FileNotFoundError(f"Missing pipeline SQL script: {sql_path}")
    con.execute(sql_path.read_text(encoding="utf-8"))


def _copy_parquet(con: duckdb.DuckDBPyConnection, table_name: str, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    con.execute(
        f"COPY {table_name} TO {_sql_quote(str(dest))} (FORMAT PARQUET, COMPRESSION ZSTD)"
    )


def _collect_stats(con: duckdb.DuckDBPyConnection, cfg: CurationConfig, elapsed_s: float) -> dict[str, Any]:
    raw_rows = con.execute("SELECT count(*) FROM raw_catalog").fetchone()[0]
    staged_rows = con.execute("SELECT count(*) FROM staged_catalog").fetchone()[0]
    deduped_rows = con.execute("SELECT count(*) FROM deduped_files").fetchone()[0]
    total_works = con.execute("SELECT count(*) FROM work_clusters").fetchone()[0]
    core_summary = con.execute(
        """
        SELECT
            count(*)                                               AS selected_files,
            count(DISTINCT work_cluster_id)                        AS selected_works,
            coalesce(sum(filesize), 0)                             AS total_bytes,
            coalesce(sum(CASE WHEN has_container_offset THEN 1 ELSE 0 END), 0) AS indexed_files,
            coalesce(sum(CASE WHEN is_stem THEN 1 ELSE 0 END), 0)  AS stem_files,
            coalesce(sum(CASE WHEN NOT is_stem THEN 1 ELSE 0 END), 0) AS prose_files,
            coalesce(sum(CASE WHEN oa_pdf_url IS NOT NULL THEN 1 ELSE 0 END), 0) AS oa_webseed_files
        FROM core_manifest
        """
    ).fetchone()

    format_rows = con.execute(
        """
        SELECT format, count(*) AS cnt, coalesce(sum(filesize), 0) AS bytes
        FROM core_manifest
        GROUP BY format
        ORDER BY cnt DESC, format ASC
        """
    ).fetchall()

    selected_files = int(core_summary[0])
    total_bytes = int(core_summary[2])
    indexed_files = int(core_summary[3])

    return {
        "elapsed_seconds": round(elapsed_s, 3),
        "budget_bytes": cfg.budget.target_budget_bytes,
        "input_catalog_rows": int(raw_rows),
        "after_collection_filter_rows": int(staged_rows),
        "excluded_by_collection_rows": int(raw_rows - staged_rows),
        "unique_eligible_files": int(deduped_rows),
        "total_work_clusters": int(total_works),
        "selected_core_files": selected_files,
        "selected_core_works": int(core_summary[1]),
        "selected_total_bytes": total_bytes,
        "selected_total_gb": round(total_bytes / 1_000_000_000, 6),
        "selected_total_tb": round(total_bytes / 1_000_000_000_000, 6),
        "container_indexed_files": indexed_files,
        "container_indexed_ratio": round(indexed_files / selected_files, 4) if selected_files else 0.0,
        "stem_files": int(core_summary[4]),
        "prose_files": int(core_summary[5]),
        "oa_webseed_files": int(core_summary[6]),
        "formats": {
            fmt: {"files": int(cnt), "bytes": int(b)} for fmt, cnt, b in format_rows
        },
    }


def run_pipeline(inputs: PipelineInputs, cfg: CurationConfig) -> DistillationResult:
    """Executes the full Phase 1 ingestion, clustering, scoring, and Parquet export pipeline."""
    cfg.validate()
    t0 = time.monotonic()

    inputs.output_dir.mkdir(parents=True, exist_ok=True)
    db_target = str(inputs.duckdb_path) if inputs.duckdb_path else ":memory:"
    con = duckdb.connect(database=db_target)
    try:
        _configure_duckdb(con, cfg)

        register_catalog_sources(con, inputs.catalog_paths, sqlite_table=inputs.catalog_sqlite_table)
        register_optional_source(con, "raw_openlibrary", inputs.openlibrary_path, OPENLIBRARY_SCHEMA)
        register_optional_source(con, "raw_opensyllabus", inputs.opensyllabus_path, OPENSYLLABUS_SCHEMA)
        register_optional_source(con, "raw_wikidata", inputs.wikidata_path, WIKIDATA_SCHEMA)
        register_optional_source(con, "raw_openalex", inputs.openalex_path, OPENALEX_SCHEMA)
        register_optional_source(
            con, "raw_container_offsets", inputs.container_offsets_path, CONTAINER_OFFSETS_SCHEMA
        )

        _execute_sql_file(con, "01_macros.sql")
        _execute_sql_file(con, "02_ingest.sql")
        _execute_sql_file(con, "03_score.sql")

        core_manifest_path = inputs.output_dir / "core_manifest.parquet"
        work_clusters_path = inputs.output_dir / "work_clusters.parquet"
        stats_path = inputs.output_dir / "distillation_stats.json"

        _copy_parquet(con, "core_manifest", core_manifest_path)
        _copy_parquet(con, "work_clusters", work_clusters_path)

        if inputs.keep_staged:
            staged_dir = inputs.output_dir / "staged"
            for tbl in (
                "staged_catalog",
                "staged_openlibrary",
                "staged_opensyllabus",
                "staged_wikidata",
                "staged_openalex",
            ):
                _copy_parquet(con, tbl, staged_dir / f"{tbl}.parquet")

        stats = _collect_stats(con, cfg, time.monotonic() - t0)
        stats_path.write_text(json.dumps(stats, indent=2) + "\n", encoding="utf-8")

        return DistillationResult(
            core_manifest_path=core_manifest_path,
            work_clusters_path=work_clusters_path,
            stats_path=stats_path,
            stats=stats,
        )
    finally:
        con.close()
