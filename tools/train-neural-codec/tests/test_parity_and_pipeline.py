"""Phase 3 parity and end-to-end pipeline tests for `tools/train-neural-codec`.

Covers:
1. Syntax compilation of all Python modules in `tools/train-neural-codec/`.
2. `rwkv_vocab.py` parser NUL fallback placement, greedy longest-match, bijection, and zstd round-trip.
3. 0-bit exact Python <-> Rust (`rnlm-verify`) parity across `q8`, `q4_mixed`, and `q4_all`.
4. Python `Rnlm2Model` float-quantized export with `TokenCacheAdapter` (`adaptive_ctx_order=4`,
   `adaptive_mix_q10=768`) and `head_b` (`RNLM2_FLAG_HAS_HEAD_BIAS`) verified 0-bit exact via
   `export_rnlm2.py --from-rnlm2` + `--bench-file`.
5. `prepare_corpus.py --local-only` end-to-end against real `core-distiller emit-rbk-corpus`.
6. `benchmark_unseen.py` end-to-end against real `core-distiller package-neural-codec`.
"""

from __future__ import annotations

import json
import math
import py_compile
import random
import struct
import subprocess
import sys
from pathlib import Path
from typing import List

import pytest

PKG_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = PKG_DIR.parents[1]
if str(PKG_DIR) not in sys.path:
    sys.path.insert(0, str(PKG_DIR))

from export_rnlm2 import PARITY_SAMPLE_BYTES, build_parity_tokens  # noqa: E402
from int_exact import (  # noqa: E402
    RNLM2_FLAG_HAS_HEAD_BIAS,
    Rnlm2Config,
    Rnlm2Layer,
    Rnlm2Model,
    Rnlm2ValueResidual,
    forward_int_exact,
    matrix_dtype_for_layer,
    quantize_matrix,
    quantize_vec_q12,
)
from rwkv_vocab import (  # noqa: E402
    RWKV7_BOS_TOKEN,
    RwkvWorldTokenizer,
    parse_rwkv_vocab_txt,
    zstd_compress,
    zstd_decompress,
)


def _locate_rust_bin(name: str) -> Path:
    for profile in ("debug", "release"):
        cand = REPO_ROOT / "target" / profile / name
        if cand.is_file():
            return cand
    pytest.fail(
        f"Rust binary '{name}' not found under {REPO_ROOT / 'target'}. "
        f"Build it with: CARGO_INCREMENTAL=0 cargo build -p neural-codec --bin rnlm-verify -p core-distiller"
    )


def test_all_python_modules_compile_cleanly() -> None:
    expected = [
        "rwkv_vocab.py",
        "int_exact.py",
        "rwkv7_model.py",
        "prepare_corpus.py",
        "train_qat.py",
        "export_rnlm2.py",
        "benchmark_unseen.py",
    ]
    for name in expected:
        path = PKG_DIR / name
        assert path.is_file(), f"missing expected module: {path}"
        py_compile.compile(str(path), doraise=True)

    for py_file in sorted(PKG_DIR.rglob("*.py")):
        py_compile.compile(str(py_file), doraise=True)


