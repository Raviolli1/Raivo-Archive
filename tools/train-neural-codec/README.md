# Raivo-Archive Stage B Neural Codec Training Pipeline (`RNLM2` / RWKV-7 World 0.1B)

> [!NOTE]
> **Work in Progress (Future Exploration):** This experimental neural codec pipeline lives on `feat/rwkv7-neural-codec` for future reference and is not currently relevant to the `main` Raivo Archive codebase.

Self-contained, **zero-torrent**, **12 GB VRAM / 32 GB RAM** PyTorch QAT training, `RNLM2` export,
and **0-bit Python ↔ Rust parity verification** pipeline targeting
`BlinkDL/rwkv7-g1` (`rwkv7-g1d-0.1b-20260129-ctx8192.pth`, Apache-2.0, 382 MB).

## Quantization Presets

| Preset | Weight Layout | `.rnlm` Size | Notes |
| :--- | :--- | :--- | :--- |
| **`q8`** *(default official pin)* | Per-row symmetric `Int8Row` everywhere | ~191 MB | Highest precision ceiling; zero group-quant noise |
| `q4_mixed` | `Int4Group64` on `R/K/V/O`, `ffn_key/value`, `head`; `Int8Row` on `emb` & LoRAs | ~125 MB | Nearly 2× lower CPU DRAM bandwidth |
| `q4_all` | `Int4Group64` on all matrices | ~101 MB | Smallest artifact download |

## Prerequisites (Linux or Windows RTX 12 GB VRAM)

### 0. Build the Rust helpers once

From the repository root:

```bash
cargo build --release -p neural-codec --bin rnlm-verify -p core-distiller
```

### 1. Create a Python virtual environment & install dependencies

**Linux:**
```bash
cd tools/train-neural-codec
python3 -m venv .venv
source .venv/bin/activate
pip install --upgrade pip
pip install torch --index-url https://download.pytorch.org/whl/cu124
pip install -e ".[dev]"
# Optional faster CUDA WKV-7 chunk kernel (requires Triton):
# pip install -e ".[fla]"
```

**Windows (PowerShell):**
```powershell
cd tools\train-neural-codec
py -3.12 -m venv .venv
.\.venv\Scripts\Activate.ps1
python -m pip install --upgrade pip
pip install torch --index-url https://download.pytorch.org/whl/cu124
pip install -e ".[dev]"
```

## End-to-End Workflow

### Step 1 — Zero-Torrent Streaming Data Prep (~5–10 min, < 2 GB disk)

Streams diverse public-domain & open-access books/papers from Hugging Face (`common-pile/project_gutenberg`,
`PleIAs/common_corpus`, optional `--include-arxiv`) directly through `core-distiller emit-rbk-corpus`,
reserving strictly unseen books in `./data/unseen_eval/`:

```bash
python prepare_corpus.py \
  --out-dir ./data \
  --target-mb 250 \
  --unseen-count 60 \
  --include-arxiv
```

You can also mix in local EPUB/FB2/PDF/MD/TXT books via `--local-books-dir ./my_books`, or run fully offline with `--local-only`.

### Step 2 — Two-Phase 12 GB VRAM QAT Fine-Tune (~2–6 hrs on RTX 3060/4070 12 GB)

Phase 1 performs `bf16` domain adaptation (`2e-5 -> 2e-6`) on `.rbk` binary CBOR + `[lang=...][year=...][domain=...]`
conditioning prefixes. Phase 2 enables Straight-Through Estimator (STE) fake quantization matching `RNLM2`'s exact
integer layouts and 257-entry LUTs (`5e-6 -> 5e-7`):

```bash
python train_qat.py \
  --data-dir ./data \
  --out-dir ./checkpoints \
  --quant-mode q8 \
  --seq-len 2048 \
  --batch-size 1 \
  --grad-accum 32 \
  --phase1-steps 2000 \
  --phase2-steps 500
```

Memory profile: `bf16` weights (~380 MB) + gradient checkpointing + `bitsandbytes` `AdamW8bit` (~380 MB) + `batch_size=1, seq_len=2048` → **~5.5–8.0 GB peak VRAM**.
Crash-safe checkpoints are written atomically to `./checkpoints/latest.pt`, `./checkpoints/best_phase1.pt`, and `./checkpoints/best.pt` (lowest QAT `val_bpb`).

To resume after an interruption, pass `--resume ./checkpoints/latest.pt`.

### Step 3 — Export `.rnlm` (`RNLM2`) & 0-Bit Parity Verification

Folds `blocks.0.ln0` into `emb.weight`, transposes BlinkDL LoRA matrices (`w1,w2,a1,a2,v1,v2,g1,g2`) from `(in, out)`
to `RNLM2` `(out, in)`, embeds the zstd-compressed RWKV World 65k vocabulary, writes the `.rnlm` binary, and
enforces **0-bit identical logits & 24-bit CDF SHA-256 hashes** between Python's `forward_int_exact` and Rust's `rnlm-verify`:

```bash
python export_rnlm2.py \
  --checkpoint ./checkpoints/best.pt \
  --vocab ./data/rwkv_vocab_v20230424.txt \
  --output ./artifacts/raivo-rwkv7-q8-multi-all-v1.rnlm \
  --quant-mode q8 \
  --verify-tokens 500
```

### Step 4 — Unseen Corpus Benchmark & `CodecArtifactPin` Packaging

Runs `core-distiller package-neural-codec` on `./data/unseen_eval/`, verifies bit-exact lossless round-trip,
generates the pure `BEP 52` BitTorrent v2 `.rnlm.torrent` and validated `<codec_id>.pin.json`, and prints a
Markdown table comparing `Raw .rbk`, `zstd -6`, `zstd -19`, optional `Stage A ZstdDict`, and `Stage B NeuralAns`:

```bash
python benchmark_unseen.py \
  --model ./artifacts/raivo-rwkv7-q8-multi-all-v1.rnlm \
  --unseen-dir ./data/unseen_eval \
  --output-dir ./artifacts \
  --mirror-url https://mirror.example.org/raivo-rwkv7-q8-multi-all-v1.rnlm
```

Pin the resulting `<codec_id>.pin.json` inside a signed `RootManifestPayload`:

```bash
../../target/release/curator-cli init-manifest \
  --codec-pin ./artifacts/raivo-rwkv7-q8-multi-all-v1.pin.json \
  ...
```

## Offline Parity Test Suite (No GPU / No PyTorch Required)

```bash
pytest -v tests/test_parity_and_pipeline.py
```

The parity suite works using Python 3.10+ stdlib + `libzstd` (`zstandard` wheel or system `libzstd.so.1`) and validates
0-bit cross-language parity across `q8`, `q4_mixed`, `q4_all`, `head_b`, `TokenCacheAdapter`, `prepare_corpus.py`,
and `benchmark_unseen.py` against the compiled Rust `rnlm-verify` and `core-distiller` binaries.
