"""End-to-end tests for Phase 1 curation, deduplication, scoring, budget capping,
and cross-tool integration with the compiled Rust `container-indexer` binary.
"""

from __future__ import annotations

import hashlib
import io
import json
import sqlite3
import subprocess
import tarfile
import zipfile
from pathlib import Path

import duckdb
import pytest

from curation_pipeline import CurationConfig, PipelineInputs, run_pipeline
from curation_pipeline.cli import main as cli_main

REPO_ROOT = Path(__file__).resolve().parents[2]
RUST_INDEXER_BIN = REPO_ROOT / "target" / "debug" / "container-indexer"


def _bencode(obj: object) -> bytes:
    if isinstance(obj, int):
        return f"i{obj}e".encode("ascii")
    if isinstance(obj, bytes):
        return f"{len(obj)}:".encode("ascii") + obj
    if isinstance(obj, str):
        raw = obj.encode("utf-8")
        return f"{len(raw)}:".encode("ascii") + raw
    if isinstance(obj, list):
        return b"l" + b"".join(_bencode(item) for item in obj) + b"e"
    if isinstance(obj, dict):
        items = sorted(
            ((k.encode("utf-8") if isinstance(k, str) else k), v) for k, v in obj.items()
        )
        return b"d" + b"".join(_bencode(k) + _bencode(v) for k, v in items) + b"e"
    raise TypeError(f"Unsupported bencode type: {type(obj)}")


def _make_v1_torrent(name: str, files: list[tuple[str, bytes]], piece_length: int = 16_384) -> bytes:
    stream = b"".join(data for _, data in files)
    pieces = b"".join(
        hashlib.sha1(stream[i : i + piece_length]).digest()
        for i in range(0, len(stream), piece_length)
    )
    info = {
        "name": name,
        "piece length": piece_length,
        "pieces": pieces,
        "files": [
            {"length": len(data), "path": rel_path.split("/")}
            for rel_path, data in files
        ],
    }
    return _bencode({"info": info})


