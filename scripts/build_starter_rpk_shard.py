#!/usr/bin/env python3
"""Builds the Public-Domain `.rpk` Solid Pack + trained Stage A `raivo-dict-en-prose-v1.zdict`
and merges its 1-piece `ContainerOffsetRecord` rows into `core_manifest.parquet`.

Gives every new Raivo Archive user day-one 1-piece `.rpk` streaming + instant `.rbk` reading
directly from the signed Public-Domain Starter Catalog on GitHub Pages.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

import pyarrow as pa
import pyarrow.parquet as pq

USER_AGENT = "raivo-archive-rpk-starter/0.12 (+https://github.com/Raviolli1/Raivo-Archive)"

# Curated shelf of iconic public-domain English prose classics (Project Gutenberg).
# 30 classic novels/treatises produce a strong Stage A `raivo-dict-en-prose-v1.zdict`
# while staying compact (~4-8 MiB final `.rpk`, well below GitHub Pages' 100 MiB file limit).
CURATED_GUTENBERG_CLASSICS: list[tuple[int, str, str, int]] = [
    (1342, "Pride and Prejudice", "Jane Austen", 1813),
    (84, "Frankenstein; Or, The Modern Prometheus", "Mary Wollstonecraft Shelley", 1818),
    (2701, "Moby-Dick; or, The Whale", "Herman Melville", 1851),
    (11, "Alice's Adventures in Wonderland", "Lewis Carroll", 1865),
    (1661, "The Adventures of Sherlock Holmes", "Arthur Conan Doyle", 1892),
    (345, "Dracula", "Bram Stoker", 1897),
    (174, "The Picture of Dorian Gray", "Oscar Wilde", 1890),
    (1260, "Jane Eyre: An Autobiography", "Charlotte Brontë", 1847),
    (768, "Wuthering Heights", "Emily Brontë", 1847),
    (2554, "Crime and Punishment", "Fyodor Dostoyevsky", 1866),
    (2680, "Meditations", "Marcus Aurelius", 180),
    (1497, "The Republic", "Plato", 375),
    (132, "The Art of War", "Sun Tzu", 500),
    (1228, "On the Origin of Species", "Charles Darwin", 1859),
    (1232, "The Prince", "Niccolò Machiavelli", 1532),
    (98, "A Tale of Two Cities", "Charles Dickens", 1859),
    (1400, "Great Expectations", "Charles Dickens", 1861),
    (1727, "The Odyssey", "Homer", 800),
    (6130, "The Iliad", "Homer", 800),
    (1184, "The Count of Monte Cristo", "Alexandre Dumas", 1844),
    (35, "The Time Machine", "H. G. Wells", 1895),
    (36, "The War of the Worlds", "H. G. Wells", 1898),
    (164, "Twenty Thousand Leagues Under the Sea", "Jules Verne", 1870),
    (120, "Treasure Island", "Robert Louis Stevenson", 1883),
    (43, "The Strange Case of Dr. Jekyll and Mr. Hyde", "Robert Louis Stevenson", 1886),
    (5200, "Metamorphosis", "Franz Kafka", 1915),
    (219, "Heart of Darkness", "Joseph Conrad", 1899),
    (74, "The Adventures of Tom Sawyer", "Mark Twain", 1876),
    (76, "Adventures of Huckleberry Finn", "Mark Twain", 1884),
    (1080, "A Modest Proposal", "Jonathan Swift", 1729),
]

CATALOG_ARROW_SCHEMA = pa.schema(
    [
        ("work_cluster_id", pa.string()),
        ("title", pa.string()),
        ("author", pa.string()),
        ("isbn13", pa.string()),
        ("doi", pa.string()),
        ("language", pa.string()),
        ("format", pa.string()),
        ("year", pa.int64()),
        ("is_stem", pa.bool_()),
        ("filesize", pa.uint64()),
        ("demand_score", pa.float64()),
        ("file_sha256", pa.string()),
        ("file_md5", pa.string()),
        ("bt2_merkle_root", pa.string()),
        ("v1_infohash", pa.string()),
        ("v2_infohash", pa.string()),
        ("collection", pa.string()),
        ("oa_pdf_url", pa.string()),
        ("has_container_offset", pa.bool_()),
        ("torrent_name", pa.string()),
        ("torrent_file_path", pa.string()),
        ("inner_path", pa.string()),
        ("container_type", pa.uint64()),
        ("piece_length", pa.uint64()),
        ("torrent_total_length", pa.uint64()),
        ("start_piece", pa.uint64()),
        ("end_piece", pa.uint64()),
        ("piece_sha1_blob", pa.binary()),
        ("global_byte_offset", pa.uint64()),
        ("intra_piece_offset", pa.uint64()),
        ("byte_length", pa.uint64()),
        ("uncompressed_length", pa.uint64()),
        ("compression_flag", pa.uint64()),
        ("raw_compression_method", pa.uint64()),
        ("crc32", pa.uint64()),
    ]
)


def download_gutenberg_epub(book_id: int, dest: Path, timeout: int = 30) -> bool:
    if dest.is_file() and dest.stat().st_size > 4096:
        return True
    urls = [
        f"https://www.gutenberg.org/cache/epub/{book_id}/pg{book_id}-images-3.epub",
        f"https://www.gutenberg.org/ebooks/{book_id}.epub3.images",
        f"https://www.gutenberg.org/cache/epub/{book_id}/pg{book_id}.epub",
    ]
    for url in urls:
        for attempt in range(2):
            req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
            try:
                with urllib.request.urlopen(req, timeout=timeout) as resp:
                    data = resp.read()
                if len(data) > 4096 and data[:2] == b"PK":
                    dest.write_bytes(data)
                    return True
            except (urllib.error.URLError, TimeoutError, OSError):
                if attempt == 0:
                    time.sleep(0.6)
    return False


def run_cmd(cmd: list[str]) -> str:
    print(f"[starter-rpk] running: {' '.join(cmd)}", file=sys.stderr)
    proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
    return proc.stdout


def merge_rpk_into_core_manifest(
    *,
    core_manifest_path: Path,
    rpk_dir: Path,
    mirror_base_url: str,
    meta_hints: dict[str, tuple[str, str, int]],
) -> int:
    manifest_pq = rpk_dir / "rpk_collections_manifest.parquet"
    offsets_pq = rpk_dir / "rpk_container_offsets.parquet"
    if not manifest_pq.is_file() or not offsets_pq.is_file():
        return 0

    m_rows = pq.read_table(manifest_pq).to_pylist()
    o_rows = pq.read_table(offsets_pq).to_pylist()
    offsets_by_sha: dict[str, dict[str, Any]] = {}
    for o in o_rows:
        sha = o.get("file_sha256")
        if sha:
            offsets_by_sha[str(sha).lower()] = o

    mirror_base = mirror_base_url.rstrip("/")
    new_rows: list[dict[str, Any]] = []

    for m in m_rows:
        sha = str(m["file_sha256"]).lower()
        off = offsets_by_sha.get(sha)
        if not off:
            continue

        title = str(m.get("title") or "").strip()
        author = m.get("author")
        year: int | None = None
        # Enrich year/author if matched from our curated table by lowercase title substring
        norm_title = title.lower()
        for hint_key, (h_title, h_author, h_year) in meta_hints.items():
            if hint_key in norm_title or norm_title in hint_key:
                if not title:
                    title = h_title
                if not author:
                    author = h_author
                year = h_year
                break

        torrent_name = str(off["torrent_name"])
        pack_url = f"{mirror_base}/packs/{torrent_name}"
        v2_raw = str(m.get("collection_v2_infohash") or off.get("v2_infohash") or "")
        v2_btmh = (
            v2_raw
            if v2_raw.startswith("btmh:")
            else (f"btmh:1220{v2_raw}" if len(v2_raw) == 64 else None)
        )

        new_rows.append(
            {
                "work_cluster_id": str(m.get("work_cluster_id") or f"sha256:{sha}"),
                "title": title or "Untitled Public-Domain Classic",
                "author": str(author) if author else None,
                "isbn13": None,
                "doi": None,
                "language": str(m.get("language") or "en"),
                "format": "rbk",
                "year": year,
                "is_stem": bool(m.get("is_stem", False)),
                "filesize": int(off.get("uncompressed_length") or m.get("byte_len") or 0),
                "demand_score": 999.0,
                "file_sha256": sha,
                "file_md5": str(m.get("file_md5") or off.get("file_md5") or "") or None,
                "bt2_merkle_root": str(m.get("bt2_merkle_root") or off.get("bt2_merkle_root") or sha),
                "v1_infohash": str(off.get("v1_infohash") or m.get("collection_v1_infohash") or "") or None,
                "v2_infohash": v2_btmh,
                "collection": str(m.get("collection_name") or "starter-en-prose"),
                "oa_pdf_url": pack_url,
                "has_container_offset": True,
                "torrent_name": torrent_name,
                "torrent_file_path": str(off.get("torrent_file_path") or torrent_name),
                "inner_path": str(off.get("inner_path") or "") or None,
                "container_type": int(off["container_type"]),
                "piece_length": int(off["piece_length"]),
                "torrent_total_length": int(off["torrent_total_length"]),
                "start_piece": int(off["start_piece"]),
                "end_piece": int(off["end_piece"]),
                "piece_sha1_blob": bytes(off["piece_sha1_blob"]),
                "global_byte_offset": int(off["global_byte_offset"]),
                "intra_piece_offset": int(off["intra_piece_offset"]),
                "byte_length": int(off["byte_length"]),
                "uncompressed_length": int(off["uncompressed_length"]),
                "compression_flag": int(off["compression_flag"]),
                "raw_compression_method": int(off["raw_compression_method"]),
                "crc32": int(off["crc32"]) if off.get("crc32") is not None else None,
            }
        )

    if not new_rows:
        return 0

    rpk_table = pa.Table.from_pylist(new_rows, schema=CATALOG_ARROW_SCHEMA)
    if core_manifest_path.is_file():
        existing_table = pq.read_table(core_manifest_path).cast(CATALOG_ARROW_SCHEMA)
        combined = pa.concat_tables([rpk_table, existing_table])
    else:
        combined = rpk_table

    tmp_path = core_manifest_path.with_suffix(".parquet.tmp")
    pq.write_table(combined, tmp_path, compression="zstd")
    tmp_path.replace(core_manifest_path)
    return len(new_rows)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Distill a public-domain .rpk solid pack + Stage A raivo-dict-en-prose-v1.zdict for the Starter Catalog."
    )
    parser.add_argument("--core-distiller", type=Path, required=True, help="Path to compiled core-distiller binary")
    parser.add_argument("--core-manifest", type=Path, required=True, help="Path to core_manifest.parquet to enrich/append")
    parser.add_argument("--summary-json", type=Path, required=True, help="Path to starter catalog summary.json to update")
    parser.add_argument("--mirror-base-url", type=str, required=True, help="Public HTTPS base URL ending in /catalog")
    parser.add_argument("--work-dir", type=Path, required=True, help="Scratch dir for downloaded EPUBs")
    parser.add_argument("--codecs-out", type=Path, required=True, help="Output dir for trained Stage A codec & .pin.json")
    parser.add_argument("--rpk-out", type=Path, required=True, help="Output dir for packs/*.rpk, torrents/*.torrent, tier2_assets/")
    parser.add_argument("--local-books-dir", type=Path, default=None, help="Optional pre-downloaded folder of EPUBs/books (skips Gutenberg fetch)")
    parser.add_argument("--max-books", type=int, default=30, help="Maximum public-domain classics to pack (0 = skip RPK build)")
    parser.add_argument("--codec-id", type=str, default="raivo-dict-en-prose-v1", help="Immutable Stage A codec ID")
    parser.add_argument("--piece-size", type=int, default=262144, help="BitTorrent piece size in bytes (default 256 KiB)")
    parser.add_argument("--max-dict-bytes", type=int, default=114688, help="Stage A ZstdDict target size in bytes")
    args = parser.parse_args()

    if args.max_books <= 0:
        print("[starter-rpk] --max-books <= 0; skipping public-domain .rpk shard build.", file=sys.stderr)
        return 0

    args.codecs_out.mkdir(parents=True, exist_ok=True)
    args.rpk_out.mkdir(parents=True, exist_ok=True)

    meta_hints: dict[str, tuple[str, str, int]] = {
        title.lower(): (title, author, year) for _, title, author, year in CURATED_GUTENBERG_CLASSICS
    }

    if args.local_books_dir and args.local_books_dir.is_dir():
        books_dir = args.local_books_dir
        downloaded_count = sum(1 for p in books_dir.rglob("*") if p.is_file())
    else:
        books_dir = args.work_dir / "gutenberg_epubs"
        books_dir.mkdir(parents=True, exist_ok=True)
        downloaded_count = 0
        for book_id, title, _, _ in CURATED_GUTENBERG_CLASSICS[: args.max_books]:
            dest = books_dir / f"pg{book_id}.epub"
            if download_gutenberg_epub(book_id, dest):
                downloaded_count += 1
            else:
                print(f"[starter-rpk] warning: skipped Gutenberg #{book_id} ({title})", file=sys.stderr)

    if downloaded_count == 0:
        print("[starter-rpk] warning: 0 books available; skipping .rpk distillation.", file=sys.stderr)
        return 0

    mirror_base = args.mirror_base_url.rstrip("/")
    codec_url = f"{mirror_base}/codecs/{args.codec_id}.zdict"

    # 1. Train immutable Stage A Zstandard dictionary (`raivo-dict-en-prose-v1.zdict` + `.pin.json` + `.torrent`)
    dict_trained = False
    pin_path = args.codecs_out / f"{args.codec_id}.pin.json"
    try:
        run_cmd(
            [
                str(args.core_distiller),
                "train-dict",
                "--input-dir",
                str(books_dir),
                "--output-dir",
                str(args.codecs_out),
                "--language",
                "en",
                "--domain",
                "prose",
                "--dict-version",
                "1",
                "--codec-id",
                args.codec_id,
                "--max-dict-bytes",
                str(args.max_dict_bytes),
                "--mirror-url",
                codec_url,
                "--description",
                "Stage A ZstdDict trained on Raivo Public-Domain English Prose classics",
                "--skip-missing",
            ]
        )
        dict_file = args.codecs_out / f"{args.codec_id}.zdict"
        if dict_file.is_file() and pin_path.is_file():
            dict_sha = hashlib.sha256(dict_file.read_bytes()).hexdigest()
            sha_copy = args.codecs_out / f"{dict_sha}.zdict"
            if not sha_copy.exists():
                shutil.copy2(dict_file, sha_copy)
            # Ensure both codec_id and content-addressed SHA-256 mirror URLs are listed in pin JSON.
            pin_data = json.loads(pin_path.read_text(encoding="utf-8"))
            sha_url = f"{mirror_base}/codecs/{dict_sha}.zdict"
            mirrors = list(pin_data.get("mirror_urls") or [])
            if sha_url not in mirrors:
                mirrors.append(sha_url)
            pin_data["mirror_urls"] = mirrors
            pin_path.write_text(json.dumps(pin_data, indent=2) + "\n", encoding="utf-8")
            dict_trained = True
    except subprocess.CalledProcessError as exc:
        print(
            f"[starter-rpk] warning: train-dict failed ({exc.stderr.strip()}); falling back to solid Zstd.",
            file=sys.stderr,
        )

    # 2. Distill books into piece-aligned `.rpk` solid pack(s) + Tier 2 GlobalAssetPool
    distill_cmd = [
        str(args.core_distiller),
        "distill-rpk",
        "--input-dir",
        str(books_dir),
        "--output-dir",
        str(args.rpk_out),
        "--piece-size",
        str(args.piece_size),
        "--max-books-per-frame",
        "8",
        "--zstd-level",
        "6",
        "--skip-missing",
    ]
    if dict_trained:
        distill_cmd.extend(["--dict-dir", str(args.codecs_out)])
    else:
        distill_cmd.append("--no-zstd-dict")

    run_cmd(distill_cmd)

    # 3. Merge distilled `.rbk` rows (with exact ContainerType::RaivoPack offsets) into `core_manifest.parquet`
    merged_rows = merge_rpk_into_core_manifest(
        core_manifest_path=args.core_manifest,
        rpk_dir=args.rpk_out,
        mirror_base_url=mirror_base,
        meta_hints=meta_hints,
    )

    # 4. Update starter catalog `summary.json` with `.rpk` telemetry
    distill_summary_path = args.rpk_out / "rpk_distill_summary.json"
    distill_summary = (
        json.loads(distill_summary_path.read_text(encoding="utf-8"))
        if distill_summary_path.is_file()
        else {}
    )
    summary: dict[str, Any] = (
        json.loads(args.summary_json.read_text(encoding="utf-8"))
        if args.summary_json.is_file()
        else {}
    )
    summary["rpk_books"] = merged_rows
    summary["rpk_packs"] = int(distill_summary.get("rpk_shards_built", 0))
    summary["rpk_final_bytes"] = int(distill_summary.get("total_final_rpk_bytes", 0))
    summary["rpk_source_bytes"] = int(distill_summary.get("total_source_bytes", 0))
    summary["rpk_compression_ratio"] = float(distill_summary.get("overall_ratio_vs_source", 0.0))
    summary["rpk_tier2_assets"] = int(
        (distill_summary.get("tier2_asset_pool") or {}).get("unique_assets", 0)
    )
    summary["rpk_pinned_codec_id"] = args.codec_id if dict_trained else None
    summary["total_documents"] = int(summary.get("total_documents", 0)) + merged_rows
    args.summary_json.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    print(
        json.dumps(
            {
                "rpk_books_merged": merged_rows,
                "rpk_packs": summary["rpk_packs"],
                "rpk_compression_ratio": summary["rpk_compression_ratio"],
                "rpk_final_bytes": summary["rpk_final_bytes"],
                "rpk_pinned_codec_id": summary["rpk_pinned_codec_id"],
                "pin_json": str(pin_path) if dict_trained else None,
            },
            indent=2,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
