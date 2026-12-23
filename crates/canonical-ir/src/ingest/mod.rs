//! Pure-Rust semantic importers transforming legacy book containers (`EPUB`, `FB2`,
//! `FB2.ZIP`, `TXT`, `MD`, born-digital `PDF`) and external VLM-OCR exports (`olmOCR`,
//! `MinerU`, `Docling`, structured JSON/Markdown) into [`crate::model::CanonicalBook`] ASTs
//! plus deduplicated Tier 2 [`crate::model::ExtractedAsset`] pools.

pub mod epub;
pub mod fb2;
pub mod pdf;
pub mod text;
pub mod vlm_ocr;

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;

use archive_schema::{CompressionFlag, MultiHasher};
use container_index::zip::scan_zip;
use flate2::read::DeflateDecoder;
use sha2::{Digest, Sha256};

use crate::error::CanonicalError;
use crate::model::{
    AssetKind, AssetRef, ExtractedAsset, IngestedCanonicalBook, ProvenanceRecord,
    DEFAULT_OCR_CONFIDENCE_THRESHOLD,
};

/// Maximum nested container depth accepted by canonical-ir AST ingesters (`BlockQuote`,
/// footnotes, and nested inline spans). Chosen so `2 + 24 * 2 = 50 <= MAX_CBOR_DEPTH (64)`.
pub(crate) const MAX_AST_NESTING_DEPTH: usize = 24;

/// Unified entry point ingesting a book file from disk into canonical `.rbook` IR + Tier 2 assets.
pub fn ingest_book_file(
    path: &Path,
    format_hint: Option<&str>,
    title_hint: Option<&str>,
) -> Result<IngestedCanonicalBook, CanonicalError> {
    let bytes = fs::read(path)?;
    let inferred_fmt = format_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| infer_format_from_path(path));
    let fallback_title = title_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Untitled Work")
                .replace(['_', '-'], " ")
        });
    ingest_book_bytes(&bytes, &inferred_fmt, &fallback_title)
}

/// Unified entry point ingesting raw book bytes into canonical `.rbook` IR + Tier 2 assets.
pub fn ingest_book_bytes(
    bytes: &[u8],
    format_hint: &str,
    title_hint: &str,
) -> Result<IngestedCanonicalBook, CanonicalError> {
    let fmt = format_hint.trim().trim_start_matches('.').to_ascii_lowercase();
    if fmt == "rbk"
        || fmt == "rbook"
        || (bytes.len() >= crate::model::RBOOK_MAGIC.len()
            && &bytes[..crate::model::RBOOK_MAGIC.len()] == crate::model::RBOOK_MAGIC)
    {
        let book = crate::cbor::decode_rbook(bytes)?;
        return Ok(IngestedCanonicalBook {
            book,
            assets: vec![],
            warnings: vec![],
        });
    }
    match fmt.as_str() {
        "epub" => epub::ingest_epub_bytes(bytes, title_hint),
        "fb2" | "fb2.zip" => fb2::ingest_fb2_bytes(bytes, title_hint),
        "txt" | "md" | "markdown" | "text" => text::ingest_text_bytes(bytes, &fmt, title_hint),
        "pdf" => pdf::ingest_pdf_bytes(bytes, title_hint),
        "vlm_ocr" | "ocr_json" | "json" | "jsonl" => {
            vlm_ocr::ingest_vlm_ocr_bytes(bytes, title_hint, DEFAULT_OCR_CONFIDENCE_THRESHOLD)
        }
        other => Err(CanonicalError::UnsupportedFormat(other.to_owned())),
    }
}

/// Computes cryptographic provenance hashes (SHA-256 + MD5 + byte length) for a raw source buffer.
pub(crate) fn compute_source_provenance(bytes: &[u8], source_format: &str) -> ProvenanceRecord {
    let mut hasher = MultiHasher::new();
    hasher.update(bytes);
    let digests = hasher.finalize();
    ProvenanceRecord {
        source_format: source_format.to_owned(),
        source_sha256: Some(hex::encode(digests.sha256)),
        source_md5: Some(hex::encode(digests.md5)),
        source_byte_len: bytes.len() as u64,
        ocr_engine: None,
        overall_confidence: 100,
        needs_vlm_ocr: false,
        tier3_facsimile_infohash: None,
    }
}