def _make_tar_bytes(members: list[tuple[str, bytes]]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        for name, data in members:
            ti = tarfile.TarInfo(name=name)
            ti.size = len(data)
            tf.addfile(ti, io.BytesIO(data))
    return buf.getvalue()


def _make_zip_bytes(members: list[tuple[str, bytes, int]]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, mode="w") as zf:
        for name, data, comp in members:
            zf.writestr(name, data, compress_type=comp)
    return buf.getvalue()


def test_cross_tool_rust_container_indexer_to_duckdb_core_manifest_and_verify(tmp_path: Path) -> None:
    """Full Phase 1 integration test:
    1. Package synthetic books/papers into real `.tar`, `.zip` (DEFLATE), and loose v1 torrents.
    2. Run compiled Rust `container-indexer index --hash-payloads` -> `container_offsets.parquet`.
    3. Ingest multi-format catalogs (JSONL + SQLite) + OpenLibrary + Open Syllabus + Wikidata + OpenAlex
       + `container_offsets.parquet` into DuckDB via `distill-catalog`.
    4. Assert deduplication, prose EPUB vs scan PDF selection, STEM vector PDF vs scan/EPUB selection,
       academic citation gating, collection filtering, and exact Parquet offset join.
    5. Verify surgical piece-slice extraction via Rust `container-indexer verify-slice`.
    """
    assert RUST_INDEXER_BIN.is_file(), (
        f"Expected compiled Rust binary at {RUST_INDEXER_BIN}; run `cargo build --workspace` first"
    )

    # --- 1. Create physical payloads & containers ---
    # Prose book (two editions: clean EPUB vs bloated scan PDF + an ISBN-less duplicate EPUB)
    prose_epub = b"Clean retail EPUB of Dune by Frank Herbert. " * 6_000        # ~264 KB (sweet spot)
    prose_scan_pdf = b"Raw 600DPI camera scan JPEG stream " * 12_000           # ~408 KB (small fixture, tagged high pages/bytes in catalog)
    # STEM textbook (clean vector PDF vs mangled EPUB vs bloated raw scan PDF)
    stem_vector_pdf = b"%PDF-1.7 Born-digital LaTeX vector equations " * 7_000 # ~301 KB
    stem_epub = b"Broken OCR EPUB missing LaTeX matrices " * 3_000
    # High-citation academic paper (inside DEFLATE ZIP)
    shannon_pdf = b"%PDF-1.4 A Mathematical Theory of Communication " * 5_000
    # Low-citation academic paper (should be dropped by citation gate)
    lowcite_pdf = b"%PDF-1.4 Uncited obscure memo " * 1_000

    def digests(b: bytes) -> tuple[str, str]:
        return hashlib.sha256(b).hexdigest(), hashlib.md5(b).hexdigest()

    prose_epub_sha, prose_epub_md5 = digests(prose_epub)
    prose_scan_sha, prose_scan_md5 = digests(prose_scan_pdf)
    stem_pdf_sha, stem_pdf_md5 = digests(stem_vector_pdf)
    stem_epub_sha, stem_epub_md5 = digests(stem_epub)
    shannon_sha, shannon_md5 = digests(shannon_pdf)
    lowcite_sha, lowcite_md5 = digests(lowcite_pdf)

    tar_bytes = _make_tar_bytes([
        (f"books/{prose_epub_md5}.epub", prose_epub),
        (f"books/{prose_scan_md5}.pdf", prose_scan_pdf),
        (f"books/{stem_pdf_md5}.pdf", stem_vector_pdf),
        (f"books/{stem_epub_md5}.epub", stem_epub),
    ])
    zip_bytes = _make_zip_bytes([
        ("papers/shannon_1948.pdf", shannon_pdf, zipfile.ZIP_DEFLATED),
        ("papers/lowcite_2024.pdf", lowcite_pdf, zipfile.ZIP_DEFLATED),
    ])

    torrents_dir = tmp_path / "torrents"
    data_dir = tmp_path / "data"
    pack_dir = data_dir / "phase1_pack"
    torrents_dir.mkdir()
    pack_dir.mkdir(parents=True)

    (pack_dir / "books_batch_01.tar").write_bytes(tar_bytes)
    (pack_dir / "scimag_batch_01.zip").write_bytes(zip_bytes)

    torrent_bytes = _make_v1_torrent(
        "phase1_pack",
        [("books_batch_01.tar", tar_bytes), ("scimag_batch_01.zip", zip_bytes)],
        piece_length=16_384,
    )
    torrent_path = torrents_dir / "phase1_pack.torrent"
    torrent_path.write_bytes(torrent_bytes)

    # --- 2. Run Rust `container-indexer` to produce container_offsets.parquet ---
    offsets_parquet = tmp_path / "container_offsets.parquet"
    proc = subprocess.run(
        [
            str(RUST_INDEXER_BIN),
            "index",
            "--torrents",
            str(torrents_dir),
            "--data-dir",
            str(data_dir),
            "--output",
            str(offsets_parquet),
            "--hash-payloads",
            "--require-containers",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    assert offsets_parquet.is_file(), proc.stderr

    # --- 3. Build multi-format catalogs (JSONL + SQLite) & open demand datasets ---
    catalog_jsonl = tmp_path / "catalog_books.jsonl"
    jsonl_rows = [
        # Prose work: paperback ISBN-10 + bloated scan PDF (100 MB, 120 pages -> ~870 KB/page)
        {
            "id": "cat-1",
            "collection": "libgen_rs",
            "sha256": prose_scan_sha,
            "md5": prose_scan_md5,
            "isbn": "0-441-17271-7",  # Valid ISBN-10 -> 9780441172719
            "title": "Dune",
            "author": "Herbert, Frank",
            "language": "en",
            "year": 1990,
            "format": "PDF",
            "filesize": 104_857_600,
            "page_count": 120,
            "doc_type": "book",
            "subjects": "Science Fiction",
        },
        # Prose work: NO ISBN on this clean EPUB, MUST bridge via (title_key, author_key) -> olw:OL893415W!
        {
            "id": "cat-2",
            "collection": "zlib",
            "sha256": prose_epub_sha,
            "md5": prose_epub_md5,
            "isbn": None,
            "title": "Dune!",
            "author": "Frank Herbert",
            "language": "en",
            "year": 1965,
            "format": ".epub",
            "filesize": 1_200_000,
            "page_count": 412,
            "doc_type": "book",
            "subjects": "Science Fiction",
        },
        # Exact binary duplicate of cat-2 in another collection (must collapse in exact dedup)
        {
            "id": "cat-2-dup",
            "collection": "libgen_fiction",
            "sha256": prose_epub_sha,
            "md5": prose_epub_md5,
            "isbn": "978-0-441-17271-9",
            "title": "Dune",
            "author": "Frank Herbert",
            "language": "en",
            "year": 1965,
            "format": "epub",
            "filesize": 1_200_000,
            "page_count": 412,
            "doc_type": "book",
            "subjects": "Science Fiction",
        },
        # STEM textbook: clean born-digital vector PDF (~50 KB/page)
        {
            "id": "cat-3",
            "collection": "libgen_rs",
            "sha256": stem_pdf_sha,
            "md5": stem_pdf_md5,
            "isbn": "0-201-89683-4",  # Knuth TAOCP Vol 1 -> 9780201896831
            "title": "The Art of Computer Programming, Volume 1",
            "author": "Donald E. Knuth",
            "language": "en",
            "year": 1997,
            "format": "pdf",
            "filesize": 32_500_000,
            "page_count": 650,
            "doc_type": "textbook",
            "subjects": "Computer Science, Algorithms",
        },
        # STEM textbook: EPUB alternative (must lose to crisp vector PDF for STEM)
        {
            "id": "cat-4",
            "collection": "zlib",
            "sha256": stem_epub_sha,
            "md5": stem_epub_md5,
            "isbn": "9780201896831",
            "title": "The Art of Computer Programming, Volume 1",
            "author": "Knuth, Donald E.",
            "language": "en",
            "year": 1997,
            "format": "epub",
            "filesize": 2_400_000,
            "page_count": 650,
            "doc_type": "textbook",
            "subjects": "Computer Science, Algorithms",
        },
        # Excluded bulk collection (must be filtered out before scoring)
        {
            "id": "cat-excluded",
            "collection": "spotify_audio",
            "sha256": "a" * 64,
            "md5": "b" * 32,
            "isbn": None,
            "title": "Some Track",
            "author": "Some Artist",
            "language": "en",
            "year": 2025,
            "format": "ogg",
            "filesize": 4_500_000,
            "page_count": None,
            "doc_type": "audio",
            "subjects": "Music",
        },
    ]
    catalog_jsonl.write_text("\n".join(json.dumps(r) for r in jsonl_rows) + "\n", encoding="utf-8")

    # Second catalog source stored as SQLite (papers with DOIs)
    catalog_sqlite = tmp_path / "catalog_papers.sqlite"
    scon = sqlite3.connect(catalog_sqlite)
    scon.execute(
        """
        CREATE TABLE papers (
            source_record_id TEXT,
            collection TEXT,
            file_sha256 TEXT,
            file_md5 TEXT,
            doi TEXT,
            title TEXT,
            author TEXT,
            format TEXT,
            filesize INTEGER,
            page_count INTEGER,
            doc_type TEXT
        )
        """
    )
    scon.executemany(
        "INSERT INTO papers VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        [
            (
                "pap-1",
                "scimag",
                shannon_sha,
                shannon_md5,
                "https://doi.org/10.1002/j.1538-7305.1948.tb01338.x",
                "A Mathematical Theory of Communication",
                "Claude E. Shannon",
                "pdf",
                2_400_000,
                55,
                "journal-article",
            ),
            (
                "pap-2",
                "scimag",
                lowcite_sha,
                lowcite_md5,
                "10.9999/obscure.2024.0001",
                "Uncited Obscure Memo",
                "Jane Doe",
                "pdf",
                500_000,
                8,
                "journal-article",
            ),
        ],
    )
    scon.commit()
    scon.close()

    # Open demand datasets
    openlibrary_jsonl = tmp_path / "openlibrary.jsonl"
    openlibrary_jsonl.write_text(
        "\n".join(
            json.dumps(r)
            for r in [
                {
                    "isbn": "9780441172719",
                    "ol_work_id": "/works/OL893415W",
                    "want_to_read": 48000,
                    "already_read": 120000,
                    "edition_count": 140,
                    "library_holdings": 3500,
                },
                {
                    "isbn": "9780201896831",
                    "ol_work_id": "/works/OL1516552W",
                    "want_to_read": 19000,
                    "already_read": 9500,
                    "edition_count": 42,
                    "library_holdings": 2100,
                },
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    opensyllabus_jsonl = tmp_path / "opensyllabus.jsonl"
    opensyllabus_jsonl.write_text(
        json.dumps(
            {
                "isbn": "0-201-89683-4",
                "title": "The Art of Computer Programming, Volume 1",
                "author": "Donald Knuth",
                "syllabus_count": 850,
                "syllabus_score": 98.4,
            }
        )
        + "\n",
        encoding="utf-8",
    )

    wikidata_jsonl = tmp_path / "wikidata.jsonl"
    wikidata_jsonl.write_text(
        json.dumps(
            {
                "isbn": None,
                "doi": "10.1002/j.1538-7305.1948.tb01338.x",
                "wiki_citation_count": 320,
                "sitelinks_count": 45,
            }
        )
        + "\n",
        encoding="utf-8",
    )

    openalex_jsonl = tmp_path / "openalex.jsonl"
    openalex_jsonl.write_text(
        "\n".join(
            json.dumps(r)
            for r in [
                {
                    "doi": "https://dx.doi.org/10.1002/j.1538-7305.1948.tb01338.x",
                    "citation_count": 152000,
                    "is_oa": True,
                    "oa_pdf_url": "https://people.math.harvard.edu/~ctm/home/text/others/shannon/entropy/entropy.pdf",
                    "fwci": 85.0,
                },
                {
                    "doi": "10.9999/obscure.2024.0001",
                    "citation_count": 2,
                    "is_oa": False,
                    "oa_pdf_url": None,
                    "fwci": 0.1,
                },
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    # --- 4. Execute `distill-catalog` CLI ---
    out_dir = tmp_path / "distilled"
    exit_code = cli_main(
        [
            "--catalog",
            str(catalog_jsonl),
            "--catalog",
            str(catalog_sqlite),
            "--catalog-sqlite-table",
            "papers",
            "--openlibrary",
            str(openlibrary_jsonl),
            "--opensyllabus",
            str(opensyllabus_jsonl),
            "--wikidata",
            str(wikidata_jsonl),
            "--openalex",
            str(openalex_jsonl),
            "--container-offsets",
            str(offsets_parquet),
            "--output-dir",
            str(out_dir),
            "--keep-staged",
        ]
    )
    assert exit_code == 0

    manifest_path = out_dir / "core_manifest.parquet"
    stats = json.loads((out_dir / "distillation_stats.json").read_text(encoding="utf-8"))

    # 8 raw rows (6 JSONL + 2 SQLite), 1 excluded (spotify_audio), 1 exact binary duplicate,
    # 1 dropped by paper citation gate (lowcite_2024), 2 losing editions deduped -> 3 core winners!
    assert stats["input_catalog_rows"] == 8
    assert stats["excluded_by_collection_rows"] == 1
    assert stats["selected_core_files"] == 3
    assert stats["selected_core_works"] == 3
    assert stats["container_indexed_files"] == 3
    assert stats["container_indexed_ratio"] == 1.0
    assert stats["oa_webseed_files"] == 1

    con = duckdb.connect(":memory:")
    rows = con.execute(
        """
        SELECT work_cluster_id, title, format, is_stem, file_sha256,
               torrent_file_path, inner_path, container_type, compression_flag,
               octet_length(piece_sha1_blob), oa_pdf_url
        FROM read_parquet(?)
        ORDER BY global_rank ASC
        """,
        [str(manifest_path)],
    ).fetchall()
    con.close()

    by_sha = {r[4]: r for r in rows}
    # Prose winner: clean EPUB beat 100 MB raw scan PDF
    assert prose_epub_sha in by_sha
    assert prose_scan_sha not in by_sha
    assert by_sha[prose_epub_sha][0] == "olw:OL893415W"
    assert by_sha[prose_epub_sha][2] == "epub"
    assert by_sha[prose_epub_sha][3] is False
    assert by_sha[prose_epub_sha][7] == 1  # Tar

    # STEM winner: born-digital vector PDF beat EPUB
    assert stem_pdf_sha in by_sha
    assert stem_epub_sha not in by_sha
    assert by_sha[stem_pdf_sha][0] == "olw:OL1516552W"
    assert by_sha[stem_pdf_sha][2] == "pdf"
    assert by_sha[stem_pdf_sha][3] is True
    assert by_sha[stem_pdf_sha][7] == 1  # Tar

    # Academic paper winner: Shannon paper kept with OA WebSeed + DEFLATE ZIP offsets; lowcite dropped
    assert shannon_sha in by_sha
    assert lowcite_sha not in by_sha
    assert by_sha[shannon_sha][7] == 2  # Zip
    assert by_sha[shannon_sha][8] == 1  # ZipDeflate
    assert by_sha[shannon_sha][9] >= 20  # At least one 20-byte SHA-1 piece digest
    assert by_sha[shannon_sha][10].startswith("https://")

    # --- 5. Round-trip verification: surgically extract winning Shannon PDF using Rust verify-slice ---
    extracted_path = tmp_path / "verified_shannon.pdf"
    verify = subprocess.run(
        [
            str(RUST_INDEXER_BIN),
            "verify-slice",
            "--index",
            str(offsets_parquet),
            "--torrent",
            str(torrent_path),
            "--data-dir",
            str(data_dir),
            "--match-path",
            "shannon_1948.pdf",
            "--extract-to",
            str(extracted_path),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    report = json.loads(verify.stdout)
    assert report["status"] == "verified"
    assert report["sha256"] == shannon_sha
    assert extracted_path.read_bytes() == shannon_pdf

    # --- 6. Phase 1 -> Phase 2 handoff: feed DuckDB core_manifest.parquet into Rust core-distiller ---
    core_distiller_bin = REPO_ROOT / "target" / "debug" / "core-distiller"
    assert core_distiller_bin.is_file(), "Expected compiled core-distiller binary"
    v2_out_dir = tmp_path / "phase2_v2_collections"
    distill = subprocess.run(
        [
            str(core_distiller_bin),
            "distill-v2",
            "--manifest",
            str(manifest_path),
            "--torrents-dir",
            str(torrents_dir),
            "--data-dir",
            str(data_dir),
            "--output-dir",
            str(v2_out_dir),
            "--piece-size",
            "16384",
            "--also-standalone-v2",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    v2_summary = json.loads(distill.stdout)
    assert v2_summary["files_distilled"] == 3
    assert v2_summary["collections_built"] >= 2

    v2_manifest_path = v2_out_dir / "v2_collections_manifest.parquet"
    assert v2_manifest_path.is_file()
    con = duckdb.connect(":memory:")
    v2_rows = con.execute(
        """
        SELECT file_sha256, length(bt2_merkle_root), length(collection_v2_infohash), collection_name
        FROM read_parquet(?)
        """,
        [str(v2_manifest_path)],
    ).fetchall()
    con.close()
    assert len(v2_rows) == 3
    assert {r[0] for r in v2_rows} == {prose_epub_sha, stem_pdf_sha, shannon_sha}
    assert all(r[1] == 64 and r[2] == 64 for r in v2_rows)

    # --- 7. Phase 2 -> Phase 3 handoff: compile chunked Tantivy VFS + offline SQLite FTS5 ---
    search_index_bin = REPO_ROOT / "target" / "debug" / "search-index"
    assert search_index_bin.is_file(), "Expected compiled search-index binary"

    shard_dir = tmp_path / "phase3_tantivy_shard"
    compile_res = subprocess.run(
        [
            str(search_index_bin),
            "compile",
            "--manifest",
            str(manifest_path),
            "--v2-manifest",
            str(v2_manifest_path),
            "--output-dir",
            str(shard_dir),
            "--shard-id",
            "core-base-e2e",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    shard_manifest = json.loads(compile_res.stdout)
    assert shard_manifest["document_count"] == 3
    assert len(shard_manifest["chunks_v2_infohash"]) == 64

    query_res = subprocess.run(
        [
            str(search_index_bin),
            "query",
            "--shard-manifest",
            str(shard_dir / "index_manifest.json"),
            "--text",
            "Computer Programming Knuth",
            "--format",
            "pdf",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    query_json = json.loads(query_res.stdout)
    assert len(query_json["hits"]) == 1
    hit_doc = query_json["hits"][0]["doc"]
    assert hit_doc["file_sha256"] == stem_pdf_sha
    assert hit_doc["is_stem"] is True
    assert len(hit_doc["bt2_merkle_root"]) == 64
    assert hit_doc["collection_name"].startswith("core-stem-")
    assert hit_doc["retrieval_json"] is not None

    offline_dir = tmp_path / "phase3_offline_sqlite"
    subprocess.run(
        [
            str(search_index_bin),
            "build-offline-sqlite",
            "--manifest",
            str(manifest_path),
            "--v2-manifest",
            str(v2_manifest_path),
            "--output-dir",
            str(offline_dir),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    offline_query = subprocess.run(
        [
            str(search_index_bin),
            "query-offline",
            "--compressed",
            str(offline_dir / "core_catalog.sqlite.zst"),
            "--text",
            "Communication Shannon",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    offline_json = json.loads(offline_query.stdout)
    assert len(offline_json["hits"]) == 1
    assert offline_json["hits"][0]["doc"]["file_sha256"] == shannon_sha
    assert offline_json["hits"][0]["doc"]["oa_pdf_url"].startswith("https://")

    # --- 8. Phase 3 -> Phase 4 handoff: 2-of-3 quorum root manifest + federated search ---
    curator_cli_bin = REPO_ROOT / "target" / "debug" / "curator-cli"
    assert curator_cli_bin.is_file(), "Expected compiled curator-cli binary"

    p4_dir = tmp_path / "phase4_governance"
    p4_dir.mkdir()
    k1 = p4_dir / "curator1.json"
    k2 = p4_dir / "curator2.json"
    k3 = p4_dir / "curator3.json"
    for label, kp in [("c1", k1), ("c2", k2), ("c3", k3)]:
        subprocess.run(
            [str(curator_cli_bin), "keygen", "--label", label, "--output", str(kp)],
            check=True,
            capture_output=True,
            text=True,
        )

    policy_path = p4_dir / "quorum_2of3.json"
    subprocess.run(
        [
            str(curator_cli_bin),
            "init-policy",
            "--threshold",
            "2",
            "--signer",
            str(k1),
            "--signer",
            str(k2),
            "--signer",
            str(k3),
            "--output",
            str(policy_path),
        ],
        check=True,
        capture_output=True,
        text=True,
    )

    root_manifest_path = p4_dir / "root_manifest_v1.json"
    init_res = subprocess.run(
        [
            str(curator_cli_bin),
            "init-manifest",
            "--key",
            str(k1),
            "--policy",
            str(policy_path),
            "--curator-name",
            "Core E2E Collective",
            "--sequence",
            "1",
            "--base-shard-manifest",
            str(shard_dir / "index_manifest.json"),
            "--output",
            str(root_manifest_path),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    init_meta = json.loads(init_res.stdout)
    assert init_meta["bep44_compact_bytes"] <= 1000

    # Co-sign with curator 2 to satisfy 2-of-3 quorum
    subprocess.run(
        [
            str(curator_cli_bin),
            "co-sign",
            "--manifest",
            str(root_manifest_path),
            "--key",
            str(k2),
        ],
        check=True,
        capture_output=True,
        text=True,
    )

    # Publish to mirror & resolve with anti-rollback watermark
    mirror_path = p4_dir / "mirror_manifest.json"
    wm_path = p4_dir / "watermarks.json"
    subprocess.run(
        [
            str(curator_cli_bin),
            "publish",
            "--manifest",
            str(root_manifest_path),
            "--policy",
            str(policy_path),
            "--mirror-file",
            str(mirror_path),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    resolved = subprocess.run(
        [
            str(curator_cli_bin),
            "resolve",
            "--policy",
            str(policy_path),
            "--file-mirror",
            str(mirror_path),
            "--watermark-file",
            str(wm_path),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    resolved_json = json.loads(resolved.stdout)
    assert resolved_json["winning_sequence"] == 1
    assert (
        resolved_json["manifest"]["payload"]["base_index_bt2"]
        == f"btmh:1220{shard_manifest['chunks_v2_infohash']}"
    )

    # Subscribe and query via federated search
    subs_path = p4_dir / "subscriptions.json"
    subprocess.run(
        [
            str(curator_cli_bin),
            "subscribe",
            "--store",
            str(subs_path),
            "--alias",
            "core-e2e-collective",
            "--policy",
            str(policy_path),
            "--trust-priority",
            "90",
            "--local-shard-dir",
            str(shard_dir),
            "--manifest",
            str(root_manifest_path),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    fed_res = subprocess.run(
        [
            str(curator_cli_bin),
            "search-federated",
            "--store",
            str(subs_path),
            "--text",
            "Dune Herbert",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    fed_json = json.loads(fed_res.stdout)
    assert fed_json["curators_queried"] == 1
    assert len(fed_json["hits"]) == 1
    assert fed_json["hits"][0]["doc"]["file_sha256"] == prose_epub_sha
    assert fed_json["hits"][0]["curators_vouching"] == ["core-e2e-collective"]

    # --- 9. Phase 4 -> Phase 5 handoff: Library@Home auto-pinning from Phase 3/4 outputs ---
    library_pin_bin = REPO_ROOT / "target" / "debug" / "library-pin"
    assert library_pin_bin.is_file(), "Expected compiled library-pin binary"

    # Verify Phase 4 SignedRootManifest is accepted directly as a pin catalog
    pin_storage = tmp_path / "phase5_pin_storage"
    pin_res = subprocess.run(
        [
            str(library_pin_bin),
            "--disk-budget",
            "10GB",
            "--transport",
            "clearnet",
            "--dht-loopback",
            "--catalog",
            str(root_manifest_path),
            "--storage-dir",
            str(pin_storage),
            "--once",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    pin_json = json.loads(pin_res.stdout)
    assert len(pin_json["plan"]["pin"]) == 1
    assert pin_json["plan"]["pin"][0]["infohash"] == shard_manifest["chunks_v2_infohash"]
    assert (pin_storage / "pin_state.json").is_file()


def test_budget_cap_selects_highest_priority_works_within_limit(tmp_path: Path) -> None:
    """Verifies that target_budget_bytes enforces a strict deterministic cap ordered by priority."""
    catalog = tmp_path / "cat.jsonl"
    catalog.write_text(
        "\n".join(
            json.dumps(r)
            for r in [
                {
                    "id": "hi",
                    "collection": "zlib",
                    "file_sha256": "1" * 64,
                    "isbn": "9780201896831",
                    "title": "High Demand Book",
                    "author": "Alice Author",
                    "format": "epub",
                    "filesize": 1_000_000,
                },
                {
                    "id": "mid",
                    "collection": "zlib",
                    "file_sha256": "2" * 64,
                    "isbn": "9780262033848",
                    "title": "Medium Demand Book",
                    "author": "Bob Writer",
                    "format": "epub",
                    "filesize": 1_000_000,
                },
                {
                    "id": "lo",
                    "collection": "zlib",
                    "file_sha256": "3" * 64,
                    "isbn": "9780441172719",
                    "title": "Low Demand Book",
                    "author": "Carol Novelist",
                    "format": "epub",
                    "filesize": 1_000_000,
                },
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    ol = tmp_path / "ol.jsonl"
    ol.write_text(
        "\n".join(
            json.dumps(r)
            for r in [
                {"isbn": "9780201896831", "want_to_read": 50000, "library_holdings": 1000},
                {"isbn": "9780262033848", "want_to_read": 1000, "library_holdings": 100},
                {"isbn": "9780441172719", "want_to_read": 5, "library_holdings": 1},
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    cfg = CurationConfig()
    cfg.budget.target_budget_bytes = 2_200_000  # Fits exactly 2 of the 3 1MB books!

    res = run_pipeline(
        PipelineInputs(
            catalog_paths=[str(catalog)],
            openlibrary_path=str(ol),
            output_dir=tmp_path / "out",
        ),
        cfg,
    )
    assert res.stats["selected_core_files"] == 2
    assert res.stats["selected_total_bytes"] == 2_000_000

    con = duckdb.connect(":memory:")
    selected = [
        r[0]
        for r in con.execute(
            "SELECT title FROM read_parquet(?) ORDER BY global_rank ASC",
            [str(res.core_manifest_path)],
        ).fetchall()
    ]
    con.close()
    assert selected == ["High Demand Book", "Medium Demand Book"]
