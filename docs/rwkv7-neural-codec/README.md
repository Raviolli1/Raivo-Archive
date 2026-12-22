# Stage B Neural Codec (`RNLM2` / RWKV-7 World 0.1B)

> [!NOTE]
> **Work in Progress (Future Exploration):** This branch (`feat/rwkv7-neural-codec`) is an experimental WIP parked for future work. The neural codec architecture is **not** part of—nor relevant right now to—the current `main` Raivo Archive codebase, which operates on canonical `.rbk` / `.rpk` Stage A (`ZstdDict`) and legacy containers.

A deterministic, zero-floating-point neural entropy codec for Raivo Archive's `.rbk` / `.rpk` storage pipeline, paired with a **zero-torrent, 12 GB VRAM** PyTorch QAT training pipeline and **0-bit Python ↔ Rust parity verification**.

---

## Summary

Instead of storing raw ZIP/EPUB/PDF containers, Raivo Archive canonicalizes books into `.rbk` CBOR documents and packs them into piece-aligned `.rpk` solid packs. This branch upgrades Stage B (`NeuralAns`) from a tiny byte-level GRU (`RNLM1`) to a production-grade **RWKV-7 (`x070`) World 0.1B** integer codec (`RNLM2` / `RNS2`):

| Component | Location | What It Provides |
| :--- | :--- | :--- |
| **Bit-Exact Rust Codec** | `crates/neural-codec/` | Zero-float `RNLM2` (`RWKV-7 x070`) inference, 4 frozen 257-entry LUTs, `PerRowInt8Matrix` (`q8`) & `Group64Int4Matrix` (`q4_mixed` / `q4_all`) with bit-exact AVX2 dispatch, embedded RWKV World 65k byte-trie tokenizer, 24-bit `u64` rANS (`RNS2`), optional chunk-local `TokenCacheAdapter`, and the `rnlm-verify` parity/benchmark CLI. |
| **`.rpk` Integration & Distiller** | `crates/corpus-pack/`, `crates/container-index/`, `tools/core-distiller/` | Per-book metadata prompt conditioning inside `.rpk` solid frames, automatic per-frame fallback to `ZstdDict` / `ZipZstd` (`--neural-fallback auto\|always\|never`) whenever neural coding does not beat zstd, `emit-rbk-corpus` (`RBKC` v1) streaming exporter, and `package-neural-codec` (BEP 52 `.torrent` + `CodecArtifactPin` + unseen lossless benchmark). |
| **12 GB VRAM Training Pipeline** | `tools/train-neural-codec/` | Zero-torrent Hugging Face / local book preparation (`prepare_corpus.py`), two-phase `bf16` → QAT STE trainer (`train_qat.py`), `.rnlm` exporter with mandatory 0-bit Rust parity gate (`export_rnlm2.py`), and unseen benchmark runner (`benchmark_unseen.py`). |

### Key Guarantees
- **100% lossless & cross-platform deterministic:** Zero floating-point math in inference, state updates, norms, or CDF generation—every CPU (x86_64 AVX2, ARM64, scalar) decodes identical bits forever.
- **0-bit Python ↔ Rust parity:** Every exported `.rnlm` artifact is verified step-by-step against Rust's `rnlm-verify` for identical logit and 24-bit CDF SHA-256 hashes.
- **Backwards compatible:** Existing `RNLM1`, `RNS1`, and `RPK1` archives continue to decode without changes; zero new crates added to `Cargo.lock`.
- **Three quantization presets:** `q8` *(default, ~191 MB)*, `q4_mixed` *(~125 MB)*, and `q4_all` *(~101 MB)*.

---

## Tutorial

### 1. Build the Rust Binaries & Verify Offline Parity (No GPU Required)

From the repository root:

```bash
cargo build --release -p neural-codec --bin rnlm-verify -p core-distiller
```

Run the Rust tests and the offline Python ↔ Rust 0-bit parity suite (requires only Python 3.10+, `pytest`, and system `libzstd` or `zstandard`):

