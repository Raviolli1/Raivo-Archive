//! Canonical Document AST (`.rbook`, Schema v1) — strictly semantic, integer-deterministic
//! book representation decoupled from presentation formats (PDF/EPUB/FB2/HTML/CSS).
//!
//! Zero floating-point fields appear anywhere in [`CanonicalBook`], guaranteeing bit-identical
//! RFC 8949 Section 4.2 deterministic CBOR serialization and reproducible SHA-256 hashes across
//! x86_64, ARM64, RISC-V, and WASM for 50-year archival longevity.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Current canonical `.rbook` AST schema version.
pub const RBOOK_SCHEMA_VERSION: u32 = 1;

/// Magic header for standalone framed `.rbook` files (`"RBK1"`).
pub const RBOOK_MAGIC: &[u8; 4] = b"RBK1";

/// Default per-page OCR confidence threshold (`0..=100`). Pages scoring strictly below this
/// threshold automatically retain a Tier 3 [`FacsimilePageRef`] fallback link.
pub const DEFAULT_OCR_CONFIDENCE_THRESHOLD: u8 = 85;

/// Standard typographic layout template token replacing megabytes of duplicated CSS/PDF styles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StylePreset {
    #[default]
    TradeNovel,
    AcademicSingleCol,
    AcademicTwoCol,
    Textbook,
    ReferenceManual,
    PoetryVerse,
    DramaScript,
    TechnicalCode,
    PeriodicalArticle,
    ChildrenIllustrated,
    ClassicalCriticalEdition,
    CompactPocket,
}

/// Optional tiny semantic style override applied atop [`StylePreset`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyleOverride {
    pub selector: String,
    pub property: String,
    pub value: String,
}

/// Text alignment hint for semantic paragraphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlign {
    Start,
    Center,
    End,
    Justify,
}

/// Mathematical notation syntax stored inside [`Block::MathBlock`] and [`Inline::MathInline`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MathSyntax {
    #[default]
    Latex,
    Typst,
    MathMl,
}

/// Classification for deduplicated Tier 2 content-addressed assets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    CoverImage,
    FigureImage,
    VectorDiagram,
    FontSubset,
    AudioClip,
    Other,
}

/// Content-addressed pointer to a deduplicated Tier 2 media or font asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetRef {
    /// Lowercase 64-hex SHA-256 digest of the normalized asset bytes in the Tier 2 pool.
    pub sha256: String,
    pub kind: AssetKind,
    pub mime_type: String,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_name: Option<String>,
    /// Optional standard open-font token (e.g. `"serif:garamond"`, `"math:stix"`) eliminating embedded font blobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family_token: Option<String>,
}

/// Extracted Tier 2 asset bytes returned alongside a [`CanonicalBook`] during ingestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedAsset {
    pub meta: AssetRef,
    pub bytes: Vec<u8>,
}

/// Bibliographic metadata for a canonical work edition (feeds metadata-conditioned entropy coding).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookMetadata {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isbn13: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default)]
    pub is_stem: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_asset_sha256: Option<String>,
}

impl BookMetadata {
    /// Formats the deterministic metadata conditioning prefix `[lang=..][year=..][domain=..]`
    /// used before corpus entropy coding blocks to lower perplexity / bit count.
    pub fn conditioning_prefix(&self) -> String {
        let lang = self.language.as_deref().unwrap_or("und");
        let year = self
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let domain = self
            .domain
            .as_deref()
            .or_else(|| self.subjects.first().map(String::as_str))
            .unwrap_or(if self.is_stem { "stem" } else { "prose" });
        format!("[lang={lang}][year={year}][domain={domain}]")
    }
}

/// Cryptographic & OCR provenance linking a canonical edition back to its source artifact.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceRecord {
    /// Original container format (`"epub"`, `"fb2"`, `"pdf"`, `"txt"`, `"vlm_ocr"`, ...).
    pub source_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_md5: Option<String>,
    pub source_byte_len: u64,
    /// Optional OCR / VLM engine tag (e.g. `"olmocr-0.2"`, `"mineru-1.3"`, `"docling-2.1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_engine: Option<String>,
    /// Overall extraction confidence (`0..=100`); `100` for born-digital text formats.
    pub overall_confidence: u8,
    /// `true` when source PDF contained mostly raster scans and requires external VLM OCR.
    #[serde(default)]
    pub needs_vlm_ocr: bool,
    /// Optional Cold Tier / Tier 3 torrent v1/v2 infohash holding the original facsimile container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier3_facsimile_infohash: Option<String>,
}

