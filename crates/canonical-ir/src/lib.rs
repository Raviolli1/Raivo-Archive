//! Raivo Canonical Book Intermediate Representation (`.rbook`, Schema v1).
//!
//! Provides a 100% pure-Rust, zero-float, RFC 8949 deterministic CBOR document AST
//! decoupled from legacy presentation containers (`EPUB`, `FB2`, `PDF`, `TXT`/`MD`)
//! plus:
//! - Pure-Rust importers (`EPUB 2/3`, `FB2`/`FB2.ZIP`, `TXT`/`MD`, born-digital `PDF`
//!   with automatic scanned-page detection)
//! - Pluggable external VLM-OCR importer (`olmOCR`, `MinerU`, `Docling`, `Marker`,
//!   page-delimited Markdown) with automatic Tier 3 [`model::FacsimilePageRef`] linking
//! - Deduplicated SHA-256 Tier 2 media & font asset extraction
//! - On-the-fly XSS-safe HTML reader rendering & deterministic **EPUB 3.3** synthesis
//! - Deterministic `SimHash` + `MinHash` + LSH work-family clustering
//! - **"Git for Books"** structural [`diff::EditionDelta`] cross-edition deduplication

pub mod cbor;
pub mod diff;
pub mod error;
pub mod fingerprint;
pub mod ingest;
pub mod model;
pub mod render;

pub use cbor::{
    decode_rbook, encode_rbook, from_canonical_cbor_bytes, to_canonical_cbor_bytes, CborValue,
};
pub use diff::{
    apply_edition_delta, compute_delta_stats, compute_edition_delta, decode_edition_delta,
    encode_edition_delta, BlockDeltaOp, ChapterDeltaOp, EditionDelta, EditionDeltaStats,
    RDELTA_MAGIC,
};
pub use error::CanonicalError;
pub use fingerprint::{
    cluster_work_families, cluster_work_families_with_fingerprints, WorkFamilyCluster,
    WorkFingerprint,
};
pub use ingest::epub::ingest_epub_bytes;
pub use ingest::fb2::ingest_fb2_bytes;
pub use ingest::pdf::ingest_pdf_bytes;
pub use ingest::text::ingest_text_bytes;
pub use ingest::vlm_ocr::ingest_vlm_ocr_bytes;
pub use ingest::{ingest_book_bytes, ingest_book_file};
pub use model::{
    AssetKind, AssetRef, Block, BookMetadata, CanonicalBook, CanonicalChapter, ExtractedAsset,
    FacsimilePageRef, IngestedCanonicalBook, Inline, MathSyntax, ProvenanceRecord, StyleOverride,
    StylePreset, TextAlign, TocEntry, DEFAULT_OCR_CONFIDENCE_THRESHOLD, RBOOK_MAGIC,
    RBOOK_SCHEMA_VERSION,
};
pub use render::epub3::render_epub3_bytes;
pub use render::html::{
    render_book_html_chapters, render_chapter_html, render_standalone_html, HtmlRenderOptions,
    RenderedHtmlChapter,
};
pub use render::{assets_to_blob_map, stylesheet_for_preset, AssetBlob};
