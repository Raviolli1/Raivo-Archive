"""Regression tests for DuckDB scoring edge cases and batched SQLite streaming."""

from __future__ import annotations

import sqlite3
from pathlib import Path

import duckdb

from curation_pipeline import sources

SQL_DIR = Path(__file__).resolve().parents[1] / "sql"


def test_score_handles_inverted_piece_span_and_missing_identities() -> None:
    con = duckdb.connect(":memory:")
    try:
        con.execute((SQL_DIR / "01_macros.sql").read_text(encoding="utf-8"))
        con.execute("SET VARIABLE cfg_target_budget_bytes = 100000000;")
        con.execute("SET VARIABLE cfg_max_files_per_work = 1;")
        con.execute("SET VARIABLE cfg_min_filesize_bytes = 100;")
        con.execute("SET VARIABLE cfg_max_filesize_bytes = 100000000;")
        con.execute("SET VARIABLE cfg_min_paper_citations = 10;")
        con.execute("SET VARIABLE cfg_min_demand_score = 0.0;")
        con.execute("SET VARIABLE cfg_w_syllabus = 5.0;")
        con.execute("SET VARIABLE cfg_w_openalex = 3.0;")
        con.execute("SET VARIABLE cfg_w_openlibrary = 2.5;")
        con.execute("SET VARIABLE cfg_w_wikidata = 2.0;")
        con.execute("SET VARIABLE cfg_w_oa_bonus = 0.5;")
        con.execute("SET VARIABLE cfg_w_quality_tiebreak = 0.15;")

        # Empty optional demand sources
        sources.register_optional_source(con, "raw_openlibrary", None, sources.OPENLIBRARY_SCHEMA)
        sources.register_optional_source(con, "raw_opensyllabus", None, sources.OPENSYLLABUS_SCHEMA)
        sources.register_optional_source(con, "raw_wikidata", None, sources.WIKIDATA_SCHEMA)
        sources.register_optional_source(con, "raw_openalex", None, sources.OPENALEX_SCHEMA)

        # Two rows with NULL/blank sha256, md5, and source_record_id MUST NOT collapse together.
        con.execute(
            """
            CREATE TEMP TABLE raw_catalog AS
            SELECT * FROM (VALUES
                (NULL::VARCHAR, 'c1', NULL::VARCHAR, NULL::VARCHAR, NULL::VARCHAR, NULL::VARCHAR, NULL::VARCHAR,
                 'First Anonymous Book', 'Author A', 'en', 2020, 'epub', 500000::BIGINT, 200, 'book', 'fiction', NULL::VARCHAR),
                ('   ', 'c1', '', '  ', NULL::VARCHAR, NULL::VARCHAR, NULL::VARCHAR,
                 'Second Anonymous Book', 'Author B', 'en', 2021, 'epub', 500000::BIGINT, 210, 'book', 'fiction', NULL::VARCHAR)
            ) AS t(source_record_id, collection, file_sha256, file_md5, isbn, doi, ol_work_id,
                   title, author, language, year, format, filesize, page_count, doc_type, subjects, oa_pdf_url)
            """
        )

        # Inverted unsigned piece span (end_piece < start_piece) MUST NOT crash with underflow.
        con.execute(
            """
            CREATE TEMP TABLE raw_container_offsets AS
            SELECT
                'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'::VARCHAR AS file_sha256,
                'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'::VARCHAR AS file_md5,
                NULL::VARCHAR AS bt2_merkle_root,
                '1111111111111111111111111111111111111111'::VARCHAR AS v1_infohash,
                NULL::VARCHAR AS v2_infohash,
                'bad-span.torrent'::VARCHAR AS torrent_name,
                0::UINTEGER AS torrent_file_index,
                'bad.tar'::VARCHAR AS torrent_file_path,
                'book.epub'::VARCHAR AS inner_path,
                1::UTINYINT AS container_type,
                65536::UINTEGER AS piece_length,
                1048576::UBIGINT AS torrent_total_length,
                10::UINTEGER AS start_piece,
                2::UINTEGER AS end_piece,
                NULL::BLOB AS piece_sha1_blob,
                0::UBIGINT AS global_byte_offset,
                0::UINTEGER AS intra_piece_offset,
                0::UBIGINT AS container_byte_offset,
                500000::UBIGINT AS byte_length,
                500000::UBIGINT AS uncompressed_length,
                0::UTINYINT AS compression_flag,
                0::USMALLINT AS raw_compression_method,
                0::UINTEGER AS crc32,
                0::UBIGINT AS local_header_offset
            """
        )

        con.execute("CREATE TEMP TABLE excluded_collections (collection VARCHAR);")
        con.execute((SQL_DIR / "02_ingest.sql").read_text(encoding="utf-8"))
        con.execute((SQL_DIR / "03_score.sql").read_text(encoding="utf-8"))

        identities = con.execute("SELECT file_identity, title FROM deduped_files ORDER BY title").fetchall()
        assert len(identities) == 2
        assert identities[0][0].startswith("anon:")
        assert identities[1][0].startswith("anon:")
        assert identities[0][0] != identities[1][0]
    finally:
        con.close()


def test_sqlite_source_streams_across_multiple_batches(tmp_path: Path, monkeypatch) -> None:
    db_path = tmp_path / "books.sqlite"
    scon = sqlite3.connect(db_path)
    try:
        scon.execute("CREATE TABLE items (id INTEGER, title TEXT, size_bytes INTEGER, ratio REAL, raw BLOB)")
        rows = [
            (i, f"Title {i}", "not-an-int" if i == 3 else 1000 + i, 1.5 + i * 0.1, b"\x01\x02")
            for i in range(12)
        ]
        scon.executemany("INSERT INTO items VALUES (?, ?, ?, ?, ?)", rows)
        scon.commit()
    finally:
        scon.close()

    monkeypatch.setattr(sources, "SQLITE_FETCH_BATCH_SIZE", 5)
    con = duckdb.connect(":memory:")
    try:
        rel_sql = sources._source_relation_sql(con, str(db_path), sqlite_table="items", staging_prefix="t")
        count, non_null_sizes, blob_val = con.execute(
            f"SELECT count(*), count(size_bytes), min(raw) FROM {rel_sql}"
        ).fetchone()
        assert count == 12
        assert non_null_sizes == 11
        assert blob_val == b"\x01\x02"
    finally:
        con.close()