/// Pointer from a low-confidence OCR page back to the original Tier 3 raster facsimile page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacsimilePageRef {
    /// 1-indexed page number in the original PDF/DjVu/CBZ facsimile.
    pub page_number: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_label: Option<String>,
    /// Per-page OCR confidence (`0..=100`).
    pub confidence: u8,
    /// Human-readable reason (`"low_ocr_confidence"`, `"dense_math_table"`, `"scanned_only_page"`, `"illustration_plate"`).
    pub reason: String,
    /// Optional SHA-256 of an extracted single-page facsimile image in Tier 2/3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facsimile_asset_sha256: Option<String>,
}

/// Table-of-contents node pointing to a chapter & optional block index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TocEntry {
    pub title: String,
    pub level: u8,
    pub chapter_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_index: Option<u32>,
}

/// Semantic inline span inside a heading, paragraph, table cell, or verse line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Inline {
    Text {
        v: String,
    },
    Emphasis {
        c: Vec<Inline>,
    },
    Strong {
        c: Vec<Inline>,
    },
    Code {
        v: String,
    },
    Superscript {
        c: Vec<Inline>,
    },
    Subscript {
        c: Vec<Inline>,
    },
    MathInline {
        syntax: MathSyntax,
        source: String,
    },
    FootnoteRef {
        id: String,
    },
    Link {
        href: String,
        c: Vec<Inline>,
    },
    InlineImage {
        asset_sha256: String,
        alt: String,
    },
    SoftBreak,
}

/// Semantic block node inside a chapter or footnote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Block {
    Heading {
        level: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        c: Vec<Inline>,
    },
    Paragraph {
        c: Vec<Inline>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        align: Option<TextAlign>,
    },
    BlockQuote {
        blocks: Vec<Block>,
    },
    Poem {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<Vec<Inline>>,
        stanzas: Vec<Vec<Vec<Inline>>>,
    },
    CodeBlock {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        code: String,
    },
    MathBlock {
        syntax: MathSyntax,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Table {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<Vec<Inline>>,
        headers: Vec<Vec<Vec<Inline>>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    List {
        ordered: bool,
        start: u32,
        items: Vec<Vec<Block>>,
    },
    Figure {
        asset_sha256: String,
        alt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<Vec<Inline>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width_pct: Option<u8>,
    },
    /// Explicit academic print page-number anchor (preserves exact citations & links Tier 3 fallback).
    PageBreak {
        print_label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        facsimile_page: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ocr_confidence: Option<u8>,
    },
    ThematicBreak,
}

/// Seekable canonical chapter unit (targeted at ~16–32 KiB uncompressed for fast random access).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalChapter {
    pub id: String,
    pub title: String,
    pub blocks: Vec<Block>,
}

/// Root Raivo Canonical Book AST (`.rbook`, Schema v1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalBook {
    pub schema_version: u32,
    pub work_cluster_id: String,
    /// Deterministic SHA-256 digest of the canonical AST content (populated by [`Self::finalize_edition_id`]).
    pub edition_id: String,
    pub metadata: BookMetadata,
    pub style_preset: StylePreset,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_overrides: Vec<StyleOverride>,
    pub provenance: ProvenanceRecord,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<AssetRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toc: Vec<TocEntry>,
    pub chapters: Vec<CanonicalChapter>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub footnotes: BTreeMap<String, Vec<Block>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facsimile_fallbacks: Vec<FacsimilePageRef>,
}

impl CanonicalBook {
    /// Computes and writes the deterministic SHA-256 `edition_id` over the canonical CBOR AST
    /// (with `edition_id` omitted during hashing so it is strictly self-consistent, zero clone).
    pub fn finalize_edition_id(&mut self) -> Result<String, crate::error::CanonicalError> {
        self.schema_version = RBOOK_SCHEMA_VERSION;
        self.edition_id.clear();
        let mut buf = Vec::with_capacity(1024);
        crate::cbor::encode_canonical_book_cbor_into(self, false, &mut buf)?;
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&buf));
        self.edition_id = digest.clone();
        Ok(digest)
    }

    /// Verifies that `self.edition_id` matches the deterministic SHA-256 of the AST content
    /// without cloning the book.
    pub fn verify_edition_id(&self) -> Result<(), crate::error::CanonicalError> {
        if self.schema_version != RBOOK_SCHEMA_VERSION {
            return Err(crate::error::CanonicalError::InvalidFrame(format!(
                "unsupported inner .rbook schema_version {} (expected {RBOOK_SCHEMA_VERSION})",
                self.schema_version,
            )));
        }
        if self.edition_id.trim().is_empty() {
            return Err(crate::error::CanonicalError::InvalidFrame(
                "missing or empty .rbook edition_id".into(),
            ));
        }
        let mut buf = Vec::with_capacity(1024);
        crate::cbor::encode_canonical_book_cbor_into(self, false, &mut buf)?;
        let actual = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&buf));
        if actual != self.edition_id {
            return Err(crate::error::CanonicalError::IntegrityMismatch {
                expected: self.edition_id.clone(),
                actual,
            });
        }
        Ok(())
    }

    /// Extracts plain normalized text across all chapters for word counting, search, or fingerprinting.
    pub fn extract_plain_text(&self) -> String {
        let mut out = String::new();
        for ch in &self.chapters {
            for block in &ch.blocks {
                append_block_plain_text(block, &mut out);
                out.push('\n');
            }
        }
        out
    }

    /// Total word count across all chapters.
    pub fn word_count(&self) -> usize {
        self.extract_plain_text().split_whitespace().count()
    }
}

