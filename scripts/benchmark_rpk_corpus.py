#!/usr/bin/env python3
"""Repeatable real-corpus Project Gutenberg benchmark for Raivo Archive `.rbk` & `.rpk` Stage A.

Downloads (and caches in `/tmp/raivo_bench_epubs`) 30 public-domain Project Gutenberg EPUBs,
builds `core-distiller --release`, trains a Stage A `ZstdDict` dictionary, runs `distill-rpk`
with 256 KiB piece alignment, scans `RPF1` frame headers for exact per-frame padding metrics,
and prints a ground-truth Markdown benchmark table comparing:
  - Raw EPUB bytes
  - Compact streaming CBOR `.rbk` bytes
  - Deduplicated Tier 2 assets (2-level sharded + SQLite pool)
  - Stage A `.rpk` solid pack bytes & effective compression ratios
  - Exact frame piece counts (1-piece vs multi-piece) & inter-frame padding %
  - Dict training and distill + pack throughput
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

USER_AGENT = "raivo-archive-bench/0.13 (+https://github.com/Raviolli1/Raivo-Archive)"

BENCHMARK_BOOKS: list[tuple[int, str]] = [
    (1342, "Pride and Prejudice"),
    (84, "Frankenstein; Or, The Modern Prometheus"),
    (2701, "Moby-Dick; or, The Whale"),
    (11, "Alice's Adventures in Wonderland"),
    (1661, "The Adventures of Sherlock Holmes"),
    (345, "Dracula"),
    (174, "The Picture of Dorian Gray"),
    (1260, "Jane Eyre: An Autobiography"),
    (768, "Wuthering Heights"),
    (2554, "Crime and Punishment"),
    (2680, "Meditations"),
    (1497, "The Republic"),
    (132, "The Art of War"),
    (1228, "On the Origin of Species"),
    (1232, "The Prince"),
    (98, "A Tale of Two Cities"),
    (1400, "Great Expectations"),
    (1727, "The Odyssey"),
    (6130, "The Iliad"),
    (1184, "The Count of Monte Cristo"),
    (35, "The Time Machine"),
    (36, "The War of the Worlds"),
    (164, "Twenty Thousand Leagues Under the Sea"),
    (120, "Treasure Island"),
    (43, "The Strange Case of Dr. Jekyll and Mr. Hyde"),
    (5200, "Metamorphosis"),
    (219, "Heart of Darkness"),
    (74, "The Adventures of Tom Sawyer"),
    (76, "Adventures of Huckleberry Finn"),
    (1080, "A Modest Proposal"),
]


def download_epub(book_id: int, dest: Path, timeout: int = 30) -> bool:
    if dest.is_file() and dest.stat().st_size > 4096:
        return True
    urls = [
        f"https://www.gutenberg.org/cache/epub/{book_id}/pg{book_id}-images-3.epub",
        f"https://www.gutenberg.org/ebooks/{book_id}.epub3.images",
        f"https://www.gutenberg.org/cache/epub/{book_id}/pg{book_id}.epub",
    ]
    for url in urls:
        req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                data = resp.read()
            if len(data) > 4096 and data[:2] == b"PK":
                dest.write_bytes(data)
                return True
        except (urllib.error.URLError, TimeoutError, OSError):
            continue
    return False


def fmt_bytes(n: float) -> str:
    val = float(n)
    for unit in ("B", "KiB", "MiB", "GiB"):
        if val < 1024.0 or unit == "GiB":
            return f"{val:.1f} {unit}" if unit != "B" else f"{int(val)} B"
        val /= 1024.0
    return f"{n} B"


def run(cmd: list[str], env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, check=True, text=True, capture_output=True, env=env)


def scan_rpk_frames(rpk_path: Path, default_piece_size: int) -> dict[str, int]:
    data = rpk_path.read_bytes()
    if len(data) < 64 + 48 or data[:4] != b"RPK1":
        return {"frames": 0, "one_piece": 0, "multi_piece": 0, "piece0_pad": 0, "frame_wire": 0, "frame_pad": 0}
    _magic, _ver, piece_len, _flags, dict_len = struct.unpack("<4sIIII", data[:20])
    piece_len = piece_len or default_piece_size
    footer_off = struct.unpack("<Q", data[-48:-40])[0]
    hdr_end = 64 + dict_len
    piece0_pad = (piece_len - (hdr_end % piece_len)) % piece_len

    pos = hdr_end + piece0_pad
    frames = 0
    one_piece = 0
    multi_piece = 0
    frame_wire = 0
    frame_pad = 0
    while pos < footer_off:
        if data[pos : pos + 4] != b"RPF1":
            break
        _fm, _cflag, _fflags, _entries, _uncomp, comp, _crc = struct.unpack("<4sBBHIII", data[pos : pos + 20])
        wire = 52 + comp
        pieces = (wire + piece_len - 1) // piece_len
        pad = pieces * piece_len - wire
        frames += 1
        if pieces == 1:
            one_piece += 1
        else:
            multi_piece += 1
        frame_wire += wire
        frame_pad += pad
        pos += pieces * piece_len
    return {
        "frames": frames,
        "one_piece": one_piece,
        "multi_piece": multi_piece,
        "piece0_pad": piece0_pad,
        "frame_wire": frame_wire,
        "frame_pad": frame_pad,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Benchmark Raivo .rbk/.rpk compression on real Gutenberg EPUBs.")
    parser.add_argument("--cache-dir", type=Path, default=Path("/tmp/raivo_bench_epubs"))
    parser.add_argument("--max-books", type=int, default=30)
    parser.add_argument("--piece-size", type=int, default=262_144)
    parser.add_argument("--zstd-level", type=int, default=6)
    parser.add_argument("--max-books-per-frame", type=int, default=12)
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    args.cache_dir.mkdir(parents=True, exist_ok=True)

    print(f"[bench] Caching up to {args.max_books} Project Gutenberg EPUBs in {args.cache_dir}...")
    selected: list[Path] = []
    for book_id, title in BENCHMARK_BOOKS[: args.max_books]:
        dest = args.cache_dir / f"pg{book_id}.epub"
        if download_epub(book_id, dest):
            selected.append(dest)
            print(f"  ok  #{book_id:<5} {title} ({fmt_bytes(dest.stat().st_size)})")
        else:
            print(f"  skip #{book_id:<4} {title}", file=sys.stderr)

    if not selected:
        print("[bench] ERROR: no EPUBs could be downloaded.", file=sys.stderr)
        return 1

    raw_epub_total = sum(p.stat().st_size for p in selected)

    env = dict(os.environ)
    env["CARGO_INCREMENTAL"] = "0"
    print("[bench] Building core-distiller (--release)...")
    run(["cargo", "build", "--release", "-p", "core-distiller"], env=env)
    distiller = repo_root / "target" / "release" / "core-distiller"

    with tempfile.TemporaryDirectory(prefix="raivo_bench_run_") as tmp_str:
        tmp = Path(tmp_str)
        inputs_dir = tmp / "inputs"
        inputs_dir.mkdir()
        for p in selected:
            shutil.copy2(p, inputs_dir / p.name)

        codecs_dir = tmp / "codecs"
        out_dir = tmp / "rpk_out"
        codecs_dir.mkdir()
        out_dir.mkdir()

        t0 = time.perf_counter()
        run(
            [
                str(distiller),
                "train-dict",
                "--input-dir",
                str(inputs_dir),
                "--output-dir",
                str(codecs_dir),
                "--language",
                "en",
                "--domain",
                "prose",
                "--dict-version",
                "1",
                "--codec-id",
                "raivo-dict-en-prose-v1",
                "--max-dict-bytes",
                "114688",
                "--skip-missing",
            ],
            env=env,
        )
        dict_secs = time.perf_counter() - t0
        dict_path = codecs_dir / "raivo-dict-en-prose-v1.zdict"
        dict_bytes = dict_path.stat().st_size if dict_path.is_file() else 0

        t1 = time.perf_counter()
        run(
            [
                str(distiller),
                "distill-rpk",
                "--input-dir",
                str(inputs_dir),
                "--output-dir",
                str(out_dir),
                "--piece-size",
                str(args.piece_size),
                "--max-books-per-frame",
                str(args.max_books_per_frame),
                "--zstd-level",
                str(args.zstd_level),
                "--dict-dir",
                str(codecs_dir),
                "--skip-missing",
            ],
            env=env,
        )
        pack_secs = time.perf_counter() - t1

        summary = json.loads((out_dir / "rpk_distill_summary.json").read_text(encoding="utf-8"))
        packs = sorted((out_dir / "packs").glob("*.rpk"))
        rpk_total = int(summary.get("total_final_rpk_bytes", sum(p.stat().st_size for p in packs)))
        total_raw_rbk = int(summary.get("total_raw_rbk_bytes", 0))
        total_solid_comp = int(summary.get("total_solid_compressed_bytes", 0))
        book_count = int(summary.get("books_distilled", len(selected)))
        skipped = int(summary.get("books_skipped", 0))
        total_frames = int(summary.get("solid_frames_built", 0))
        tier2_info = summary.get("tier2_asset_pool") or {}
        tier2_total = int(tier2_info.get("unique_bytes", 0))
        tier2_assets = int(tier2_info.get("unique_assets", 0))

        scan_totals = {"frames": 0, "one_piece": 0, "multi_piece": 0, "piece0_pad": 0, "frame_wire": 0, "frame_pad": 0}
        for rp in packs:
            st = scan_rpk_frames(rp, args.piece_size)
            for k in scan_totals:
                scan_totals[k] += st[k]

        frame_cap = scan_totals["frame_wire"] + scan_totals["frame_pad"]
        frame_pad_pct = (scan_totals["frame_pad"] * 100.0 / frame_cap) if frame_cap > 0 else 0.0
        ratio_solid_vs_rbk = total_raw_rbk / max(1, total_solid_comp)
        ratio_solid_vs_epub = raw_epub_total / max(1, total_solid_comp)
        ratio_text_core = raw_epub_total / max(1, rpk_total)
        ratio_with_tier2 = raw_epub_total / max(1, rpk_total + tier2_total)

        print("\n## Real-Corpus Project Gutenberg Benchmark (Stage A `ZstdDict`)\n")
        print("| Metric | Value |")
        print("| :--- | :--- |")
        print(f"| Books distilled (skipped) | {book_count} ({skipped}) |")
        print(f"| Piece size / Zstd level | {fmt_bytes(args.piece_size)} / level {args.zstd_level} |")
        print(f"| Raw EPUB total | {fmt_bytes(raw_epub_total)} ({raw_epub_total:,} B) |")
        print(f"| Compact `.rbk` CBOR total | {fmt_bytes(total_raw_rbk)} ({total_raw_rbk:,} B) |")
        print(f"| Stage A dictionary (`zdict`) | {fmt_bytes(dict_bytes)} ({dict_bytes:,} B) |")
        print(f"| Solid compressed frames | {fmt_bytes(total_solid_comp)} ({total_frames} frames: {scan_totals['one_piece']}×1p, {scan_totals['multi_piece']}×multi) |")
        print(f"| Frame alignment pad (excl. Piece 0) | {fmt_bytes(scan_totals['frame_pad'])} ({frame_pad_pct:.2f}% of frame pieces) |")
        print(f"| Piece 0 shard header pad | {fmt_bytes(scan_totals['piece0_pad'])} |")
        print(f"| Final `.rpk` text core | {fmt_bytes(rpk_total)} ({rpk_total:,} B) |")
        print(f"| Tier 2 deduplicated assets | {fmt_bytes(tier2_total)} ({tier2_assets} unique blobs) |")
        print(f"| Ratio: `.rbk` / solid compressed | **{ratio_solid_vs_rbk:.2f}×** |")
        print(f"| Ratio: raw EPUB / solid compressed | **{ratio_solid_vs_epub:.2f}×** |")
        print(f"| Ratio: raw EPUB / `.rpk` text core | **{ratio_text_core:.2f}×** |")
        print(f"| Ratio: raw EPUB / (`.rpk` + Tier 2) | **{ratio_with_tier2:.2f}×** |")
        print(f"| Dict training time | {dict_secs:.2f}s |")
        print(f"| Distill + pack time | {pack_secs:.2f}s ({pack_secs / max(1, book_count) * 1000:.0f} ms/book) |")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