```bash
cargo test -p neural-codec -p corpus-pack -p core-distiller
pytest -v tools/train-neural-codec/tests/test_parity_and_pipeline.py
```

### 2. Set Up the Python Environment (12 GB VRAM GPU)

```bash
cd tools/train-neural-codec
python3 -m venv .venv
source .venv/bin/activate        # Windows PowerShell: .\.venv\Scripts\Activate.ps1
pip install --upgrade pip
pip install torch --index-url https://download.pytorch.org/whl/cu124
pip install -e ".[dev]"
```

### 3. Prepare a Zero-Torrent Training & Unseen Eval Corpus

Streams public-domain & open-access books/papers from Hugging Face directly through `core-distiller emit-rbk-corpus`, keeping `./data/unseen_eval/` strictly disjoint from `train.bin` and `val.bin`:

```bash
python prepare_corpus.py \
  --out-dir ./data \
  --target-mb 250 \
  --unseen-count 60 \
  --include-arxiv
```

> **Local / offline books:** Pass `--local-books-dir ./my_books` (EPUB, FB2, PDF, MD, TXT) and optionally `--local-only` to skip Hugging Face downloads.

### 4. Fine-Tune RWKV-7 0.1B with Two-Phase QAT (~5.5–8 GB Peak VRAM)

Downloads `BlinkDL/rwkv7-g1` (`rwkv7-g1d-0.1b-20260129-ctx8192.pth`, Apache-2.0), runs Phase 1 `bf16` adaptation on `.rbk` bytes + `[lang=...][year=...][domain=...]` conditioning prefixes, then runs Phase 2 STE quantization-aware training:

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

Interrupted runs can be resumed anytime with `--resume ./checkpoints/latest.pt`.

### 5. Export `.rnlm` (`RNLM2`) & Run the 0-Bit Parity Gate

Folds `blocks.0.ln0` into `emb.weight`, embeds the zstd-compressed RWKV World 65k vocabulary, writes the `.rnlm` artifact, and verifies 0-bit identical logits and 24-bit CDFs against `rnlm-verify`:

```bash
python export_rnlm2.py \
  --checkpoint ./checkpoints/best.pt \
  --vocab ./data/rwkv_vocab_v20230424.txt \
  --output ./artifacts/raivo-rwkv7-q8-multi-all-v1.rnlm \
  --quant-mode q8 \
  --verify-tokens 500
```

### 6. Benchmark on Unseen Books & Package for BitTorrent v2

Validates lossless round-trip on `./data/unseen_eval/`, compares `Raw .rbk` vs `zstd -6`, `zstd -19`, optional `ZstdDict`, and `NeuralAns`, and emits `<codec_id>.rnlm.torrent` + `<codec_id>.pin.json`:

```bash
python benchmark_unseen.py \
  --model ./artifacts/raivo-rwkv7-q8-multi-all-v1.rnlm \
  --unseen-dir ./data/unseen_eval \
  --output-dir ./artifacts \
  --mirror-url https://mirror.example.org/raivo-rwkv7-q8-multi-all-v1.rnlm
```

### 7. Distill `.rpk` Solid Packs with Stage B + Automatic Fallback

From the repository root, distill local books into piece-aligned `.rpk` solid packs using your exported `.rnlm` model (and an optional Stage A `.zdict` fallback for high-entropy/non-prose frames):

```bash
./target/release/core-distiller distill-rpk \
  --input-dir ./books \
  --output-dir ./rpk_out \
  --neural-model ./tools/train-neural-codec/artifacts/raivo-rwkv7-q8-multi-all-v1.rnlm \
  --dict-file ./raivo-dict-en-prose-v1.zdict \
  --neural-fallback auto
```

For full trainer CLI options, Windows PowerShell notes, and `curator-cli` manifest pinning commands, see [tools/train-neural-codec/README.md](../../tools/train-neural-codec/README.md).