const MAX_ZIP_ENTRIES: usize = 8_192;
const MAX_ZIP_ENTRY_UNCOMPRESSED: usize = 32 * 1024 * 1024;
const MAX_ZIP_TOTAL_UNCOMPRESSED: usize = 128 * 1024 * 1024;

/// Unpacks all uncompressed/Deflate ZIP entries into a normalized path map with strict
/// entry-count, per-entry, and cumulative decompression limits.
pub(crate) fn read_zip_entry_map(bytes: &[u8]) -> Result<HashMap<String, Vec<u8>>, CanonicalError> {
    let mut cursor = Cursor::new(bytes);
    let entries = scan_zip(&mut cursor, false)?;
    if entries.len() > MAX_ZIP_ENTRIES {
        return Err(CanonicalError::Ingest(format!(
            "ZIP archive has {} entries (max {MAX_ZIP_ENTRIES})",
            entries.len()
        )));
    }
    let mut map = HashMap::with_capacity(entries.len().min(1024));
    let mut total_unpacked = 0usize;
    for entry in &entries {
        if entry.path.ends_with('/') {
            continue;
        }
        let start = entry.payload_offset as usize;
        let end = start
            .checked_add(entry.compressed_size as usize)
            .ok_or_else(|| CanonicalError::Ingest("ZIP entry offset overflow".into()))?;
        if end > bytes.len() {
            return Err(CanonicalError::Ingest(format!(
                "ZIP entry '{}' exceeds archive length",
                entry.path
            )));
        }
        let remaining_budget = MAX_ZIP_TOTAL_UNCOMPRESSED.saturating_sub(total_unpacked);
        let entry_cap = MAX_ZIP_ENTRY_UNCOMPRESSED.min(remaining_budget);
        let raw = &bytes[start..end];
        let unpacked = match entry.compression_flag {
            CompressionFlag::None => {
                if raw.len() > entry_cap {
                    return Err(CanonicalError::Ingest(format!(
                        "ZIP entry '{}' ({} bytes) exceeds decompression budget ({entry_cap} bytes)",
                        entry.path,
                        raw.len()
                    )));
                }
                raw.to_vec()
            }
            CompressionFlag::ZipDeflate => {
                let mut dec = DeflateDecoder::new(raw).take((entry_cap as u64).saturating_add(1));
                let init_cap = raw.len().saturating_mul(4).min(entry_cap).min(1024 * 1024);
                let mut out = Vec::with_capacity(init_cap);
                dec.read_to_end(&mut out)?;
                if out.len() > entry_cap {
                    return Err(CanonicalError::Ingest(format!(
                        "ZIP entry '{}' exceeds decompression budget ({entry_cap} bytes)",
                        entry.path
                    )));
                }
                out
            }
            _ => continue,
        };
        total_unpacked = total_unpacked.saturating_add(unpacked.len());
        map.insert(normalize_rel_path(&entry.path), unpacked);
    }
    Ok(map)
}

/// Normalizes a relative archive path (`\` -> `/`, collapses `.` and `..`, strips leading `/`).
pub(crate) fn normalize_rel_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Resolves a relative href (`../images/fig1.png#anchor`) against a base archive path (`OEBPS/text/ch1.xhtml`).
pub(crate) fn resolve_rel_href(base_file: &str, href: &str) -> String {
    let clean_href = href.split('#').next().unwrap_or(href).split('?').next().unwrap_or(href);
    let trimmed = clean_href.trim();
    if trimmed.starts_with('/') {
        return normalize_rel_path(trimmed);
    }
    let dir = base_file
        .rsplit_once('/')
        .map(|(d, _)| d)
        .unwrap_or("");
    if dir.is_empty() {
        normalize_rel_path(trimmed)
    } else {
        normalize_rel_path(&format!("{dir}/{trimmed}"))
    }
}

/// Builds a content-addressed Tier 2 [`ExtractedAsset`] from raw bytes + metadata.
pub(crate) fn build_extracted_asset(
    bytes: Vec<u8>,
    kind: AssetKind,
    mime_type: String,
    original_name: Option<String>,
) -> ExtractedAsset {
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let (width, height) = sniff_image_dimensions(&bytes);
    let font_family_token = if kind == AssetKind::FontSubset {
        original_name.as_deref().and_then(map_standard_font_token)
    } else {
        None
    };
    let meta = AssetRef {
        sha256,
        kind,
        mime_type,
        byte_len: bytes.len() as u64,
        width,
        height,
        original_name,
        font_family_token,
    };
    ExtractedAsset { meta, bytes }
}

