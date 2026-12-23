//! On-the-fly Canonical `.rbk` / `.rbook` and Piece-Aligned Solid Pack (`.rpk`) reader,
//! Stage A (`ZstdDict`) + Stage B (`NeuralAns`) verified codec resolver, Tier 2 asset loader,
//! and deterministic **EPUB 3.3** / standalone **HTML5** exporter.
//!
//! Bridges `canonical-ir`, `corpus-pack`, and `neural-codec` straight into the native
//! `reader-core` reflowable reader (`ParsedEpubBook`) and KOReader Wi-Fi Sync server.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use archive_schema::CompressionFlag;
use bt_slicer::CasStore;
use canonical_ir::{
    assets_to_blob_map, decode_rbook, ingest_book_bytes, render_book_html_chapters,
    render_epub3_bytes, render_standalone_html, AssetBlob, AssetKind, CanonicalBook,
    HtmlRenderOptions, RBOOK_MAGIC,
};
use container_index::{
    scan_rpk, RpkFooterIndex, RpkTrailer, RPK_FLAG_EXTERNAL_CODEC_DICT,
    RPK_FLAG_EXTERNAL_NEURAL_MODEL, RPK_MAGIC,
};
use corpus_pack::{CodecRegistry, GlobalAssetPool, NeuralAnsCodec, RpkReader, ZstdDictCodec};
use neural_codec::{RnlmModel, DEFAULT_NEURAL_CHUNK_BYTES, RNLM_MAGIC};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::epub::{EpubChapter, ParsedEpubBook};
use crate::error::ReaderCoreError;

/// Summary of a single canonical `.rbk` book entry indexed inside a `.rpk` solid pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpkBookSummary {
    pub index: usize,
    pub edition_id: String,
    pub work_cluster_id: String,
    pub title: String,
    pub author: Option<String>,
    pub language: Option<String>,
    pub domain: Option<String>,
    pub frame_index: u32,
    pub entry_index: u16,
    pub is_delta: bool,
    pub base_edition_id: Option<String>,
    pub rbk_byte_len: u64,
    pub source_byte_len: u64,
    pub rbk_sha256: String,
    pub asset_count: usize,
}

/// $O(1)$ tail-scanned overview of a local `.rpk` piece-aligned seekable solid pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpkPackOverview {
    pub path: PathBuf,
    pub shard_name: String,
    pub piece_length: u32,
    /// `"neural_ans"`, `"zstd_dict_external"`, `"zstd_dict_inline"`, `"zstd_solid"`, or `"none"`.
    pub compression_stage: String,
    pub codec_id: Option<String>,
    pub dict_sha256: Option<String>,
    pub external_codec_required: bool,
    pub external_codec_installed: bool,
    pub book_count: u32,
    pub base_book_count: u32,
    pub delta_book_count: u32,
    pub frame_count: u32,
    pub total_source_bytes: u64,
    pub total_raw_rbk_bytes: u64,
    pub final_rpk_bytes: u64,
    pub books: Vec<RpkBookSummary>,
}

/// Result returned after synthesizing & writing an on-the-fly EPUB 3.3, HTML5, or `.rbk` export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedBookFile {
    pub format: String,
    pub output_path: PathBuf,
    pub byte_len: u64,
    pub file_sha256: String,
    pub title: String,
}

/// Descriptor for a locally cached & SHA-256-verified Stage A (`.zdict`) or Stage B (`.rnlm`) codec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledCodecInfo {
    pub codec_id: String,
    /// `"zstd_dict"` (Stage A) or `"neural_ans"` (Stage B).
    pub codec: String,
    pub artifact_sha256: String,
    pub byte_len: u64,
    pub cached_path: PathBuf,
}

/// Verified Tier 2 deduplicated asset (cover, figure, vector diagram, or inline image)
/// resolved on demand from local `GlobalAssetPool`, BitTorrent v2 P2P, or curator HTTP/Tor mirrors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedTier2Asset {
    pub sha256: String,
    pub mime_type: String,
    pub byte_len: u64,
    pub data_base64: String,
    /// `"local-tier2-pool"`, `"tier2-bt2-p2p"`, or `"tier2-http-mirror"`.
    pub source_tier: String,
}

