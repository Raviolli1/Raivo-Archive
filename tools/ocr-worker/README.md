# `raivo-ocr-worker` — GPU VLM-OCR Batch Worker for Scanned PDFs

Pure-Rust, zero-Python turnkey batch worker that attacks the **~90% scanned-PDF storage bottleneck** by feeding scanned and hybrid PDFs through a local Vision-Language OCR server (`vLLM` / `olmOCR` / `SGLang` / `Qwen2.5-VL` / `DeepSeek-OCR` / `MinerU` / `Docling Serve`) at scale and emitting a Raivo-native three-tier output tree:

```text
<output-dir>/
├── books/
│   └── <source_sha256>.rbk               # Tier 1 canonical AST (ready for `core-distiller distill-rpk`)
├── tier2_assets/
│   ├── asset_index.json                  # Tier 2 GlobalAssetPool deduplicated figures & diagrams
│   └── assets/<ab>/<asset_sha256>.<ext>
├── tier3_facsimiles/
│   ├── <ab>/<scan_sha256>.<ext>          # Tier 3 low-OCR page scans (1-click peek in ReaderModal)
│   └── torrents/<source_sha256>.v2.torrent  # Optional BEP 52 v2 archival torrent (`--build-tier3-torrents`)
├── ocr_checkpoint.jsonl                  # Crash-safe resume journal (safe on spot/preemptible GPUs)
└── ocr_batch_report.json                 # Exact source-PDF vs .rbk compression ratio telemetry
```

---

## 1. Fast CPU Triage (`scan`) — Don't Burn GPU Cycles on Born-Digital PDFs

Split a mixed corpus into born-digital PDFs (emitted straight to `.rbk` on CPU) and scanned/hybrid PDFs prioritized into `ocr_queue.jsonl`:

```bash
cargo run --release -p ocr-worker -- scan \
  --input-dir ./raw_pdfs \
  --output-dir ./ocr_out \
  --emit-born-digital \
  --workers 8
```

---

## 2. Run GPU VLM-OCR Batch Worker (`run`)

### Option A: Local `vLLM` + `olmOCR` / `Qwen2.5-VL` (`--backend openai-vision`)

Start a local OpenAI-compatible vision server on your GPU node:

```bash
vllm serve allenai/olmOCR-7B-0225-preview \
  --host 127.0.0.1 --port 8000 \
  --max-model-len 8192 --gpu-memory-utilization 0.90
```

Then point `raivo-ocr-worker` at it (`--doc-workers` × `--page-concurrency` saturates vLLM continuous batching; re-running the exact same command resumes seamlessly from `ocr_checkpoint.jsonl`):

```bash
cargo run --release -p ocr-worker -- run \
  --queue ./ocr_out/ocr_queue.jsonl \
  --output-dir ./ocr_out \
  --backend openai-vision \
  --endpoint http://127.0.0.1:8000/v1 \
  --model allenai/olmOCR-7B-0225-preview \
  --prompt-preset olmocr \
  --dpi 150 \
  --min-confidence 85 \
  --doc-workers 2 \
  --page-concurrency 8 \
  --build-tier3-torrents
```

> **Hybrid PDFs**: By default, `openai-vision` preserves crisp text on born-digital pages and sends **only scanned pages** to the GPU. Pass `--ocr-all-pages` to force VLM-OCR across every page.
>
> **Confidence Calibration**: Requests token `logprobs` from vLLM and combines them with model self-reported confidence, rotation checks, replacement-character (`\u{FFFD}`) checks, and repetition-loop guards. Any page scoring `< --min-confidence` automatically archives its raster scan under `tier3_facsimiles/<ab>/<scan_sha256>.<ext>` and links `FacsimilePageRef.facsimile_asset_sha256`.

### Option B: Local `MinerU` HTTP Server (`--backend mineru-api`)

Preserves layout equations, Markdown tables, and automatically stores cropped figures into Tier 2 `tier2_assets/` (`GlobalAssetPool`):

```bash
cargo run --release -p ocr-worker -- run \
  --queue ./ocr_out/ocr_queue.jsonl \
  --output-dir ./ocr_out \
  --backend mineru-api \
  --endpoint http://127.0.0.1:8888/pdf_parse \
  --doc-workers 2
```

### Option C: Local `Docling Serve` (`--backend docling-api`)

```bash
cargo run --release -p ocr-worker -- run \
  --queue ./ocr_out/ocr_queue.jsonl \
  --output-dir ./ocr_out \
  --backend docling-api \
  --endpoint http://127.0.0.1:5001/v1/convert/source \
  --doc-workers 2
```

---

## 3. Convert Pre-Existing OCR Dumps Offline (`import-ocr`)

Already ran olmOCR Dolma `.jsonl`, MinerU `content_list.json`, Docling JSON, or page-delimited Markdown on a cluster? Convert them directly into Raivo `.rbk` + Tier 2 + Tier 3 outputs:

```bash
cargo run --release -p ocr-worker -- import-ocr \
  --input-dir ./existing_olmocr_jsonl \
  --pdf-dir ./raw_pdfs \
  --output-dir ./ocr_out \
  --min-confidence 85 \
  --build-tier3-torrents
```

---

## 4. Pack Emitted `.rbk` Books into `.rpk` Solid Packs

Feed `<output-dir>/books` straight into `core-distiller distill-rpk`. `core-distiller` automatically detects `.rbk` files and merges referenced Tier 2 blobs from the sibling `tier2_assets/` pool:

```bash
cargo run --release -p core-distiller -- distill-rpk \
  --input-dir ./ocr_out/books \
  --output-dir ./distilled_rpk \
  --piece-size 262144 \
  --use-zstd-dict
```

Any static HTTP/Tor/IPFS/R2 server hosting `./ocr_out` serves `tier2_assets/assets/<ab>/<sha>.<ext>` and `tier3_facsimiles/<ab>/<scan_sha>.<ext>` at the exact paths probed by `ReaderEngine::fetch_tier2_asset` and `ReaderEngine::fetch_tier3_facsimile_page` for 1-click reader hydration.

---

## PDF Rasterizer Resolution (`--renderer auto`)

1. `pdftoppm` (Poppler — recommended for production GPU hosts: `sudo apt-get install poppler-utils`)
2. `mutool` (MuPDF)
3. `gs` (Ghostscript)
4. `embedded` (Pure-Rust zero-dependency fallback extracting `/DCTDecode` JPEG and `/FlateDecode`/raw RGB & Grayscale `/Subtype /Image` XObjects directly from scanned PDFs)