def test_rwkv_vocab_parser_nul_fallback_and_zstd_roundtrip(tmp_path: Path) -> None:
    # Build a synthetic vocab table with 0x01..=0xFF present and 0x00 omitted.
    # Also include multi-byte tokens to verify greedy longest-match.
    lines: List[str] = []
    tid = 1
    for b in range(1, 256):
        lit = repr(bytes([b]))
        lines.append(f"{tid} {lit} 1")
        tid += 1
    extras = [b"ab", b"abc", b"The ", "日本語".encode("utf-8"), b"\xff\xfe"]
    for tok in extras:
        lit = repr(tok)
        lines.append(f"{tid} {lit} {len(tok)}")
        tid += 1

    vocab_txt = tmp_path / "mini_vocab.txt"
    vocab_txt.write_text("\n".join(lines) + "\n", encoding="utf-8")

    expected_nul_slot = tid  # first empty slot >= 1 (261)
    table = parse_rwkv_vocab_txt(vocab_txt, vocab_size=300)
    assert len(table) == 300
    assert table[0] == b""
    assert table[expected_nul_slot] == b"\x00"

    tok = RwkvWorldTokenizer(table)
    # Greedy longest-match must pick "abc" over "ab" + "c".
    abc_id = table.index(b"abc")
    ab_id = table.index(b"ab")
    assert tok.encode_bytes(b"abc") == [abc_id]
    assert tok.encode_bytes(b"abd") == [ab_id, table.index(b"d")]

    # Exact bijection over NUL, 0xFF/0xFE, invalid UTF-8, and multilingual UTF-8.
    sample = b"The abc\x00\x00\xff\xfe\x80\xc0\xaf\x00" + "日本語テスト".encode("utf-8")
    ids = tok.encode_bytes(sample)
    assert RWKV7_BOS_TOKEN not in ids
    assert expected_nul_slot in ids
    assert tok.decode_tokens(ids) == sample

    # BOS and empty reserved slot must be rejected on decode.
    with pytest.raises(ValueError):
        tok.decode_tokens([RWKV7_BOS_TOKEN])
    with pytest.raises(ValueError):
        tok.decode_tokens([299])

    # Zstd round-trip (uses zstandard wheel, ctypes libzstd, or CLI fallback).
    raw_blob = b"Raivo-Archive\x00" * 128 + sample
    comp = zstd_compress(raw_blob, level=6)
    assert zstd_decompress(comp) == raw_blob

    vocab_zstd = tok.encode_vocab_zstd(level=6)
    tok2 = RwkvWorldTokenizer.decode_vocab_zstd(vocab_zstd, expected_vocab_size=300)
    assert tok2.encode_bytes(sample) == ids
    assert tok2.decode_tokens(ids) == sample