/// Verified Tier 3 original scan facsimile page fetched on demand for a low-OCR page break.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedFacsimilePage {
    pub page_number: u32,
    pub print_label: Option<String>,
    pub confidence: Option<u8>,
    pub reason: Option<String>,
    /// `"image"` (PNG/JPEG/WebP/GIF/SVG single scan page) or `"pdf"` (PDF document rendered at `page_number`).
    pub kind: String,
    pub mime_type: String,
    pub data_base64: String,
    pub byte_len: u64,
    /// Source tier label (e.g. `"local-tier3-cache"`, `"tier3-page-asset"`, `"tier3-http-mirror"`,
    /// `"local-library-facsimile"`, `"tier3-cbz-p2p"`, or `"tier3-pdf-p2p"`).
    pub source_tier: String,
}

/// Infers an asset's MIME type and [`AssetKind`] from magic bytes with optional metadata fallbacks.
pub fn infer_asset_mime_and_kind(
    bytes: &[u8],
    fallback_mime: Option<&str>,
    fallback_kind: Option<AssetKind>,
) -> (String, AssetKind) {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return (
            "image/png".to_owned(),
            fallback_kind.unwrap_or(AssetKind::FigureImage),
        );
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return (
            "image/jpeg".to_owned(),
            fallback_kind.unwrap_or(AssetKind::FigureImage),
        );
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return (
            "image/webp".to_owned(),
            fallback_kind.unwrap_or(AssetKind::FigureImage),
        );
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return (
            "image/gif".to_owned(),
            fallback_kind.unwrap_or(AssetKind::FigureImage),
        );
    }
    if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis")
    {
        return (
            "image/avif".to_owned(),
            fallback_kind.unwrap_or(AssetKind::FigureImage),
        );
    }
    if bytes.starts_with(b"\xFF\x0A")
        || bytes.starts_with(b"\x00\x00\x00\x0CJXL \x0D\x0A\x87\x0A")
    {
        return (
            "image/jxl".to_owned(),
            fallback_kind.unwrap_or(AssetKind::FigureImage),
        );
    }
    if bytes.starts_with(b"%PDF-") {
        return ("application/pdf".to_owned(), AssetKind::Other);
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
    if head.contains("<svg") {
        return (
            "image/svg+xml".to_owned(),
            fallback_kind.unwrap_or(AssetKind::VectorDiagram),
        );
    }

    let mime = fallback_mime
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let kind = fallback_kind.unwrap_or(AssetKind::FigureImage);
    (mime, kind)
}

/// Maps a MIME type string to the canonical file extension used by [`GlobalAssetPool`].
pub fn ext_for_asset_mime(mime: &str) -> &'static str {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "image/jxl" => "jxl",
        "application/pdf" => "pdf",
        "font/woff2" => "woff2",
        "font/woff" => "woff",
        "font/otf" => "otf",
        "font/ttf" => "ttf",
        _ => "bin",
    }
}

/// Returns ordered file-extension candidates to probe on static mirrors for an optional MIME hint.
pub fn ext_candidates_for_mime(mime: Option<&str>) -> Vec<&'static str> {
    if let Some(m) = mime.map(str::trim).filter(|s| !s.is_empty()) {
        let primary = ext_for_asset_mime(m);
        if primary != "bin" {
            return vec![primary];
        }
    }
    vec!["png", "jpg", "webp", "svg", "avif", "jxl", "gif"]
}

/// Returns `true` if `bytes` begin with the canonical `.rbk` / `.rbook` framing magic (`"RBK1"`).
pub fn is_rbk_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= RBOOK_MAGIC.len() && &bytes[..RBOOK_MAGIC.len()] == RBOOK_MAGIC
}

/// Returns `true` if `bytes` begin with the Raivo Pack `.rpk` magic (`"RPK1"`).
pub fn is_rpk_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= RPK_MAGIC.len() && &bytes[..RPK_MAGIC.len()] == RPK_MAGIC
}

/// Peeks the first 4 bytes of `path` to determine if it is a framed `.rbk` file (`"RBK1"`).
pub fn is_rbk_file(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && &magic == RBOOK_MAGIC
}

