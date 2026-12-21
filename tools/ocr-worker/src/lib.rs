//! Turnkey GPU VLM-OCR batch worker (`raivo-ocr-worker`) for Raivo Archive.
//!
//! Converts scanned PDFs (the ~90% petabyte storage bottleneck) at scale via local
//! `vLLM` / `olmOCR` / `SGLang` / `Qwen2.5-VL` / `MinerU` / `Docling` endpoints into:
//! - Tier 1 canonical `.rbk` books (`books/<source_sha256>.rbk`), ready to pack directly
//!   into `.rpk` piece-aligned solid packs via `core-distiller distill-rpk`
//! - Tier 2 deduplicated figures & diagrams (`tier2_assets/` `GlobalAssetPool`)
//! - Tier 3 low-OCR page scan fallbacks (`tier3_facsimiles/<ab>/<scan_sha256>.<ext>` +
//!   optional BEP 52 BitTorrent v2 `.v2.torrent` archival pointers)

pub mod render;
pub mod vlm;
pub mod worker;

pub use render::{
    encode_png, extract_embedded_pdf_page_images, infer_image_mime, probe_image_dimensions,
    render_pdf_pages, resolve_renderer, PdfRenderer, RenderedPage,
};
pub use vlm::{
    parse_vision_page_response, OcrBackend, OcrExtractedFigure, PromptPreset, VlmClient,
    VlmClientConfig, VlmDocumentResult, VlmPageResult,
};
pub use worker::{
    run_import_ocr, run_ocr_batch, run_scan, BatchReport, CheckpointRecord, ImportOcrOptions,
    RunOptions, ScanOptions, ScanQueueEntry, ScanReport,
};