/// Percent-decodes URL/EPUB path escapes (e.g. `Cover%20Page.jpg` -> `Cover Page.jpg`, UTF-8 sequences).
pub(crate) fn percent_decode_path(input: &str) -> String {
    if !input.contains('%') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Maps ubiquitous embedded publisher font subsets to tiny standard open font tokens.
/// Uses an explicit family allowlist and rejects specialized script, phonetic (IPA), music,
/// or symbol fonts so rare glyph assets are never silently stripped.
pub(crate) fn map_standard_font_token(name: &str) -> Option<String> {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name);
    let stem = base
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(base);
    let low_raw = stem.to_ascii_lowercase();

    // Never strip specialized scripts, phonetic fonts, music notation, emoji, or symbol fonts.
    const PROTECTED_MARKERS: &[&str] = &[
        "ipa", "phonetic", "doulos", "gentium", "charis", "bravura", "music", "petrucci",
        "lily", "symbol", "wingding", "webding", "dingbat", "emoji", "cuneiform", "hieroglyph",
        "runic", "gothic", "fraktur", "hebrew", "arabic", "coptic", "syriac", "tibetan",
        "devanagari", "han", "cjk", "kanji", "hangul", "kana", "thai", "khmer", "braille",
        "ogham", "custom", "ancient",
    ];
    if PROTECTED_MARKERS.iter().any(|m| low_raw.contains(m)) {
        return None;
    }

    // Strip standard weight/style/variable suffixes and normalize separators + digits.
    let mut normalized = low_raw;
    loop {
        let mut stripped = false;
        for suffix in [
            "-variable", "_variable", "-regular", "_regular", "-roman", "_roman",
            "-semibold", "_semibold", "-demibold", "_demibold", "-extrabold", "_extrabold",
            "-ultralight", "_ultralight", "-bolditalic", "_bolditalic", "-bold", "_bold",
            "-italic", "_italic", "-oblique", "_oblique", "-medium", "_medium",
            "-light", "_light", "-thin", "_thin", "-black", "_black",
            "-condensed", "_condensed", "-expanded", "_expanded", "-text", "_text",
            "-display", "_display", "-vf", "_vf", "-mt", "_mt", "-ps", "_ps",
            "regular", "bolditalic", "semibold", "italic", "bold", "medium", "light",
        ] {
            if let Some(rest) = normalized.strip_suffix(suffix) {
                if !rest.is_empty() {
                    normalized = rest.to_owned();
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            break;
        }
    }
    let key: String = normalized
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .trim_end_matches(|c: char| c.is_ascii_digit())
        .to_owned();

    match key.as_str() {
        "ebgaramond" | "garamond" | "adobegaramond" | "adobegaramondpro" | "agaramondpro"
        | "cormorantgaramond" => Some("serif:garamond".into()),
        "timesnewroman" | "times" | "liberationserif" | "tinos" => Some("serif:times".into()),
        "palatino" | "palatinolinotype" | "texgyrepagella" | "georgia" | "bookantiqua"
        | "bookerly" | "charter" | "crimson" | "crimsonpro" | "crimsontext" => {
            Some("serif:palatino".into())
        }
        "computermodern" | "cmr" | "latinmodern" | "lmroman" => {
            Some("serif:latin-modern".into())
        }
        "stix" | "stixtwo" | "stixtwomath" | "stixgeneral" | "cambriamath"
        | "libertinusmath" | "asanamath" | "xitsmath" | "latinmodernmath" => {
            Some("math:stix".into())
        }
        "courier" | "couriernew" | "consolas" | "dejavusansmono" | "liberationmono"
        | "jetbrainsmono" | "firacode" | "notosansmono" => Some("mono:dejavu".into()),
        "notosans" | "notoserif" | "arial" | "helvetica" | "helveticaneue"
        | "liberationsans" | "arimo" | "dejavusans" | "opensans" | "roboto" | "inter" => {
            Some("sans:noto".into())
        }
        _ => None,
    }
}

/// Infers MIME type from filename extension or magic header bytes.
pub(crate) fn sniff_asset_mime(path_hint: &str, bytes: &[u8]) -> String {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return "image/png".into();
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return "image/jpeg".into();
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp".into();
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif".into();
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis") {
        return "image/avif".into();
    }
    if bytes.starts_with(&[0xff, 0x0a]) || bytes.starts_with(&[0x00, 0x00, 0x00, 0x0c, b'J', b'X', b'L', b' ']) {
        return "image/jxl".into();
    }
    let low = path_hint.to_ascii_lowercase();
    if low.ends_with(".svg") {
        "image/svg+xml".into()
    } else if low.ends_with(".png") {
        "image/png".into()
    } else if low.ends_with(".jpg") || low.ends_with(".jpeg") {
        "image/jpeg".into()
    } else if low.ends_with(".webp") {
        "image/webp".into()
    } else if low.ends_with(".avif") {
        "image/avif".into()
    } else if low.ends_with(".jxl") {
        "image/jxl".into()
    } else if low.ends_with(".woff2") {
        "font/woff2".into()
    } else if low.ends_with(".woff") {
        "font/woff".into()
    } else if low.ends_with(".otf") {
        "font/otf".into()
    } else if low.ends_with(".ttf") {
        "font/ttf".into()
    } else {
        "application/octet-stream".into()
    }
}

/// Sniffs PNG/JPEG/GIF image dimensions without decoding full pixels.
pub(crate) fn sniff_image_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    // PNG IHDR
    if bytes.len() >= 24 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (Some(w), Some(h));
    }
    // GIF logical screen descriptor
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        return (Some(w), Some(h));
    }
    // JPEG SOF0/SOF2
    if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xff {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            i += 2;
            if marker == 0xd9 || marker == 0xda {
                break;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf)
                && i + 7 < bytes.len()
            {
                let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
                let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
                return (Some(w), Some(h));
            }
            if seg_len < 2 {
                break;
            }
            i = i.saturating_add(seg_len);
        }
    }
    (None, None)
}