/// Converts a decoded [`CanonicalBook`] (+ optional Tier 2 assets) into the unified native
/// reflowable [`ParsedEpubBook`] structure consumed by `ReaderModal`.
pub fn canonical_book_to_parsed(
    book: &CanonicalBook,
    assets: &HashMap<String, AssetBlob>,
    opts: &HtmlRenderOptions,
) -> ParsedEpubBook {
    let rendered = render_book_html_chapters(book, assets, opts);
    let mut chapters: Vec<EpubChapter> = rendered
        .into_iter()
        .map(|ch| EpubChapter {
            index: ch.index,
            id: if ch.id.trim().is_empty() {
                format!("ch-{}", ch.index + 1)
            } else {
                ch.id
            },
            href: format!("rbook/ch-{:04}.html", ch.index + 1),
            title: if ch.title.trim().is_empty() {
                format!("Chapter {}", ch.index + 1)
            } else {
                ch.title
            },
            body_html: ch.body_html,
            word_count: ch.word_count,
        })
        .collect();

    if chapters.is_empty() {
        chapters.push(EpubChapter {
            index: 0,
            id: "ch-1".to_owned(),
            href: "rbook/ch-0001.html".to_owned(),
            title: book.metadata.title.clone(),
            body_html: "<p><em>(Empty canonical document)</em></p>".to_owned(),
            word_count: 0,
        });
    }

    let total_words = chapters.iter().map(|c| c.word_count).sum();
    let author = if book.metadata.authors.is_empty() {
        None
    } else {
        Some(book.metadata.authors.join(", "))
    };
    let language = book
        .metadata
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    ParsedEpubBook {
        title: if book.metadata.title.trim().is_empty() {
            "Untitled Book".to_owned()
        } else {
            book.metadata.title.clone()
        },
        author,
        language,
        chapters,
        total_words,
    }
}

/// Loads all locally cached Tier 2 assets referenced by `book` across `asset_pools`.
/// Missing pools or uncached assets are skipped silently so Tier 1 text always opens offline.
pub fn load_tier2_assets_for_book(
    book: &CanonicalBook,
    asset_pools: &[&Path],
) -> HashMap<String, AssetBlob> {
    let mut out = HashMap::new();
    if book.assets.is_empty() && book.metadata.cover_asset_sha256.is_none() {
        return out;
    }

    let mut mime_hints: HashMap<&str, &str> = HashMap::with_capacity(book.assets.len());
    let mut needed: Vec<String> = Vec::with_capacity(book.assets.len() + 1);
    for asset in &book.assets {
        mime_hints.insert(asset.sha256.as_str(), asset.mime_type.as_str());
        needed.push(asset.sha256.clone());
    }
    if let Some(ref cover) = book.metadata.cover_asset_sha256 {
        if !needed.iter().any(|s| s.eq_ignore_ascii_case(cover)) {
            needed.push(cover.clone());
        }
    }

    for pool_dir in asset_pools {
        // Avoid creating directories or opening SQLite when probing optional read-only pool locations.
        if !GlobalAssetPool::has_pool(pool_dir) {
            continue;
        }
        for sha in &needed {
            if out.contains_key(sha) {
                continue;
            }
            let hint = mime_hints.get(sha.as_str()).copied();
            if let Ok(Some(blob)) = GlobalAssetPool::read_asset_direct(pool_dir, sha, hint) {
                out.insert(sha.clone(), blob);
            }
        }
        if out.len() >= needed.len() {
            break;
        }
    }
    out
}

/// Collects candidate Tier 2 asset pool directories adjacent to `file_path` (if they already exist).
pub fn discover_adjacent_asset_pools(file_path: &Path) -> Vec<PathBuf> {
    let mut pools = Vec::new();
    if let Some(parent) = file_path.parent() {
        for cand in [
            parent.join("tier2_assets"),
            parent.join("assets"),
            parent
                .parent()
                .map(|p| p.join("tier2_assets"))
                .unwrap_or_default(),
        ] {
            if !cand.as_os_str().is_empty() && GlobalAssetPool::has_pool(&cand) {
                pools.push(cand);
            }
        }
    }
    pools
}

/// Decodes raw `.rbk` bytes into a native [`ParsedEpubBook`] with Tier 2 assets inlined.
pub fn parse_rbk_bytes(
    bytes: &[u8],
    asset_pools: &[&Path],
) -> Result<ParsedEpubBook, ReaderCoreError> {
    let book = decode_rbook(bytes)?;
    let assets = load_tier2_assets_for_book(&book, asset_pools);
    Ok(canonical_book_to_parsed(
        &book,
        &assets,
        &HtmlRenderOptions::default(),
    ))
}