/// Output of ingesting a legacy book or VLM-OCR dump into canonical form:
/// the semantic Tier 1 [`CanonicalBook`] plus any extracted deduplicated Tier 2 [`ExtractedAsset`] blobs.
#[derive(Debug, Clone)]
pub struct IngestedCanonicalBook {
    pub book: CanonicalBook,
    pub assets: Vec<ExtractedAsset>,
    pub warnings: Vec<String>,
}

const MAX_AST_WALK_DEPTH: usize = 64;

/// Appends plain text extracted from a [`Block`] to `out`.
pub fn append_block_plain_text(block: &Block, out: &mut String) {
    append_block_plain_text_depth(block, out, 0);
}

fn append_block_plain_text_depth(block: &Block, out: &mut String, depth: usize) {
    if depth >= MAX_AST_WALK_DEPTH {
        return;
    }
    match block {
        Block::Heading { c, .. } | Block::Paragraph { c, .. } => {
            append_inlines_plain_text_depth(c, out, depth + 1);
        }
        Block::BlockQuote { blocks } => {
            for b in blocks {
                append_block_plain_text_depth(b, out, depth + 1);
                out.push('\n');
            }
        }
        Block::Poem { title, stanzas } => {
            if let Some(t) = title {
                append_inlines_plain_text_depth(t, out, depth + 1);
                out.push('\n');
            }
            for stanza in stanzas {
                for line in stanza {
                    append_inlines_plain_text_depth(line, out, depth + 1);
                    out.push('\n');
                }
            }
        }
        Block::CodeBlock { code, .. } => out.push_str(code),
        Block::MathBlock { source, .. } => out.push_str(source),
        Block::Table {
            caption,
            headers,
            rows,
        } => {
            if let Some(cap) = caption {
                append_inlines_plain_text_depth(cap, out, depth + 1);
                out.push('\n');
            }
            for row in headers.iter().chain(rows.iter()) {
                for (i, cell) in row.iter().enumerate() {
                    if i > 0 {
                        out.push('\t');
                    }
                    append_inlines_plain_text_depth(cell, out, depth + 1);
                }
                out.push('\n');
            }
        }
        Block::List { items, .. } => {
            for item in items {
                for b in item {
                    append_block_plain_text_depth(b, out, depth + 1);
                    out.push(' ');
                }
                out.push('\n');
            }
        }
        Block::Figure { alt, caption, .. } => {
            out.push_str(alt);
            if let Some(cap) = caption {
                out.push(' ');
                append_inlines_plain_text_depth(cap, out, depth + 1);
            }
        }
        Block::PageBreak { .. } | Block::ThematicBreak => {}
    }
}

/// Appends plain text extracted from a slice of [`Inline`] nodes to `out`.
pub fn append_inlines_plain_text(inlines: &[Inline], out: &mut String) {
    append_inlines_plain_text_depth(inlines, out, 0);
}

fn append_inlines_plain_text_depth(inlines: &[Inline], out: &mut String, depth: usize) {
    if depth >= MAX_AST_WALK_DEPTH {
        return;
    }
    for inline in inlines {
        match inline {
            Inline::Text { v } | Inline::Code { v } => out.push_str(v),
            Inline::Emphasis { c }
            | Inline::Strong { c }
            | Inline::Superscript { c }
            | Inline::Subscript { c }
            | Inline::Link { c, .. } => append_inlines_plain_text_depth(c, out, depth + 1),
            Inline::MathInline { source, .. } => out.push_str(source),
            Inline::FootnoteRef { id } => {
                out.push('[');
                out.push_str(id);
                out.push(']');
            }
            Inline::InlineImage { alt, .. } => out.push_str(alt),
            Inline::SoftBreak => out.push('\n'),
        }
    }
}
