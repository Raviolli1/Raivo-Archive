"""Multi-format source adapter binding JSONL, Parquet, CSV, and SQLite inputs
onto canonical DuckDB views with safe column reconciliation.
"""

from __future__ import annotations

import sqlite3
from pathlib import Path
from typing import Sequence

import duckdb

# Canonical raw schemas expected by `02_ingest.sql` and `03_score.sql`.
CATALOG_SCHEMA: list[tuple[str, str]] = [
    ("source_record_id", "VARCHAR"),
    ("collection", "VARCHAR"),
    ("file_sha256", "VARCHAR"),
    ("file_md5", "VARCHAR"),
    ("isbn", "VARCHAR"),
    ("doi", "VARCHAR"),
    ("ol_work_id", "VARCHAR"),
    ("title", "VARCHAR"),
    ("author", "VARCHAR"),
    ("language", "VARCHAR"),
    ("year", "INTEGER"),
    ("format", "VARCHAR"),
    ("filesize", "BIGINT"),
    ("page_count", "INTEGER"),
    ("doc_type", "VARCHAR"),
    ("subjects", "VARCHAR"),
    ("oa_pdf_url", "VARCHAR"),
]

# Common real-world aliases mapped automatically onto canonical catalog columns.
CATALOG_COLUMN_ALIASES: dict[str, tuple[str, ...]] = {
    "source_record_id": ("source_record_id", "id", "record_id", "aacid"),
    "collection": ("collection", "source", "dataset"),
    "file_sha256": ("file_sha256", "sha256"),
    "file_md5": ("file_md5", "md5"),
    "isbn": ("isbn", "isbn13", "isbn10", "identifier"),
    "doi": ("doi",),
    "ol_work_id": ("ol_work_id", "openlibrary_work_id", "work_key"),
    "title": ("title",),
    "author": ("author", "authors"),
    "language": ("language", "lang"),
    "year": ("year", "publication_year", "pub_year"),
    "format": ("format", "extension", "ext"),
    "filesize": ("filesize", "size", "file_size", "bytes"),
    "page_count": ("page_count", "pages", "pages_in_file"),
    "doc_type": ("doc_type", "type", "content_type"),
    "subjects": ("subjects", "topic", "topics", "tags"),
    "oa_pdf_url": ("oa_pdf_url", "pdf_url", "open_access_url"),
}

OPENLIBRARY_SCHEMA: list[tuple[str, str]] = [
    ("isbn", "VARCHAR"),
    ("ol_work_id", "VARCHAR"),
    ("want_to_read", "BIGINT"),
    ("already_read", "BIGINT"),
    ("edition_count", "BIGINT"),
    ("library_holdings", "BIGINT"),
]

OPENSYLLABUS_SCHEMA: list[tuple[str, str]] = [
    ("isbn", "VARCHAR"),
    ("title", "VARCHAR"),
    ("author", "VARCHAR"),
    ("syllabus_count", "BIGINT"),
    ("syllabus_score", "DOUBLE"),
]

WIKIDATA_SCHEMA: list[tuple[str, str]] = [
    ("isbn", "VARCHAR"),
    ("doi", "VARCHAR"),
    ("wiki_citation_count", "BIGINT"),
    ("sitelinks_count", "BIGINT"),
]

OPENALEX_SCHEMA: list[tuple[str, str]] = [
    ("doi", "VARCHAR"),
    ("citation_count", "BIGINT"),
    ("is_oa", "BOOLEAN"),
    ("oa_pdf_url", "VARCHAR"),
    ("fwci", "DOUBLE"),
]

CONTAINER_OFFSETS_SCHEMA: list[tuple[str, str]] = [
    ("file_sha256", "VARCHAR"),
    ("file_md5", "VARCHAR"),
    ("bt2_merkle_root", "VARCHAR"),
    ("v1_infohash", "VARCHAR"),
    ("v2_infohash", "VARCHAR"),
    ("torrent_name", "VARCHAR"),
    ("torrent_file_index", "UINTEGER"),
    ("torrent_file_path", "VARCHAR"),
    ("inner_path", "VARCHAR"),
    ("container_type", "UTINYINT"),
    ("piece_length", "UINTEGER"),
    ("torrent_total_length", "UBIGINT"),
    ("start_piece", "UINTEGER"),
    ("end_piece", "UINTEGER"),
    ("piece_sha1_blob", "BLOB"),
    ("global_byte_offset", "UBIGINT"),
    ("intra_piece_offset", "UINTEGER"),
    ("container_byte_offset", "UBIGINT"),
    ("byte_length", "UBIGINT"),
    ("uncompressed_length", "UBIGINT"),
    ("compression_flag", "UTINYINT"),
    ("raw_compression_method", "USMALLINT"),
    ("crc32", "UINTEGER"),
    ("local_header_offset", "UBIGINT"),
]