/// Opens a `.rbk` / `.rbook` file from disk into a native [`ParsedEpubBook`], automatically
/// checking `asset_pools` plus any sibling `tier2_assets/` pool next to `path`.
pub fn parse_rbk_file(
    path: &Path,
    asset_pools: &[&Path],
) -> Result<ParsedEpubBook, ReaderCoreError> {
    let bytes = fs::read(path)?;
    let adjacent = discover_adjacent_asset_pools(path);
    let mut all_pools: Vec<&Path> = asset_pools.to_vec();
    for adj in &adjacent {
        if !all_pools.contains(&adj.as_path()) {
            all_pools.push(adj.as_path());
        }
    }
    parse_rbk_bytes(&bytes, &all_pools)
}

/// Synthesizes a valid, deterministic **EPUB 3.3** archive from raw `.rbk` bytes + Tier 2 assets.
pub fn render_rbk_bytes_to_epub3(
    bytes: &[u8],
    asset_pools: &[&Path],
) -> Result<(CanonicalBook, Vec<u8>), ReaderCoreError> {
    let book = decode_rbook(bytes)?;
    let assets = load_tier2_assets_for_book(&book, asset_pools);
    let epub = render_epub3_bytes(&book, &assets)?;
    Ok((book, epub))
}

/// Synthesizes a self-contained, zero-JS **HTML5** document from raw `.rbk` bytes + Tier 2 assets.
pub fn render_rbk_bytes_to_html(
    bytes: &[u8],
    asset_pools: &[&Path],
) -> Result<(CanonicalBook, String), ReaderCoreError> {
    let book = decode_rbook(bytes)?;
    let assets = load_tier2_assets_for_book(&book, asset_pools);
    let html = render_standalone_html(&book, &assets, &HtmlRenderOptions::default());
    Ok((book, html))
}

/// Renders raw bytes of ANY supported reflowable book (`.rbk`, `.epub`, `.fb2`, `.txt`, `.md`)
/// into deterministic **EPUB 3.3** bytes.
pub fn render_book_bytes_to_epub3(
    bytes: &[u8],
    format_hint: &str,
    title_hint: &str,
    asset_pools: &[&Path],
) -> Result<(String, Vec<u8>), ReaderCoreError> {
    let fmt = format_hint.trim().trim_start_matches('.').to_ascii_lowercase();
    if is_rbk_bytes(bytes) || fmt == "rbk" || fmt == "rbook" {
        let (book, epub) = render_rbk_bytes_to_epub3(bytes, asset_pools)?;
        return Ok((book.metadata.title, epub));
    }
    if fmt == "epub" && bytes.starts_with(b"PK\x03\x04") {
        let title = if title_hint.trim().is_empty() {
            "Book".to_owned()
        } else {
            title_hint.to_owned()
        };
        return Ok((title, bytes.to_vec()));
    }
    let ingested = ingest_book_bytes(bytes, &fmt, title_hint)?;
    let assets = assets_to_blob_map(&ingested.assets);
    let epub = render_epub3_bytes(&ingested.book, &assets)?;
    Ok((ingested.book.metadata.title, epub))
}

/// Renders raw bytes of ANY supported reflowable book (`.rbk`, `.epub`, `.fb2`, `.txt`, `.md`)
/// into a self-contained **HTML5** document.
pub fn render_book_bytes_to_html(
    bytes: &[u8],
    format_hint: &str,
    title_hint: &str,
    asset_pools: &[&Path],
) -> Result<(String, String), ReaderCoreError> {
    let fmt = format_hint.trim().trim_start_matches('.').to_ascii_lowercase();
    if is_rbk_bytes(bytes) || fmt == "rbk" || fmt == "rbook" {
        let (book, html) = render_rbk_bytes_to_html(bytes, asset_pools)?;
        return Ok((book.metadata.title, html));
    }
    let ingested = ingest_book_bytes(bytes, &fmt, title_hint)?;
    let assets = assets_to_blob_map(&ingested.assets);
    let html = render_standalone_html(&ingested.book, &assets, &HtmlRenderOptions::default());
    Ok((ingested.book.metadata.title, html))
}

// ============================================================================
// Piece-Aligned Seekable Solid Pack (`.rpk`) Inspection, Codec Cache & Reading
// ============================================================================

