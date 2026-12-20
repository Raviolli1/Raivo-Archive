"""Command-line entrypoint (`distill-catalog`) for Phase 1 Core Library distillation."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Sequence

from .config import PipelineInputs, load_config
from .runner import run_pipeline


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="distill-catalog",
        description=(
            "Out-of-core DuckDB pipeline for normalizing bibliographic catalogs, "
            "deduplicating editions, scoring human demand and file quality, "
            "joining container byte-offsets, and emitting core_manifest.parquet."
        ),
    )
    parser.add_argument(
        "--catalog",
        action="append",
        required=True,
        help="Input catalog file or glob (.parquet, .jsonl[.gz|.zst], .csv, .sqlite). Repeatable.",
    )
    parser.add_argument(
        "--catalog-sqlite-table",
        default=None,
        help="Table name to read when a --catalog input is a SQLite database (defaults to first table).",
    )
    parser.add_argument("--openlibrary", default=None, help="OpenLibrary demand dataset path/glob.")
    parser.add_argument("--opensyllabus", default=None, help="Open Syllabus demand dataset path/glob.")
    parser.add_argument("--wikidata", default=None, help="Wikidata citation dataset path/glob.")
    parser.add_argument("--openalex", default=None, help="OpenAlex DOI citation dataset path/glob.")
    parser.add_argument(
        "--container-offsets",
        default=None,
        help="Parquet output produced by Rust `container-indexer`.",
    )
    parser.add_argument(
        "--config",
        type=Path,
        default=None,
        help="Optional TOML curation config (defaults to built-in 20 TB Core Library profile).",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        required=True,
        help="Directory for core_manifest.parquet, work_clusters.parquet, and distillation_stats.json.",
    )
    parser.add_argument(
        "--budget-tb",
        type=float,
        default=None,
        help="Override target Core Library byte budget in decimal terabytes (e.g. 20.0).",
    )
    parser.add_argument(
        "--budget-bytes",
        type=int,
        default=None,
        help="Override target Core Library byte budget in exact bytes.",
    )
    parser.add_argument(
        "--min-demand-score",
        type=float,
        default=None,
        help="Override minimum work demand score required for inclusion.",
    )
    parser.add_argument(
        "--min-paper-citations",
        type=int,
        default=None,
        help="Override OpenAlex minimum citation threshold for non-OA DOI papers.",
    )
    parser.add_argument(
        "--memory-limit",
        default=None,
        help="DuckDB memory limit (e.g. '24GB', '8GB').",
    )
    parser.add_argument(
        "--threads",
        type=int,
        default=None,
        help="DuckDB worker thread count.",
    )
    parser.add_argument(
        "--temp-dir",
        type=Path,
        default=None,
        help="Spill directory for out-of-core DuckDB temporary files (use NVMe SSD).",
    )
    parser.add_argument(
        "--duckdb-file",
        type=Path,
        default=None,
        help="Optional persistent DuckDB database file for post-run inspection.",
    )
    parser.add_argument(
        "--keep-staged",
        action="store_true",
        help="Also export normalized intermediate Parquet tables under <output-dir>/staged/.",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    cfg = load_config(args.config)
    if args.budget_bytes is not None:
        cfg.budget.target_budget_bytes = args.budget_bytes
    elif args.budget_tb is not None:
        cfg.budget.target_budget_bytes = int(args.budget_tb * 1_000_000_000_000)
    if args.min_demand_score is not None:
        cfg.filters.min_demand_score = args.min_demand_score
    if args.min_paper_citations is not None:
        cfg.filters.min_paper_citations = args.min_paper_citations
    if args.memory_limit is not None:
        cfg.runtime.memory_limit = args.memory_limit
    if args.threads is not None:
        cfg.runtime.threads = args.threads
    if args.temp_dir is not None:
        cfg.runtime.temp_directory = args.temp_dir

    inputs = PipelineInputs(
        catalog_paths=list(args.catalog),
        catalog_sqlite_table=args.catalog_sqlite_table,
        openlibrary_path=args.openlibrary,
        opensyllabus_path=args.opensyllabus,
        wikidata_path=args.wikidata,
        openalex_path=args.openalex,
        container_offsets_path=args.container_offsets,
        output_dir=args.output_dir,
        keep_staged=args.keep_staged,
        duckdb_path=args.duckdb_file,
    )

    result = run_pipeline(inputs, cfg)
    print(json.dumps(result.stats, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