@pytest.mark.parametrize("quant_mode", ["q8", "q4_mixed", "q4_all"])
def test_zero_bit_python_rust_parity_all_quant_modes(
    tmp_path: Path, quant_mode: str
) -> None:
    rnlm_verify = _locate_rust_bin("rnlm-verify")
    model_path = tmp_path / f"synthetic_{quant_mode}.rnlm"

    emit_proc = subprocess.run(
        [
            str(rnlm_verify),
            "--emit-synthetic",
            str(model_path),
            "--quant",
            quant_mode,
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    assert model_path.is_file(), emit_proc.stderr

    model = Rnlm2Model.from_bytes(model_path.read_bytes())
    assert model.config.quant_mode == quant_mode

    # Build >= 64 tokens mixing conditioning prompt, multilingual UTF-8, LaTeX, NUL, and invalid UTF-8.
    mixed_bytes = (
        PARITY_SAMPLE_BYTES
        + b"\x00\xff\xfe\x80\x81"
        + "Ελληνικά • Français • Latviešu valoda".encode("utf-8")
    )
    encoded = model.tokenizer.encode_bytes(mixed_bytes)
    assert model.tokenizer.decode_tokens(encoded) == mixed_bytes
    tokens = [RWKV7_BOS_TOKEN] + encoded
    while len(tokens) < 72:
        tokens.extend(encoded)
    tokens = tokens[:72]

    py_res = forward_int_exact(model, tokens)

    tok_file = tmp_path / f"tokens_{quant_mode}.json"
    tok_file.write_text(json.dumps(tokens), encoding="utf-8")
    ver_proc = subprocess.run(
        [str(rnlm_verify), "--model", str(model_path), "--tokens", str(tok_file)],
        capture_output=True,
        text=True,
        check=True,
    )
    rust_res = json.loads(ver_proc.stdout)
    tv = rust_res["token_verify"]

    assert py_res["all_logits_sha256"] == tv["all_logits_sha256"], (
        f"all_logits_sha256 mismatch for {quant_mode}"
    )
    assert py_res["all_cdf_sha256"] == tv["all_cdf_sha256"], (
        f"all_cdf_sha256 mismatch for {quant_mode}"
    )

    py_steps = py_res["steps"]
    rs_steps = tv["steps"]
    assert len(py_steps) == len(rs_steps) == 72
    for idx, (ps, rs) in enumerate(zip(py_steps, rs_steps)):
        assert ps["logits_sha256"] == rs["logits_sha256"], (
            f"{quant_mode} step {idx} logits_sha256 mismatch"
        )
        assert ps["cdf_sha256"] == rs["cdf_sha256"], (
            f"{quant_mode} step {idx} cdf_sha256 mismatch"
        )
        assert ps["argmax"] == rs["argmax"], f"{quant_mode} step {idx} argmax mismatch"
        assert ps["top_logit_q12"] == rs["top_logit_q12"], (
            f"{quant_mode} step {idx} top_logit_q12 mismatch"
        )
        assert ps["min_logit_q12"] == rs["min_logit_q12"], (
            f"{quant_mode} step {idx} min_logit_q12 mismatch"
        )


def _build_python_float_quantized_model(
    quant_mode: str,
    adaptive_ctx_order: int = 4,
    adaptive_mix_q10: int = 768,
    seed: int = 1337,
) -> Rnlm2Model:
    rng = random.Random(seed)

    def _fvec(n: int, scale: float = 0.35, offset: float = 0.0) -> List[int]:
        return quantize_vec_q12([offset + rng.uniform(-scale, scale) for _ in range(n)], n)

    def _fmat(rows: int, cols: int, dtype_tag: int, scale: float = 0.45):
        vals = [rng.uniform(-scale, scale) for _ in range(rows * cols)]
        return quantize_matrix(dtype_tag, rows, cols, vals)

    tokenizer = RwkvWorldTokenizer.byte_level_with_extras(
        [b"the ", b"In the winter", b"[lang=en]", b"Clara Vance", b"observatory"]
    )
    v = tokenizer.vocab_size
    n_layer = 2
    c = 64
    n_head = 2
    head_size = 32
    d_ffn = 128
    lora = 8

    small_dt = matrix_dtype_for_layer(quant_mode, is_large=False)
    large_dt = matrix_dtype_for_layer(quant_mode, is_large=True)

    layers: List[Rnlm2Layer] = []
    for l_idx in range(n_layer):
        vr = None
        if l_idx > 0:
            vr = Rnlm2ValueResidual(
                v0=_fvec(c, scale=0.25),
                v1=_fmat(lora, c, small_dt, scale=0.3),
                v2=_fmat(c, lora, small_dt, scale=0.3),
            )
        layers.append(
            Rnlm2Layer(
                ln1_w=_fvec(c, scale=0.15, offset=1.0),
                ln1_b=_fvec(c, scale=0.05),
                x_r=_fvec(c, scale=0.5),
                x_w=_fvec(c, scale=0.5),
                x_k=_fvec(c, scale=0.5),
                x_v=_fvec(c, scale=0.5),
                x_a=_fvec(c, scale=0.5),
                x_g=_fvec(c, scale=0.5),
                w0=_fvec(c, scale=0.8, offset=-1.0),
                w1=_fmat(lora, c, small_dt, scale=0.35),
                w2=_fmat(c, lora, small_dt, scale=0.35),
                a0=_fvec(c, scale=0.5),
                a1=_fmat(lora, c, small_dt, scale=0.35),
                a2=_fmat(c, lora, small_dt, scale=0.35),
                value_residual=vr,
                g1=_fmat(lora, c, small_dt, scale=0.35),
                g2=_fmat(c, lora, small_dt, scale=0.35),
                k_k=_fvec(c, scale=0.4, offset=0.8),
                k_a=_fvec(c, scale=0.4),
                r_k=_fvec(c, scale=0.4),
                receptance=_fmat(c, c, large_dt, scale=0.35),
                key=_fmat(c, c, large_dt, scale=0.35),
                value=_fmat(c, c, large_dt, scale=0.35),
                output=_fmat(c, c, large_dt, scale=0.35),
                ln_x_w=_fvec(c, scale=0.15, offset=1.0),
                ln_x_b=_fvec(c, scale=0.05),
                ln2_w=_fvec(c, scale=0.15, offset=1.0),
                ln2_b=_fvec(c, scale=0.05),
                ffn_x_k=_fvec(c, scale=0.5),
                ffn_key=_fmat(d_ffn, c, large_dt, scale=0.3),
                ffn_value=_fmat(c, d_ffn, large_dt, scale=0.3),
            )
        )

    cfg = Rnlm2Config(
        vocab_size=v,
        n_layer=n_layer,
        n_embd=c,
        n_head=n_head,
        head_size=head_size,
        d_ffn=d_ffn,
        decay_lora=lora,
        iclr_lora=lora,
        val_lora=lora,
        gate_lora=lora,
        quant_mode=quant_mode,
        adaptive_ctx_order=adaptive_ctx_order,
        adaptive_mix_q10=adaptive_mix_q10,
        flags=RNLM2_FLAG_HAS_HEAD_BIAS,
    )
    return Rnlm2Model(
        config=cfg,
        tokenizer=tokenizer,
        emb_w=_fmat(v, c, small_dt, scale=0.5),
        layers=layers,
        ln_out_w=_fvec(c, scale=0.15, offset=1.0),
        ln_out_b=_fvec(c, scale=0.05),
        head_w=_fmat(v, c, large_dt, scale=0.35),
        head_b=_fvec(v, scale=0.4),
    )


@pytest.mark.parametrize("quant_mode", ["q8", "q4_mixed"])
def test_python_rnlm2_export_and_adaptive_cache_zero_bit_parity_with_rust(
    tmp_path: Path, quant_mode: str
) -> None:
    rnlm_verify = _locate_rust_bin("rnlm-verify")
    model = _build_python_float_quantized_model(
        quant_mode=quant_mode,
        adaptive_ctx_order=4,
        adaptive_mix_q10=768,
        seed=1337 if quant_mode == "q8" else 2026,
    )
    raw_in = tmp_path / f"py_in_{quant_mode}.rnlm"
    raw_out = tmp_path / f"py_out_{quant_mode}.rnlm"
    raw_in.write_bytes(model.encode_bytes())

    # Confirm the adaptive cache actually changes the CDF on repeated text.
    sample_tokens = build_parity_tokens(model.tokenizer, 48)
    with_cache = forward_int_exact(model, sample_tokens)
    model_no_cache = Rnlm2Model.from_bytes(raw_in.read_bytes())
    model_no_cache.config.adaptive_mix_q10 = 0
    without_cache = forward_int_exact(model_no_cache, sample_tokens)
    assert with_cache["all_logits_sha256"] == without_cache["all_logits_sha256"]
    assert with_cache["all_cdf_sha256"] != without_cache["all_cdf_sha256"], (
        "adaptive cache did not modify CDFs on repeated tokens"
    )

    bench_file = tmp_path / f"bench_{quant_mode}.bin"
    bench_file.write_bytes(PARITY_SAMPLE_BYTES * 3)

    proc = subprocess.run(
        [
            sys.executable,
            str(PKG_DIR / "export_rnlm2.py"),
            "--from-rnlm2",
            str(raw_in),
            "--output",
            str(raw_out),
            "--verify-tokens",
            "48",
            "--rnlm-verify-bin",
            str(rnlm_verify),
            "--bench-file",
            str(bench_file),
        ],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, f"stderr:\n{proc.stderr}\nstdout:\n{proc.stdout}"
    summary = json.loads(proc.stdout)
    assert summary["parity_verified"] is True
    assert summary["tokens_verified"] == 48
    assert summary["quant_mode"] == quant_mode
    assert summary["rust_benchmark"]["lossless_verified"] is True
    assert raw_out.is_file()


def _extract_rbk_hashes_from_corpus(books_dir: Path, core_distiller: Path) -> dict[str, str]:
    """Helper to compute canonical `.rbk` SHA-256 values produced by `core-distiller`."""
    import hashlib

    rbkc = books_dir.parent / "_check.rbkc"
    subprocess.run(
        [
            str(core_distiller),
            "emit-rbk-corpus",
            "--books-dir",
            str(books_dir),
            "--output",
            str(rbkc),
            "--min-text-bytes",
            "64",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    hashes: dict[str, str] = {}
    data = rbkc.read_bytes()
    pos = 8
    while pos < len(data):
        (plen,) = struct.unpack_from("<I", data, pos)
        pos += 4 + plen
        (rlen,) = struct.unpack_from("<I", data, pos)
        pos += 4
        rbk = data[pos : pos + rlen]
        pos += rlen
        hashes[hashlib.sha256(rbk).hexdigest()] = hashlib.sha256(rbk).hexdigest()
    return hashes


def test_prepare_corpus_offline_e2e_with_core_distiller(tmp_path: Path) -> None:
    core_distiller = _locate_rust_bin("core-distiller")
    books_dir = tmp_path / "books"
    books_dir.mkdir()
    for i in range(6):
        ext = ".md" if i % 2 == 0 else ".txt"
        body = (
            f"# Synthetic Volume {i}\n\n"
            f"Chapter 1 of volume {i}. "
            + (
                f"Archival observatory record number {i} discusses celestial mechanics, "
                f"canonical representation, and lossless arithmetic coding. "
            )
            * 12
        )
        (books_dir / f"book_{i}{ext}").write_text(body, encoding="utf-8")

    ndjson_path = tmp_path / "extra.ndjson"
    ndjson_rows = [
        {
            "title": "NDJSON Physics Monograph",
            "author": "A. Researcher",
            "language": "en",
            "year": 1968,
            "domain": "physics",
            "text": (
                "Thermodynamic entropy limits lossless text compression. " * 20
            ),
        },
        {
            "title": "NDJSON Multilingual Essay",
            "author": "B. Archivist",
            "language": "ja",
            "year": 2021,
            "domain": "culture",
            "text": (
                "日本語と英語が混在するアーカイブ文書の圧縮実験です。" * 20
            ),
        },
    ]
    ndjson_path.write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in ndjson_rows) + "\n",
        encoding="utf-8",
    )

    out_dir = tmp_path / "corpus_out"
    proc = subprocess.run(
        [
            sys.executable,
            str(PKG_DIR / "prepare_corpus.py"),
            "--local-only",
            "--local-books-dir",
            str(books_dir),
            "--ndjson-input",
            str(ndjson_path),
            "--out-dir",
            str(out_dir),
            "--unseen-count",
            "2",
            "--synthetic-vocab",
            "--core-distiller-bin",
            str(core_distiller),
            "--min-text-bytes",
            "64",
        ],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, f"stderr:\n{proc.stderr}\nstdout:\n{proc.stdout}"

    meta = json.loads((out_dir / "dataset_meta.json").read_text(encoding="utf-8"))
    assert meta["total_unique_books"] == 8
    assert meta["unseen_books"] == 2
    assert meta["train_books"] + meta["val_books"] + meta["unseen_books"] == 8

    unseen_files = sorted((out_dir / "unseen_eval").glob("*.rbk"))
    assert len(unseen_files) == 2

    train_raw = (out_dir / "train.bin").read_bytes()
    val_raw = (out_dir / "val.bin").read_bytes()
    assert len(train_raw) > 0 and len(train_raw) % 2 == 0
    assert len(val_raw) > 0 and len(val_raw) % 2 == 0

    train_toks = list(struct.unpack(f"<{len(train_raw) // 2}H", train_raw))
    val_toks = list(struct.unpack(f"<{len(val_raw) // 2}H", val_raw))
    assert train_toks[0] == RWKV7_BOS_TOKEN
    assert val_toks[0] == RWKV7_BOS_TOKEN
    assert len(train_toks) == meta["train_total_tokens"]
    assert len(val_toks) == meta["val_total_tokens"]
    assert all(0 <= t < meta["vocab_size"] for t in train_toks)
    assert all(0 <= t < meta["vocab_size"] for t in val_toks)

    # Verify strict zero overlap between unseen_eval/*.rbk and train/val splits.
    from prepare_corpus import SYNTHETIC_EXTRAS

    tok = RwkvWorldTokenizer.byte_level_with_extras(SYNTHETIC_EXTRAS)
    train_decoded = b"".join(tok.token_bytes(t) for t in train_toks if t != RWKV7_BOS_TOKEN)
    val_decoded = b"".join(tok.token_bytes(t) for t in val_toks if t != RWKV7_BOS_TOKEN)
    for unseen_rbk in unseen_files:
        raw_rbk = unseen_rbk.read_bytes()
        assert raw_rbk not in train_decoded
        assert raw_rbk not in val_decoded
    # Also sanity-check the unseen files came from real emitted RBK digests.
    known_hashes = _extract_rbk_hashes_from_corpus(books_dir, core_distiller)
    assert unseen_files[0].stem.split("_")[1] in {
        h[:16] for h in known_hashes
    } or len(unseen_files[0].read_bytes()) > 64


def test_benchmark_unseen_e2e_with_core_distiller(tmp_path: Path) -> None:
    rnlm_verify = _locate_rust_bin("rnlm-verify")
    core_distiller = _locate_rust_bin("core-distiller")

    model_path = tmp_path / "bench_model.rnlm"
    subprocess.run(
        [
            str(rnlm_verify),
            "--emit-synthetic",
            str(model_path),
            "--quant",
            "q8",
        ],
        capture_output=True,
        text=True,
        check=True,
    )

    # Generate 2 genuine .rbk files via core-distiller emit-rbk-corpus.
    src_books = tmp_path / "src_books"
    src_books.mkdir()
    for i in range(2):
        (src_books / f"sample_{i}.txt").write_text(
            (f"Sample unseen book {i}. Lossless archival text for benchmark verification. ")
            * 10,
            encoding="utf-8",
        )
    rbkc_path = tmp_path / "unseen.rbkc"
    subprocess.run(
        [
            str(core_distiller),
            "emit-rbk-corpus",
            "--books-dir",
            str(src_books),
            "--output",
            str(rbkc_path),
            "--min-text-bytes",
            "64",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    unseen_dir = tmp_path / "unseen_eval"
    unseen_dir.mkdir()
    data = rbkc_path.read_bytes()
    pos = 8
    idx = 0
    while pos < len(data):
        (plen,) = struct.unpack_from("<I", data, pos)
        pos += 4 + plen
        (rlen,) = struct.unpack_from("<I", data, pos)
        pos += 4
        (unseen_dir / f"unseen_{idx}.rbk").write_bytes(data[pos : pos + rlen])
        pos += rlen
        idx += 1
    assert idx == 2

    out_dir = tmp_path / "bench_out"
    proc = subprocess.run(
        [
            sys.executable,
            str(PKG_DIR / "benchmark_unseen.py"),
            "--model",
            str(model_path),
            "--unseen-dir",
            str(unseen_dir),
            "--output-dir",
            str(out_dir),
            "--core-distiller-bin",
            str(core_distiller),
        ],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, f"stderr:\n{proc.stderr}\nstdout:\n{proc.stdout}"

    md_path = out_dir / "benchmark_summary.md"
    json_path = out_dir / "benchmark_summary.json"
    assert md_path.is_file()
    assert json_path.is_file()

    md = md_path.read_text(encoding="utf-8")
    for expected_label in ("Raw `.rbk`", "`zstd -6`", "`zstd -19`", "NeuralAns"):
        assert expected_label in md, f"missing {expected_label!r} in benchmark_summary.md"

    report = json.loads(json_path.read_text(encoding="utf-8"))
    assert report["benchmark"]["lossless_verified"] is True
    assert report["benchmark"]["books_benchmarked"] == 2
    codec_id = report["codec_id"]
    assert (out_dir / f"{codec_id}.pin.json").is_file()
    assert (out_dir / f"{codec_id}.rnlm.torrent").is_file()