/// Performs an $O(1)$ tail scan of a local `.rpk` solid pack, returning its complete book catalog,
/// compression telemetry, and whether any required external Stage A (`ZstdDict`) or Stage B
/// (`NeuralAns`) codec artifact is already installed and verified.
pub fn inspect_rpk_pack(
    rpk_path: &Path,
    codec_search_dirs: &[&Path],
    cas_dir: Option<&Path>,
) -> Result<RpkPackOverview, ReaderCoreError> {
    let mut file = File::open(rpk_path)?;
    let (trailer, index) = scan_rpk(&mut file)?;

    let (compression_stage, external_required) = classify_rpk_compression(&trailer, &index);
    let external_installed = if !external_required {
        true
    } else {
        resolve_codec_registry_for_rpk(rpk_path, &trailer, &index, codec_search_dirs, cas_dir)
            .map(|reg| match &index.dict_sha256 {
                Some(sha) => {
                    if compression_stage == "neural_ans" {
                        reg.get_neural_by_sha256(sha).is_some()
                    } else {
                        reg.get_by_sha256(sha).is_some()
                    }
                }
                None => true,
            })
            .unwrap_or(false)
    };

    let books: Vec<RpkBookSummary> = index
        .books
        .iter()
        .enumerate()
        .map(|(idx, b)| RpkBookSummary {
            index: idx,
            edition_id: b.edition_id.clone(),
            work_cluster_id: b.work_cluster_id.clone(),
            title: b.title.clone(),
            author: b.author.clone(),
            language: b.language.clone(),
            domain: b.domain.clone(),
            frame_index: b.frame_index,
            entry_index: b.entry_index,
            is_delta: b.is_delta,
            base_edition_id: b.base_edition_id.clone(),
            rbk_byte_len: b.rbk_byte_len,
            source_byte_len: b.source_byte_len,
            rbk_sha256: b.rbk_sha256.clone(),
            asset_count: b.asset_sha256s.len(),
        })
        .collect();

    Ok(RpkPackOverview {
        path: rpk_path.to_path_buf(),
        shard_name: index.shard_name,
        piece_length: index.piece_length,
        compression_stage: compression_stage.to_owned(),
        codec_id: index.codec_id,
        dict_sha256: index.dict_sha256,
        external_codec_required: external_required,
        external_codec_installed: external_installed,
        book_count: index.stats.book_count,
        base_book_count: index.stats.base_book_count,
        delta_book_count: index.stats.delta_book_count,
        frame_count: index.stats.frame_count,
        total_source_bytes: index.stats.total_source_bytes,
        total_raw_rbk_bytes: index.stats.total_raw_rbk_bytes,
        final_rpk_bytes: index.stats.final_rpk_bytes,
        books,
    })
}

/// Extracts and CRC32/SHA-256-verifies a single canonical `.rbk` book from a local `.rpk` pack
/// in one frame seek (resolving both `FullRbk` and `EditionDelta` entries as well as Stage A
/// inline/external `ZstdDict` and Stage B `NeuralAns` codecs).
///
/// `edition_id_or_index` accepts a book's `edition_id`, its `rbk_sha256`, or a 0-based index (`"0"`).
pub fn extract_rbk_from_rpk(
    rpk_path: &Path,
    edition_id_or_index: &str,
    codec_search_dirs: &[&Path],
    cas_dir: Option<&Path>,
) -> Result<(Vec<u8>, CanonicalBook), ReaderCoreError> {
    let mut probe = File::open(rpk_path)?;
    let (trailer, index) = scan_rpk(&mut probe)?;
    let registry =
        resolve_codec_registry_for_rpk(rpk_path, &trailer, &index, codec_search_dirs, cas_dir)?;
    drop(probe);

    let mut reader = RpkReader::open_with_registry(rpk_path, &registry)?;
    let book_idx = resolve_rpk_book_index(reader.index(), edition_id_or_index)?;
    let rbk_bytes = reader.read_rbk_bytes_by_index(book_idx)?;

    // Strictly verify full SHA-256 against the .rpk footer catalog entry as well
    if let Some(entry) = reader.index().books.get(book_idx) {
        if !entry.rbk_sha256.is_empty() {
            let actual = hex::encode(Sha256::digest(&rbk_bytes));
            if !actual.eq_ignore_ascii_case(&entry.rbk_sha256) {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "RPK entry SHA-256 mismatch: expected {}, got {actual}",
                    entry.rbk_sha256
                )));
            }
        }
    }

    let book = decode_rbook(&rbk_bytes)?;
    Ok((rbk_bytes, book))
}

