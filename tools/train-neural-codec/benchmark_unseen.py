"""Benchmark an exported `RNLM2` `.rnlm` artifact on strictly unseen `.rbk` books & package it.

Invokes `core-distiller package-neural-codec` to:
1. Verify SHA-256 and `RNLM2` structure.
2. Package pure `BEP 52` BitTorrent v2 `<codec_id>.rnlm.torrent` and validated `<codec_id>.pin.json`.
3. Run a strict lossless unseen-corpus benchmark against `zstd -6`, `zstd -19`, and optional `ZstdDict`.
4. Emit `<output_dir>/benchmark_summary.md` and `<output_dir>/benchmark_summary.json`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional


def find_core_distiller(explicit: Optional[Path] = None) -> Path:
    if explicit is not None:
        if not explicit.is_file():
            raise FileNotFoundError(f"--core-distiller-bin not found: {explicit}")
        return explicit
    repo_root = Path(__file__).resolve().parents[2]
    exe = "core-distiller.exe" if os.name == "nt" else "core-distiller"
    for cand in (
        repo_root / "target" / "release" / exe,
        repo_root / "target" / "debug" / exe,
    ):
        if cand.is_file():
            return cand
    found = shutil.which("core-distiller")
    if found:
        return Path(found)
    raise FileNotFoundError(
        "Could not locate `core-distiller`. Build it with: "
        "`cargo build --release -p core-distiller` or pass --core-distiller-bin."
    )


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def format_markdown_table(report: Dict[str, Any]) -> str:
    bench = report["benchmark"]
    raw_bytes = int(bench["raw_rbk_bytes"])
    lines = [
        f"### Unseen Corpus Benchmark — `{report['codec_id']}`",
        "",
        f"- **Model:** `{report['model_byte_len']:,}` bytes (`{report['param_count']:,}` params, RNLM v{report['rnlm_version']})",
        f"- **SHA-256:** `{report['artifact_sha256']}`",
        f"- **Books benchmarked:** {bench['books_benchmarked']} (`{raw_bytes:,}` raw `.rbk` bytes, {bench['total_chunks']} chunks)",
        f"- **Lossless verified:** `{bench['lossless_verified']}`",
        "",
        "| Codec | Bytes | Bits/Byte (bpb) | Ratio vs `.rbk` | Decode KB/s | Latency (ms/chunk) |",
        "| :--- | ---: | ---: | ---: | ---: | ---: |",
        f"| Raw `.rbk` | {raw_bytes:,} | 8.000 | 1.00× | — | — |",
        f"| `zstd -6` | {int(bench['zstd6_bytes']):,} | {float(bench['zstd6_bpb']):.3f} | {raw_bytes / max(int(bench['zstd6_bytes']), 1):.2f}× | — | — |",
        f"| `zstd -19` | {int(bench['zstd19_bytes']):,} | {float(bench['zstd19_bpb']):.3f} | {raw_bytes / max(int(bench['zstd19_bytes']), 1):.2f}× | — | — |",
    ]
    if bench.get("zstd_dict_bytes") is not None:
        zd_bytes = int(bench["zstd_dict_bytes"])
        lines.append(
            f"| Stage A `ZstdDict` | {zd_bytes:,} | {float(bench['zstd_dict_bpb']):.3f} | {raw_bytes / max(zd_bytes, 1):.2f}× | — | — |"
        )
    lines.append(
        f"| **Stage B `NeuralAns` (RNLM2)** | **{int(bench['neural_ans_bytes']):,}** | **{float(bench['neural_ans_bpb']):.3f}** | **{float(bench['ratio_vs_rbk']):.2f}×** | **{float(bench['decode_kb_per_sec']):.2f}** | **{float(bench['ms_per_chunk']):.2f}** |"
    )
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Benchmark exported RNLM2 .rnlm on unseen_eval/ and emit .torrent + .pin.json"
    )
    parser.add_argument("--model", type=Path, required=True)
    parser.add_argument("--unseen-dir", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--zstd-dict", type=Path, default=None)
    parser.add_argument("--language", type=str, default="multi")
    parser.add_argument("--domain", type=str, default="all")
    parser.add_argument("--model-version", type=int, default=1)
    parser.add_argument("--codec-id", type=str, default=None)
    parser.add_argument("--chunk-size", type=int, default=16_384)
    parser.add_argument("--max-books", type=int, default=0)
    parser.add_argument("--mirror-url", action="append", default=[])
    parser.add_argument("--core-distiller-bin", type=Path, default=None)
    args = parser.parse_args()

    core_distiller = find_core_distiller(args.core_distiller_bin)
    expected_sha = _sha256_file(args.model)

    cmd: List[str] = [
        str(core_distiller),
        "package-neural-codec",
        "--model",
        str(args.model),
        "--expected-sha256",
        expected_sha,
        "--output-dir",
        str(args.output_dir),
        "--language",
        args.language,
        "--domain",
        args.domain,
        "--model-version",
        str(args.model_version),
        "--benchmark-dir",
        str(args.unseen_dir),
        "--chunk-size",
        str(args.chunk_size),
        "--max-benchmark-books",
        str(args.max_books),
    ]
    if args.codec_id:
        cmd.extend(["--codec-id", args.codec_id])
    if args.zstd_dict is not None:
        cmd.extend(["--zstd-dict", str(args.zstd_dict)])
    for url in args.mirror_url:
        cmd.extend(["--mirror-url", url])

    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"core-distiller package-neural-codec failed (exit {proc.returncode}):\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )

    report: Dict[str, Any] = json.loads(proc.stdout)
    bench = report.get("benchmark")
    if not bench or bench.get("lossless_verified") is not True:
        raise AssertionError("benchmark report missing lossless_verified == True")

    md = format_markdown_table(report)
    args.output_dir.mkdir(parents=True, exist_ok=True)
    (args.output_dir / "benchmark_summary.md").write_text(md, encoding="utf-8")
    (args.output_dir / "benchmark_summary.json").write_text(
        json.dumps(report, indent=2) + "\n", encoding="utf-8"
    )
    print(md)
    return 0


if __name__ == "__main__":
    sys.exit(main())