/// Decodes common HTML/XML named & numeric entities.
pub(crate) fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(semi) = rest.as_bytes()[..rest.len().min(16)]
            .iter()
            .position(|&b| b == b';')
        {
            let ent = &rest[1..semi];
            let decoded = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{00a0}'),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "hellip" => Some('…'),
                "lsquo" => Some('‘'),
                "rsquo" => Some('’'),
                "ldquo" => Some('“'),
                "rdquo" => Some('”'),
                "laquo" => Some('«'),
                "raquo" => Some('»'),
                "copy" => Some('©'),
                "times" => Some('×'),
                "divide" => Some('÷'),
                "plusmn" => Some('±'),
                "minus" => Some('−'),
                "deg" => Some('°'),
                "sect" => Some('§'),
                "para" => Some('¶'),
                "dagger" => Some('†'),
                "Dagger" => Some('‡'),
                "bull" => Some('•'),
                "trade" => Some('™'),
                "reg" => Some('®'),
                "pound" => Some('£'),
                "euro" => Some('€'),
                "frac12" => Some('½'),
                "frac14" => Some('¼'),
                "frac34" => Some('¾'),
                "aelig" => Some('æ'),
                "AElig" => Some('Æ'),
                "oelig" => Some('œ'),
                "OElig" => Some('Œ'),
                "eacute" => Some('é'),
                "egrave" => Some('è'),
                "ecirc" => Some('ê'),
                "agrave" => Some('à'),
                "acirc" => Some('â'),
                "ccedil" => Some('ç'),
                "uuml" => Some('ü'),
                "ouml" => Some('ö'),
                "auml" => Some('ä'),
                "szlig" => Some('ß'),
                "ntilde" => Some('ñ'),
                "alpha" => Some('α'),
                "beta" => Some('β'),
                "gamma" => Some('γ'),
                "delta" => Some('δ'),
                "epsilon" => Some('ε'),
                "zeta" => Some('ζ'),
                "eta" => Some('η'),
                "theta" => Some('θ'),
                "iota" => Some('ι'),
                "kappa" => Some('κ'),
                "lambda" => Some('λ'),
                "mu" => Some('μ'),
                "nu" => Some('ν'),
                "xi" => Some('ξ'),
                "omicron" => Some('ο'),
                "pi" => Some('π'),
                "rho" => Some('ρ'),
                "sigma" => Some('σ'),
                "tau" => Some('τ'),
                "upsilon" => Some('υ'),
                "phi" => Some('φ'),
                "chi" => Some('χ'),
                "psi" => Some('ψ'),
                "omega" => Some('ω'),
                "Alpha" => Some('Α'),
                "Beta" => Some('Β'),
                "Gamma" => Some('Γ'),
                "Delta" => Some('Δ'),
                "Epsilon" => Some('Ε'),
                "Zeta" => Some('Ζ'),
                "Eta" => Some('Η'),
                "Theta" => Some('Θ'),
                "Iota" => Some('Ι'),
                "Kappa" => Some('Κ'),
                "Lambda" => Some('Λ'),
                "Mu" => Some('Μ'),
                "Nu" => Some('Ν'),
                "Xi" => Some('Ξ'),
                "Omicron" => Some('Ο'),
                "Pi" => Some('Π'),
                "Rho" => Some('Ρ'),
                "Sigma" => Some('Σ'),
                "Tau" => Some('Τ'),
                "Upsilon" => Some('Υ'),
                "Phi" => Some('Φ'),
                "Chi" => Some('Χ'),
                "Psi" => Some('Ψ'),
                "Omega" => Some('Ω'),
                "le" => Some('≤'),
                "ge" => Some('≥'),
                "ne" => Some('≠'),
                "infin" => Some('∞'),
                "thinsp" => Some('\u{2009}'),
                "ensp" => Some('\u{2002}'),
                "emsp" => Some('\u{2003}'),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => {
                    ent[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

/// Collapses runs of ASCII whitespace into single spaces.
pub(crate) fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

pub(crate) fn infer_format_from_path(path: &Path) -> String {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    if lower.ends_with(".fb2.zip") {
        return "fb2.zip".to_owned();
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "txt".to_owned())
}

#[cfg(test)]
mod tests {
    use super::map_standard_font_token;

    #[test]
    fn font_allowlist_protects_specialized_fonts_and_maps_standard_families() {
        assert_eq!(map_standard_font_token("fonts/BookmanCustomIPA.ttf"), None);
        assert_eq!(map_standard_font_token("AncientMathSymbols.otf"), None);
        assert_eq!(map_standard_font_token("BravuraMusicSans.woff2"), None);
        assert_eq!(map_standard_font_token("DoulosSIL.ttf"), None);
        assert_eq!(map_standard_font_token("NotoSansArabic-Regular.ttf"), None);
        assert_eq!(map_standard_font_token("MyCustomMono-Regular.otf"), None);

        assert_eq!(
            map_standard_font_token("fonts/EBGaramond-Regular.woff2").as_deref(),
            Some("serif:garamond")
        );
        assert_eq!(
            map_standard_font_token("STIXTwoMath-Regular.otf").as_deref(),
            Some("math:stix")
        );
        assert_eq!(
            map_standard_font_token("TimesNewRoman-Bold.ttf").as_deref(),
            Some("serif:times")
        );
    }

    #[test]
    fn decode_xml_entities_handles_multibyte_utf8_across_byte_16() {
        let input = "AT&T says hello\u{201D} &mdash; &copy;";
        assert_eq!(
            super::decode_xml_entities(input),
            "AT&T says hello\u{201D} — ©"
        );
    }

    #[test]
    fn zip_entry_map_rejects_deflate_bomb_and_cumulative_budget_overflow() {
        let big_single = vec![0u8; super::MAX_ZIP_ENTRY_UNCOMPRESSED + 1024];
        let single_bomb = container_index::zip::build_test_zip(&[("bomb.xml", &big_single, true)]);
        let err = super::read_zip_entry_map(&single_bomb).unwrap_err();
        assert!(
            err.to_string().contains("decompression budget"),
            "unexpected error: {err}"
        );

        let chunk = vec![0u8; 28 * 1024 * 1024];
        let cumulative_bomb = container_index::zip::build_test_zip(&[
            ("a.xml", &chunk, true),
            ("b.xml", &chunk, true),
            ("c.xml", &chunk, true),
            ("d.xml", &chunk, true),
            ("e.xml", &chunk, true),
        ]);
        let err2 = super::read_zip_entry_map(&cumulative_bomb).unwrap_err();
        assert!(
            err2.to_string().contains("decompression budget"),
            "unexpected error: {err2}"
        );
    }
}