/// Opens a single book directly from a local `.rpk` solid pack into the native reflowable reader
/// (`ParsedEpubBook`), resolving any Tier 2 assets in `asset_pools` or adjacent to `rpk_path`.
pub fn open_rpk_book_parsed(
    rpk_path: &Path,
    edition_id_or_index: &str,
    codec_search_dirs: &[&Path],
    cas_dir: Option<&Path>,
    asset_pools: &[&Path],
) -> Result<ParsedEpubBook, ReaderCoreError> {
    let (_, book) = extract_rbk_from_rpk(rpk_path, edition_id_or_index, codec_search_dirs, cas_dir)?;
    let adjacent = discover_adjacent_asset_pools(rpk_path);
    let mut all_pools: Vec<&Path> = asset_pools.to_vec();
    for adj in &adjacent {
        if !all_pools.contains(&adj.as_path()) {
            all_pools.push(adj.as_path());
        }
    }
    let assets = load_tier2_assets_for_book(&book, &all_pools);
    Ok(canonical_book_to_parsed(
        &book,
        &assets,
        &HtmlRenderOptions::default(),
    ))
}

/// Installs and SHA-256-verifies a Stage A (`.zdict`) or Stage B (`.rnlm`) codec file into
/// `cas_dir` (`dicts/sha256/<sha>.zdict` or `models/sha256/<sha>.rnlm`) so both `bt-slicer`
/// P2P slicing and local `.rpk` opening can use it immediately.
pub fn install_codec_artifact_into_cas(
    source_path: &Path,
    expected_sha256: Option<&str>,
    cas_dir: &Path,
) -> Result<InstalledCodecInfo, ReaderCoreError> {
    let bytes = fs::read(source_path)?;
    if bytes.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "codec artifact '{}' is empty",
            source_path.display()
        )));
    }
    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if let Some(exp) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        if !actual_sha.eq_ignore_ascii_case(exp) {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "codec SHA-256 mismatch: expected {}, got {actual_sha}",
                exp.to_ascii_lowercase()
            )));
        }
    }

    let cas = CasStore::open(cas_dir)?;
    let stem = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&actual_sha)
        .to_owned();

    if bytes.len() >= RNLM_MAGIC.len() && &bytes[..RNLM_MAGIC.len()] == RNLM_MAGIC {
        // Validate frozen integer RWKV model header & weights before caching
        let model = RnlmModel::from_bytes(&bytes)?;
        let cached_path =
            cas.put_verified_neural_model(&model.sha256_hex, bytes.len() as u64, &bytes)?;
        return Ok(InstalledCodecInfo {
            codec_id: stem,
            codec: "neural_ans".to_owned(),
            artifact_sha256: model.sha256_hex,
            byte_len: bytes.len() as u64,
            cached_path,
        });
    }

    let cached_path = cas.put_verified_codec_artifact(&actual_sha, bytes.len() as u64, &bytes)?;
    Ok(InstalledCodecInfo {
        codec_id: stem,
        codec: "zstd_dict".to_owned(),
        artifact_sha256: actual_sha,
        byte_len: bytes.len() as u64,
        cached_path,
    })
}

/// Lists all locally cached Stage A (`.zdict`) and Stage B (`.rnlm`) codec artifacts across
/// `cas_dir` and any optional `extra_dirs`.
pub fn list_installed_codecs_in_dirs(
    cas_dir: &Path,
    extra_dirs: &[&Path],
) -> Vec<InstalledCodecInfo> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    let mut scan_dir = |dir: &Path, default_codec: Option<&str>| {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let codec = match (ext.as_str(), default_codec) {
                ("rnlm", _) => "neural_ans",
                ("zdict", _) => "zstd_dict",
                (_, Some(c)) => c,
                _ => continue,
            };
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let sha = hex::encode(Sha256::digest(&bytes));
            if !seen.insert(sha.clone()) {
                continue;
            }
            let codec_id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&sha)
                .to_owned();
            out.push(InstalledCodecInfo {
                codec_id,
                codec: codec.to_owned(),
                artifact_sha256: sha,
                byte_len: bytes.len() as u64,
                cached_path: path,
            });
        }
    };

    scan_dir(&cas_dir.join("dicts").join("sha256"), Some("zstd_dict"));
    scan_dir(&cas_dir.join("models").join("sha256"), Some("neural_ans"));
    for d in extra_dirs {
        scan_dir(d, None);
    }
    out.sort_by(|a, b| a.codec.cmp(&b.codec).then_with(|| a.codec_id.cmp(&b.codec_id)));
    out
}