def _sql_quote(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def _sql_ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def _detect_format(path_spec: str) -> str:
    lower = path_spec.lower()
    for ext in (".parquet", ".pq"):
        if lower.endswith(ext):
            return "parquet"
    for ext in (".jsonl", ".ndjson", ".json", ".jsonl.gz", ".jsonl.zst", ".ndjson.gz", ".ndjson.zst"):
        if lower.endswith(ext):
            return "json"
    for ext in (".csv", ".tsv", ".csv.gz", ".tsv.gz", ".csv.zst"):
        if lower.endswith(ext):
            return "csv"
    for ext in (".sqlite", ".sqlite3", ".db"):
        if lower.endswith(ext):
            return "sqlite"
    raise ValueError(f"Unsupported input file extension for '{path_spec}'")


def _create_empty_view(
    con: duckdb.DuckDBPyConnection,
    view_name: str,
    schema: Sequence[tuple[str, str]],
) -> None:
    cols = ", ".join(f"CAST(NULL AS {dtype}) AS {_sql_ident(col)}" for col, dtype in schema)
    con.execute(f"CREATE OR REPLACE TEMP VIEW {_sql_ident(view_name)} AS SELECT {cols} WHERE FALSE")


def _source_relation_sql(
    con: duckdb.DuckDBPyConnection,
    path_spec: str,
    sqlite_table: str | None = None,
    staging_prefix: str = "src",
) -> str:
    fmt = _detect_format(path_spec)
    quoted = _sql_quote(path_spec)
    if fmt == "parquet":
        return f"read_parquet({quoted}, union_by_name=true)"
    if fmt == "json":
        return f"read_json_auto({quoted}, union_by_name=true, maximum_object_size=67108864)"
    if fmt == "csv":
        return f"read_csv_auto({quoted}, union_by_name=true, all_varchar=false)"
    if fmt == "sqlite":
        # Stream SQLite table via Python stdlib sqlite3 -> bounded Arrow batches -> DuckDB temp table
        # so multi-million-row SQLite dumps never OOM via fetchall() and work offline without sqlite_scanner.
        db_path = Path(path_spec)
        if not db_path.is_file():
            raise FileNotFoundError(f"SQLite database not found: {db_path}")
        import pyarrow as pa

        tbl_name = f"_sqlite_{staging_prefix}"
        batch_reg = f"_sqlite_batch_{staging_prefix}"
        scon = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
        try:
            cur = scon.cursor()
            if sqlite_table is None:
                tables = [
                    r[0]
                    for r in cur.execute(
                        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'"
                    ).fetchall()
                ]
                if not tables:
                    raise ValueError(f"No user tables found in SQLite DB: {db_path}")
                table_name = tables[0]
            else:
                table_name = sqlite_table

            info_rows = cur.execute(f"PRAGMA table_info({_sql_ident(table_name)})").fetchall()
            if not info_rows:
                raise ValueError(f"Table '{table_name}' not found or has no columns in SQLite DB: {db_path}")

            col_specs = [(row[1], _sqlite_duckdb_type(row[2])) for row in info_rows]
            col_defs = ", ".join(f"{_sql_ident(name)} {dtype}" for name, dtype in col_specs)
            con.execute(f"CREATE OR REPLACE TEMP TABLE {_sql_ident(tbl_name)} ({col_defs})")

            select_cols = ", ".join(_sql_ident(name) for name, _ in col_specs)
            insert_cols = ", ".join(
                f"CAST({_sql_ident(name)} AS BLOB)"
                if dtype == "BLOB"
                else f"TRY_CAST({_sql_ident(name)} AS {dtype})"
                for name, dtype in col_specs
            )
            cur.execute(f"SELECT {select_cols} FROM {_sql_ident(table_name)}")

            while True:
                rows = cur.fetchmany(SQLITE_FETCH_BATCH_SIZE)
                if not rows:
                    break
                columns = {
                    name: _coerce_sqlite_column(
                        [row[i] for row in rows], dtype, pa
                    )
                    for i, (name, dtype) in enumerate(col_specs)
                }
                batch_table = pa.table(columns)
                con.register(batch_reg, batch_table)
                try:
                    con.execute(
                        f"INSERT INTO {_sql_ident(tbl_name)} SELECT {insert_cols} FROM {_sql_ident(batch_reg)}"
                    )
                finally:
                    con.unregister(batch_reg)
        finally:
            scon.close()

        return _sql_ident(tbl_name)
    raise AssertionError(f"Unhandled format: {fmt}")


SQLITE_FETCH_BATCH_SIZE = 50_000


def _sqlite_duckdb_type(declared_type: str | None) -> str:
    upper = (declared_type or "").upper()
    if "BLOB" in upper:
        return "BLOB"
    if any(tok in upper for tok in ("REAL", "FLOA", "DOUB")):
        return "DOUBLE"
    if "INT" in upper:
        return "BIGINT"
    return "VARCHAR"


def _coerce_sqlite_column(values: list[object], duckdb_type: str, pa_mod: object) -> object:
    if duckdb_type == "BLOB":
        coerced = [
            None
            if v is None
            else (bytes(v) if isinstance(v, (bytes, bytearray, memoryview)) else str(v).encode("utf-8"))
            for v in values
        ]
        return pa_mod.array(coerced, type=pa_mod.binary())
    if duckdb_type == "BIGINT" and all(v is None or (isinstance(v, int) and not isinstance(v, bool)) for v in values):
        return pa_mod.array(values, type=pa_mod.int64())
    if duckdb_type == "DOUBLE" and all(v is None or isinstance(v, (int, float)) for v in values):
        return pa_mod.array(
            [None if v is None else float(v) for v in values],
            type=pa_mod.float64(),
        )
    coerced_str = [
        None
        if v is None
        else (v.decode("utf-8", errors="replace") if isinstance(v, (bytes, bytearray)) else str(v))
        for v in values
    ]
    return pa_mod.array(coerced_str, type=pa_mod.string())


def _reconcile_view(
    con: duckdb.DuckDBPyConnection,
    raw_relation_sql: str,
    target_view: str,
    schema: Sequence[tuple[str, str]],
    aliases: dict[str, tuple[str, ...]] | None = None,
) -> None:
    """Projects a raw source relation onto `schema`, resolving aliases and filling missing columns with NULL."""
    desc = con.execute(f"DESCRIBE SELECT * FROM {raw_relation_sql}").fetchall()
    available = {row[0].lower(): row[0] for row in desc}

    select_exprs: list[str] = []
    for canonical, dtype in schema:
        candidates = aliases.get(canonical, (canonical,)) if aliases else (canonical,)
        matched: str | None = None
        for cand in candidates:
            if cand.lower() in available:
                matched = available[cand.lower()]
                break
        if matched is not None:
            if dtype in ("BLOB",):
                select_exprs.append(f"CAST({_sql_ident(matched)} AS {dtype}) AS {_sql_ident(canonical)}")
            else:
                select_exprs.append(
                    f"TRY_CAST({_sql_ident(matched)} AS {dtype}) AS {_sql_ident(canonical)}"
                )
        else:
            select_exprs.append(f"CAST(NULL AS {dtype}) AS {_sql_ident(canonical)}")

    sql = f"CREATE OR REPLACE TEMP VIEW {_sql_ident(target_view)} AS SELECT {', '.join(select_exprs)} FROM {raw_relation_sql}"
    con.execute(sql)


def register_catalog_sources(
    con: duckdb.DuckDBPyConnection,
    catalog_paths: Sequence[str],
    sqlite_table: str | None = None,
) -> None:
    """Registers one or more heterogeneous catalog inputs unified into `raw_catalog`."""
    if not catalog_paths:
        raise ValueError("At least one catalog input path is required")

    part_views: list[str] = []
    for idx, path_spec in enumerate(catalog_paths):
        part_name = f"_raw_catalog_part_{idx}"
        rel_sql = _source_relation_sql(con, path_spec, sqlite_table=sqlite_table, staging_prefix=f"cat_{idx}")
        _reconcile_view(con, rel_sql, part_name, CATALOG_SCHEMA, aliases=CATALOG_COLUMN_ALIASES)
        part_views.append(f"SELECT * FROM {_sql_ident(part_name)}")

    union_sql = " UNION ALL ".join(part_views)
    con.execute(f"CREATE OR REPLACE TEMP VIEW raw_catalog AS {union_sql}")


def register_optional_source(
    con: duckdb.DuckDBPyConnection,
    view_name: str,
    path_spec: str | None,
    schema: Sequence[tuple[str, str]],
) -> None:
    """Registers an optional Parquet/JSONL/CSV/SQLite dataset or an empty typed fallback view."""
    if path_spec is None:
        _create_empty_view(con, view_name, schema)
        return
    rel_sql = _source_relation_sql(con, path_spec, staging_prefix=view_name)
    _reconcile_view(con, rel_sql, view_name, schema)
