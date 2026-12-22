"""Zero-torrent streaming corpus preparation for Raivo-Archive Stage B (`RNLM2` / RWKV-7).

Streams public-domain & open-access books/papers from Hugging Face (`common-pile/project_gutenberg`,
`PleIAs/common_corpus`, optional `common-pile/arxiv_papers`) and/or local EPUB/FB2/PDF/MD/TXT books
through `core-distiller emit-rbk-corpus`, producing:
- `<out_dir>/train.bin` (`uint16` LE memmap aligned to `RNS2` chunk boundaries with BOS + prompt)
- `<out_dir>/val.bin` (`uint16` LE memmap)
- `<out_dir>/unseen_eval/*.rbk` (strictly held-out books never seen during training/val)
- `<out_dir>/dataset_meta.json` (exact raw-byte and token counts for direct `val_bpb` reporting)
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import random
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, BinaryIO, Dict, Iterator, List, Optional, Tuple

from rwkv_vocab import (
    RWKV7_BOS_TOKEN,
    RwkvWorldTokenizer,
    download_rwkv_vocab,
    sha256_file,
)

RBKC_MAGIC = b"RBKC"
RBKC_VERSION = 1
DEFAULT_CHUNK_SIZE = 16 * 1024

SYNTHETIC_EXTRAS: Tuple[bytes, ...] = (
    b"the ",
    b"The ",
    b"and ",
    b"of ",
    b"in ",
    b"to ",
    b"ing",
    b"tion",
    b"observatory",
    b"archival",
    b"[lang=",
    b"][year=",
    b"][is_stem=",
    b"][domain=",
    b"][author=",
    b"][title=",
    "日本語".encode("utf-8"),
    "Привет".encode("utf-8"),
    "العربية".encode("utf-8"),
)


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


def _read_exact(stream: BinaryIO, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)


def read_rbkc_stream(stream: BinaryIO) -> Iterator[Tuple[bytes, bytes]]:
    """Yield `(prompt_bytes, rbk_bytes)` pairs from a binary `RBKC` v1 stream."""
    header = _read_exact(stream, 8)
    if len(header) < 8:
        raise ValueError(f"truncated RBKC header ({len(header)} bytes)")
    magic, version = struct.unpack("<4sI", header)
    if magic != RBKC_MAGIC:
        raise ValueError(f"invalid RBKC magic: {magic!r}")
    if version != RBKC_VERSION:
        raise ValueError(f"unsupported RBKC version: {version}")

    while True:
        plen_raw = _read_exact(stream, 4)
        if not plen_raw:
            break
        if len(plen_raw) < 4:
            raise ValueError("truncated RBKC prompt length")
        (plen,) = struct.unpack("<I", plen_raw)
        prompt_bytes = _read_exact(stream, plen)
        if len(prompt_bytes) < plen:
            raise ValueError("truncated RBKC prompt bytes")

        rlen_raw = _read_exact(stream, 4)
        if len(rlen_raw) < 4:
            raise ValueError("truncated RBKC rbk length")
        (rlen,) = struct.unpack("<I", rlen_raw)
        rbk_bytes = _read_exact(stream, rlen)
        if len(rbk_bytes) < rlen:
            raise ValueError("truncated RBKC rbk bytes")
        yield prompt_bytes, rbk_bytes


def _extract_ndjson_record(
    row: Dict[str, Any], default_domain: str, default_lang: Optional[str] = None
) -> Optional[Dict[str, Any]]:
    text = row.get("text") or row.get("content") or row.get("body") or ""
    if not isinstance(text, str) or len(text.strip()) < 256:
        return None
    title = row.get("title") or row.get("name") or row.get("identifier")
    author = row.get("author") or row.get("creator")
    authors = row.get("authors") if isinstance(row.get("authors"), list) else []
    lang = row.get("language") or row.get("lang") or default_lang
    year_val = row.get("year") or row.get("date") or row.get("publication_year")
    year_int: Optional[int] = None
    if isinstance(year_val, int):
        year_int = year_val
    elif isinstance(year_val, str):
        digits = "".join(ch for ch in year_val[:4] if ch.isdigit())
        if len(digits) == 4:
            year_int = int(digits)
    domain = row.get("domain") or row.get("collection") or default_domain
    rec: Dict[str, Any] = {
        "text": text[:200_000],  # cap huge single volumes so sampling stays diverse
        "domain": str(domain),
        "format": "txt",
    }
    if isinstance(title, str) and title.strip():
        rec["title"] = title.strip()[:200]
    if isinstance(author, str) and author.strip():
        rec["author"] = author.strip()[:120]
    if authors:
        rec["authors"] = [str(a).strip()[:120] for a in authors if str(a).strip()][:5]
    if isinstance(lang, str) and lang.strip():
        rec["language"] = lang.strip()[:16]
    if year_int is not None:
        rec["year"] = year_int
    return rec


def _stream_hf_to_ndjson(
    target_bytes: int, include_arxiv: bool, seed: int, out_path: Path
) -> int:
    """Stream open-access/public-domain rows from Hugging Face into a temp NDJSON file."""
    from datasets import load_dataset  # type: ignore

    sources: List[Tuple[str, Optional[str], str, Optional[str], float]] = [
        ("common-pile/project_gutenberg", None, "prose", "en", 0.45),
        ("PleIAs/common_corpus", None, "culture", None, 0.35 if include_arxiv else 0.55),
    ]
    if include_arxiv:
        sources.append(("common-pile/arxiv_papers", None, "physics", "en", 0.20))

    written = 0
    total_text_bytes = 0
    rng = random.Random(seed)
    with out_path.open("w", encoding="utf-8") as fout:
        for repo, config, domain, default_lang, share in sources:
            budget = max(int(target_bytes * share), 1)
            src_bytes = 0
            print(f"[prepare_corpus] streaming {repo} (budget={budget / (1024 * 1024):.1f} MiB)...")
            try:
                ds = load_dataset(
                    repo,
                    name=config,
                    split="train",
                    streaming=True,
                )
            except Exception as err:  # noqa: BLE001
                print(f"[prepare_corpus] warning: skipping {repo}: {err}", file=sys.stderr)
                continue
            ds = ds.shuffle(seed=rng.randint(0, 1_000_000), buffer_size=256)
            for row in ds:
                rec = _extract_ndjson_record(row, default_domain=domain, default_lang=default_lang)
                if rec is None:
                    continue
                line = json.dumps(rec, ensure_ascii=False)
                fout.write(line + "\n")
                b_len = len(rec["text"].encode("utf-8"))
                src_bytes += b_len
                total_text_bytes += b_len
                written += 1
                if src_bytes >= budget:
                    break
            print(
                f"[prepare_corpus] collected {src_bytes / (1024 * 1024):.1f} MiB from {repo}"
            )
    print(
        f"[prepare_corpus] HF total: {written} docs ({total_text_bytes / (1024 * 1024):.1f} MiB text)"
    )
    return written


def _run_emit_rbk_corpus(
    core_distiller: Path,
    ndjson_path: Optional[Path],
    books_dir: Optional[Path],
    min_text_bytes: int,
    rbkc_out: Path,
) -> None:
    cmd = [
        str(core_distiller),
        "emit-rbk-corpus",
        "--output",
        str(rbkc_out),
        "--min-text-bytes",
        str(min_text_bytes),
    ]
    if ndjson_path is not None:
        cmd.extend(["--input", str(ndjson_path)])
    if books_dir is not None:
        cmd.extend(["--books-dir", str(books_dir)])
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"core-distiller emit-rbk-corpus failed (exit {proc.returncode}):\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )


def _write_split_tokens(
    items: List[Tuple[bytes, bytes, str]],
    tokenizer: RwkvWorldTokenizer,
    chunk_size: int,
    out_path: Path,
) -> Dict[str, int]:
    tmp_path = out_path.with_suffix(out_path.suffix + ".tmp")
    raw_bytes = 0
    payload_tokens = 0
    total_tokens = 0
    chunk_count = 0

    with tmp_path.open("wb") as f:
        for prompt_bytes, rbk_bytes, _sha in items:
            raw_bytes += len(rbk_bytes)
            p_toks = tokenizer.encode_bytes(prompt_bytes)
            for off in range(0, len(rbk_bytes), chunk_size):
                chunk = rbk_bytes[off : off + chunk_size]
                c_toks = tokenizer.encode_bytes(chunk)
                seq = [RWKV7_BOS_TOKEN] + p_toks + c_toks
                f.write(struct.pack(f"<{len(seq)}H", *seq))
                payload_tokens += len(c_toks)
                total_tokens += len(seq)
                chunk_count += 1
    os.replace(tmp_path, out_path)
    return {
        "books": len(items),
        "chunks": chunk_count,
        "raw_rbk_bytes": raw_bytes,
        "payload_tokens": payload_tokens,
        "total_tokens": total_tokens,
    }


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Zero-torrent streaming corpus preparation -> train.bin / val.bin / unseen_eval/"
    )
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--target-mb", type=float, default=250.0)
    parser.add_argument("--unseen-count", type=int, default=50)
    parser.add_argument("--val-ratio", type=float, default=0.05)
    parser.add_argument("--chunk-size", type=int, default=DEFAULT_CHUNK_SIZE)
    parser.add_argument("--min-text-bytes", type=int, default=128)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--include-arxiv", action="store_true")
    parser.add_argument("--local-only", action="store_true")
    parser.add_argument("--local-books-dir", type=Path, default=None)
    parser.add_argument("--ndjson-input", type=Path, default=None)
    parser.add_argument("--vocab", type=Path, default=None)
    parser.add_argument(
        "--synthetic-vocab",
        action="store_true",
        help="Use compact byte-level + extras vocab (offline CI tests only).",
    )
    parser.add_argument("--core-distiller-bin", type=Path, default=None)
    args = parser.parse_args()

    out_dir: Path = args.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)
    unseen_dir = out_dir / "unseen_eval"
    unseen_dir.mkdir(parents=True, exist_ok=True)

    core_distiller = find_core_distiller(args.core_distiller_bin)

    if args.synthetic_vocab:
        tokenizer = RwkvWorldTokenizer.byte_level_with_extras(SYNTHETIC_EXTRAS)
        vocab_path_str: Optional[str] = None
        vocab_sha256: Optional[str] = None
    else:
        vocab_path = args.vocab or (out_dir / "rwkv_vocab_v20230424.txt")
        vocab_path = download_rwkv_vocab(vocab_path)
        tokenizer = RwkvWorldTokenizer.from_vocab_txt(vocab_path)
        vocab_path_str = str(vocab_path)
        vocab_sha256 = sha256_file(vocab_path)

    with tempfile.TemporaryDirectory(prefix="raivo_prep_") as td:
        tmp_dir = Path(td)
        combined_books: Dict[str, Tuple[bytes, bytes, str]] = {}

        def _ingest_rbkc(rbkc_path: Path) -> None:
            with rbkc_path.open("rb") as f:
                for prompt_bytes, rbk_bytes in read_rbkc_stream(f):
                    digest = hashlib.sha256(rbk_bytes).hexdigest()
                    if digest not in combined_books:
                        combined_books[digest] = (prompt_bytes, rbk_bytes, digest)

        # 1. Optional HF streaming source
        if not args.local_only:
            hf_ndjson = tmp_dir / "hf_stream.ndjson"
            count = _stream_hf_to_ndjson(
                target_bytes=int(args.target_mb * 1024 * 1024),
                include_arxiv=args.include_arxiv,
                seed=args.seed,
                out_path=hf_ndjson,
            )
            if count > 0:
                rbkc_hf = tmp_dir / "hf.rbkc"
                _run_emit_rbk_corpus(
                    core_distiller, hf_ndjson, None, args.min_text_bytes, rbkc_hf
                )
                _ingest_rbkc(rbkc_hf)

        # 2. Local NDJSON and/or local EPUB/FB2/PDF/MD/TXT books
        if args.ndjson_input is not None or args.local_books_dir is not None:
            rbkc_local = tmp_dir / "local.rbkc"
            _run_emit_rbk_corpus(
                core_distiller,
                args.ndjson_input,
                args.local_books_dir,
                args.min_text_bytes,
                rbkc_local,
            )
            _ingest_rbkc(rbkc_local)

    if not combined_books:
        print(
            "error: prepare_corpus emitted 0 valid .rbk books. Check input flags or network.",
            file=sys.stderr,
        )
        return 1

    # Deterministic deduplicated shuffle + split
    records = sorted(combined_books.values(), key=lambda t: t[2])
    rng = random.Random(args.seed)
    rng.shuffle(records)

    total = len(records)
    if total >= 3:
        unseen_n = min(max(args.unseen_count, 0), total - 2)
    else:
        unseen_n = 0
    unseen_items = records[:unseen_n]
    rem_items = records[unseen_n:]

    if len(rem_items) >= 2:
        val_n = max(1, min(int(round(len(rem_items) * args.val_ratio)), len(rem_items) - 1))
    else:
        val_n = 0
    val_items = rem_items[:val_n]
    train_items = rem_items[val_n:]

    # Save held-out unseen_eval/*.rbk (strictly disjoint from train/val)
    unseen_raw_bytes = 0
    for existing in unseen_dir.glob("*.rbk"):
        existing.unlink()
    for idx, (_prompt, rbk_bytes, digest) in enumerate(unseen_items):
        unseen_raw_bytes += len(rbk_bytes)
        (unseen_dir / f"{idx:04d}_{digest[:16]}.rbk").write_bytes(rbk_bytes)

    train_stats = _write_split_tokens(
        train_items, tokenizer, args.chunk_size, out_dir / "train.bin"
    )
    val_stats = _write_split_tokens(
        val_items, tokenizer, args.chunk_size, out_dir / "val.bin"
    )

    meta = {
        "schema_version": 1,
        "vocab_size": tokenizer.vocab_size,
        "vocab_path": vocab_path_str,
        "vocab_sha256": vocab_sha256,
        "chunk_size": args.chunk_size,
        "seed": args.seed,
        "total_unique_books": total,
        "train_books": train_stats["books"],
        "train_chunks": train_stats["chunks"],
        "train_raw_rbk_bytes": train_stats["raw_rbk_bytes"],
        "train_payload_tokens": train_stats["payload_tokens"],
        "train_total_tokens": train_stats["total_tokens"],
        "val_books": val_stats["books"],
        "val_chunks": val_stats["chunks"],
        "val_raw_rbk_bytes": val_stats["raw_rbk_bytes"],
        "val_payload_tokens": val_stats["payload_tokens"],
        "val_total_tokens": val_stats["total_tokens"],
        "unseen_books": len(unseen_items),
        "unseen_raw_rbk_bytes": unseen_raw_bytes,
    }
    meta_path = out_dir / "dataset_meta.json"
    meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(meta, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