/// Writes `bytes` atomically to `output_path` and returns an [`ExportedBookFile`] summary.
pub fn write_exported_book(
    output_path: &Path,
    format: &str,
    title: &str,
    bytes: &[u8],
) -> Result<ExportedBookFile, ReaderCoreError> {
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = output_path.with_extension(format!("{format}.tmp"));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, output_path)?;
    let file_sha256 = hex::encode(Sha256::digest(bytes));
    Ok(ExportedBookFile {
        format: format.to_owned(),
        output_path: output_path.to_path_buf(),
        byte_len: bytes.len() as u64,
        file_sha256,
        title: title.to_owned(),
    })
}

/// Generates a filesystem-safe export filename stem from a book title.
pub fn sanitize_export_stem(title: &str) -> String {
    let mut out = String::new();
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if matches!(ch, ' ' | '-' | '_' | '.') && !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "raivo_book".to_owned()
    } else {
        trimmed.chars().take(72).collect()
    }
}

fn classify_rpk_compression(trailer: &RpkTrailer, index: &RpkFooterIndex) -> (&'static str, bool) {
    let is_neural = (trailer.flags & RPK_FLAG_EXTERNAL_NEURAL_MODEL) != 0
        || index
            .frames
            .iter()
            .any(|f| f.compression_flag == CompressionFlag::NeuralAns.as_u8());
    if is_neural {
        return ("neural_ans", true);
    }
    if trailer.dict_len > 0 {
        return ("zstd_dict_inline", false);
    }
    if (trailer.flags & RPK_FLAG_EXTERNAL_CODEC_DICT) != 0 || index.dict_sha256.is_some() {
        return ("zstd_dict_external", true);
    }
    if index
        .frames
        .iter()
        .any(|f| f.compression_flag == CompressionFlag::ZipZstd.as_u8())
    {
        return ("zstd_solid", false);
    }
    ("none", false)
}

fn resolve_rpk_book_index(
    index: &RpkFooterIndex,
    edition_id_or_index: &str,
) -> Result<usize, ReaderCoreError> {
    let key = edition_id_or_index.trim();
    if key.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "book edition_id or index cannot be empty".into(),
        ));
    }
    if let Some(pos) = index.books.iter().position(|b| {
        b.edition_id.eq_ignore_ascii_case(key) || b.rbk_sha256.eq_ignore_ascii_case(key)
    }) {
        return Ok(pos);
    }
    if let Ok(idx) = key.parse::<usize>() {
        if idx < index.books.len() {
            return Ok(idx);
        }
    }
    Err(ReaderCoreError::BookNotFound(format!(
        "book '{key}' not found in .rpk shard '{}'",
        index.shard_name
    )))
}

fn resolve_codec_registry_for_rpk(
    rpk_path: &Path,
    trailer: &RpkTrailer,
    index: &RpkFooterIndex,
    codec_search_dirs: &[&Path],
    cas_dir: Option<&Path>,
) -> Result<CodecRegistry, ReaderCoreError> {
    let mut registry = CodecRegistry::new();
    let (stage, external_required) = classify_rpk_compression(trailer, index);
    if !external_required {
        return Ok(registry);
    }
    let Some(ref expected_sha) = index.dict_sha256 else {
        return Ok(registry);
    };
    let expected_lower = expected_sha.to_ascii_lowercase();
    if expected_lower.len() != 64 || !expected_lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(registry);
    }
    let codec_id = index.codec_id.as_deref().unwrap_or(stage);
    let is_neural = stage == "neural_ans";

    // 1. Fast path: verified CAS store (`dicts/sha256/<sha>.zdict` or `models/sha256/<sha>.rnlm`)
    if let Some(cas_root) = cas_dir {
        let cas_path = if is_neural {
            cas_root
                .join("models")
                .join("sha256")
                .join(format!("{expected_lower}.rnlm"))
        } else {
            cas_root
                .join("dicts")
                .join("sha256")
                .join(format!("{expected_lower}.zdict"))
        };
        if try_register_artifact_file(&mut registry, &cas_path, is_neural, codec_id, &expected_lower) {
            return Ok(registry);
        }
    }

    // 2. Search caller dirs + sibling dirs adjacent to the `.rpk` file
    let mut dirs: Vec<PathBuf> = codec_search_dirs.iter().map(|p| p.to_path_buf()).collect();
    if let Some(parent) = rpk_path.parent() {
        for cand in [
            parent.to_path_buf(),
            parent.join("codecs"),
            parent.join("dicts"),
            parent.join("models"),
            parent.parent().map(Path::to_path_buf).unwrap_or_default(),
            parent
                .parent()
                .map(|p| p.join("codecs"))
                .unwrap_or_default(),
        ] {
            if !cand.as_os_str().is_empty() && cand.is_dir() && !dirs.contains(&cand) {
                dirs.push(cand);
            }
        }
    }

    let want_ext = if is_neural { "rnlm" } else { "zdict" };
    let mut direct_names = vec![format!("{expected_lower}.{want_ext}")];
    if corpus_pack::is_safe_codec_id(codec_id) {
        direct_names.push(format!("{codec_id}.{want_ext}"));
    }
    for dir in &dirs {
        // Direct filename hits first (`<sha>.<ext>`, safe `<codec_id>.<ext>`)
        for name in &direct_names {
            let p = dir.join(name);
            if try_register_artifact_file(&mut registry, &p, is_neural, codec_id, &expected_lower) {
                return Ok(registry);
            }
        }
        // Scan any `*.rnlm` / `*.zdict` files in this directory by SHA-256
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let matches_ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case(want_ext))
                    .unwrap_or(false);
                if matches_ext
                    && try_register_artifact_file(
                        &mut registry,
                        &p,
                        is_neural,
                        codec_id,
                        &expected_lower,
                    )
                {
                    return Ok(registry);
                }
            }
        }
    }

    Ok(registry)
}

fn try_register_artifact_file(
    registry: &mut CodecRegistry,
    path: &Path,
    is_neural: bool,
    codec_id: &str,
    expected_sha_lower: &str,
) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if actual_sha != expected_sha_lower {
        return false;
    }
    if is_neural {
        if let Ok(model) = RnlmModel::from_verified_bytes(expected_sha_lower, &bytes) {
            registry.register_neural_ans(NeuralAnsCodec::from_model(
                codec_id,
                "*",
                "*",
                Arc::new(model),
                DEFAULT_NEURAL_CHUNK_BYTES,
            ));
            return true;
        }
    } else if let Ok(codec) =
        ZstdDictCodec::from_verified_bytes(codec_id, "*", "*", expected_sha_lower, bytes, 6)
    {
        registry.register_zstd_dict(codec);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use container_index::RpkFooterIndex;
    use tempfile::tempdir;

    #[test]
    fn resolve_codec_registry_rejects_traversal_codec_id_and_symlinks() {
        let tmp = tempdir().unwrap();
        let shard_dir = tmp.path().join("shards");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&shard_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let dict_bytes = b"fake-dict-payload-bytes-0123456789";
        let dict_sha = hex::encode(Sha256::digest(dict_bytes));
        let outside_dict = outside.join("secret.zdict");
        fs::write(&outside_dict, dict_bytes).unwrap();

        let trailer = RpkTrailer {
            footer_offset: 0,
            footer_len: 0,
            footer_uncompressed_len: 0,
            footer_crc32: 0,
            dict_offset: 0,
            dict_len: 0,
            piece_length: 16384,
            flags: RPK_FLAG_EXTERNAL_CODEC_DICT,
        };
        let index = RpkFooterIndex {
            schema_version: 1,
            shard_name: "test".into(),
            piece_length: 16384,
            codec_id: Some("../outside/secret".into()),
            dict_sha256: Some(dict_sha.clone()),
            dict_offset: 0,
            dict_len: 0,
            frames: vec![],
            books: vec![],
            stats: container_index::RpkPackStats::default(),
        };
        let reg = resolve_codec_registry_for_rpk(
            &shard_dir.join("pack.rpk"),
            &trailer,
            &index,
            &[shard_dir.as_path()],
            None,
        )
        .unwrap();
        assert!(reg.get_by_sha256(&dict_sha).is_none());

        #[cfg(unix)]
        {
            let link = shard_dir.join(format!("{dict_sha}.zdict"));
            std::os::unix::fs::symlink(&outside_dict, &link).unwrap();
            let reg_sym = resolve_codec_registry_for_rpk(
                &shard_dir.join("pack.rpk"),
                &trailer,
                &index,
                &[shard_dir.as_path()],
                None,
            )
            .unwrap();
            assert!(reg_sym.get_by_sha256(&dict_sha).is_none());
        }
    }
}
