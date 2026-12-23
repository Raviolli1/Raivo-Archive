//! On-the-fly renderers turning a Tier 1 [`crate::model::CanonicalBook`] AST (+ optional Tier 2
//! deduplicated media assets) into clean XSS-safe reader HTML or spec-compliant EPUB 3.3 packages.

pub mod epub3;
pub mod html;

use std::collections::HashMap;

use crate::model::{ExtractedAsset, StyleOverride, StylePreset};

/// Raw Tier 2 asset bytes + MIME type passed to on-the-fly renderers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetBlob {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Converts a slice of [`ExtractedAsset`]s into a lookup map keyed by SHA-256 hex digest.
pub fn assets_to_blob_map(assets: &[ExtractedAsset]) -> HashMap<String, AssetBlob> {
    let mut map = HashMap::with_capacity(assets.len());
    for asset in assets {
        if !asset.bytes.is_empty() {
            map.insert(
                asset.meta.sha256.clone(),
                AssetBlob {
                    mime_type: asset.meta.mime_type.clone(),
                    bytes: asset.bytes.clone(),
                },
            );
        }
    }
    map
}

/// Synthesizes a clean, compact typographic CSS stylesheet from a [`StylePreset`] and overrides.
pub fn stylesheet_for_preset(preset: StylePreset, overrides: &[StyleOverride]) -> String {
    let base = match preset {
        StylePreset::TradeNovel | StylePreset::CompactPocket => {
            "body{font-family:Georgia,'Liberation Serif',serif;line-height:1.65;margin:0;padding:0;}\
             p{margin:0 0 0.9em 0;text-indent:1.25em;}\
             h1,h2,h3,h4{font-weight:600;line-height:1.25;margin:1.4em 0 0.6em;text-indent:0;}"
        }
        StylePreset::AcademicSingleCol
        | StylePreset::AcademicTwoCol
        | StylePreset::Textbook
        | StylePreset::ClassicalCriticalEdition => {
            "body{font-family:'STIX Two Text',Georgia,serif;line-height:1.58;}\
             p{margin:0 0 0.85em 0;text-align:justify;}\
             h1,h2,h3,h4{font-weight:700;line-height:1.25;margin:1.3em 0 0.5em;}\
             .rbook-math-block{margin:1em 0;text-align:center;font-family:'STIX Two Math',serif;}"
        }
        StylePreset::TechnicalCode | StylePreset::ReferenceManual => {
            "body{font-family:-apple-system,BlinkMacSystemFont,'Noto Sans',sans-serif;line-height:1.6;}\
             p{margin:0 0 0.9em 0;}\
             pre,code{font-family:'JetBrains Mono','DejaVu Sans Mono',monospace;font-size:0.9em;}\
             pre{background:#f5f5f5;padding:0.8em;overflow-x:auto;border-radius:4px;}"
        }
        StylePreset::PoetryVerse => {
            "body{font-family:Georgia,serif;line-height:1.7;}\
             .rbook-poem{margin:1.2em 0 1.2em 1.5em;}\
             .rbook-stanza{margin-bottom:1em;}\
             .rbook-verse{margin:0;text-indent:0;}"
        }
        StylePreset::DramaScript
        | StylePreset::PeriodicalArticle
        | StylePreset::ChildrenIllustrated => {
            "body{font-family:Georgia,serif;line-height:1.6;}\
             p{margin:0 0 0.9em 0;}"
        }
    };

    let common = "\
        blockquote{margin:1em 1.5em;padding-left:0.9em;border-left:3px solid #999;font-style:italic;}\
        table.rbook-table{border-collapse:collapse;width:100%;margin:1em 0;font-size:0.95em;}\
        table.rbook-table th,table.rbook-table td{border:1px solid #ccc;padding:0.4em 0.6em;text-align:left;}\
        figure.rbook-figure{margin:1.2em auto;text-align:center;}\
        figure.rbook-figure img{max-width:100%;height:auto;}\
        .rbook-page-anchor{display:inline-block;font-size:0.75em;opacity:0.6;margin:0 0.35em;}\
        .rbook-align-center{text-align:center;text-indent:0;}\
        .rbook-align-end{text-align:right;text-indent:0;}\
        .rbook-align-justify{text-align:justify;}\
        .rbook-footnotes{margin-top:2em;padding-top:0.75em;border-top:1px solid #ccc;font-size:0.9em;}";

    let mut css = format!("{base}\n{common}\n");
    for ov in overrides {
        let sel_low = ov.selector.to_ascii_lowercase();
        let prop_low = ov.property.to_ascii_lowercase();
        let val_low = ov.value.to_ascii_lowercase();
        let has_unsafe = |s: &str, low: &str| {
            s.contains(['{', '}', '<', '>', ';', '\\', '"', '\''])
                || low.contains("/*")
                || low.contains("*/")
                || low.contains("url(")
                || low.contains("@import")
                || low.contains("expression(")
                || low.contains("javascript:")
                || low.contains("behavior")
                || low.contains("-moz-binding")
        };
        if !has_unsafe(&ov.selector, &sel_low)
            && !has_unsafe(&ov.property, &prop_low)
            && !has_unsafe(&ov.value, &val_low)
        {
            css.push_str(&format!("{}{{{}:{};}}\n", ov.selector, ov.property, ov.value));
        }
    }
    css
}

/// Escapes special HTML/XML characters (`&`, `<`, `>`, `"`, `'`).
pub(crate) fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Restricts BCP-47 language attributes to ASCII `[A-Za-z0-9-]` (max 32 chars), defaulting to `"en"`.
pub(crate) fn sanitize_lang_tag(raw: Option<&str>) -> String {
    let cleaned: String = raw
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(32)
        .collect();
    if cleaned.is_empty() {
        "en".to_owned()
    } else {
        cleaned
    }
}

/// Produces a strictly safe, traversal-free filename stem for an asset key inside synthesized EPUBs.
pub(crate) fn sanitize_asset_stem(sha: &str, fallback_idx: usize) -> String {
    let raw_trimmed = sha.trim().to_ascii_lowercase();
    let is_clean_alnum = !raw_trimmed.is_empty()
        && raw_trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if is_clean_alnum {
        raw_trimmed.chars().take(16).collect()
    } else {
        let filtered: String = raw_trimmed
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            .take(12)
            .collect();
        if filtered.is_empty() {
            format!("asset-{fallback_idx}")
        } else {
            format!("{filtered}-{fallback_idx}")
        }
    }
}

/// Returns `true` only for non-active raster image MIME types safe to inline in `data:` URIs.
pub(crate) fn is_safe_raster_image_mime(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/png"
            | "image/jpeg"
            | "image/jpg"
            | "image/webp"
            | "image/gif"
            | "image/avif"
            | "image/jxl"
    )
}

pub(crate) fn normalize_raster_image_mime(mime: &str) -> String {
    let low = mime.trim().to_ascii_lowercase();
    if low == "image/jpg" {
        "image/jpeg".to_owned()
    } else {
        low
    }
}

/// Filters external link URLs to safe schemes (`http://`, `https://`, `mailto:`, `#`), rejecting
/// control characters, backslashes, and mixed-case / obfuscated dangerous schemes.
pub(crate) fn sanitize_href(href: &str) -> Option<&str> {
    let trimmed = href.trim();
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.starts_with("https://")
        || low.starts_with("http://")
        || low.starts_with("mailto:")
        || low.starts_with('#')
    {
        Some(trimmed)
    } else {
        None
    }
}

/// Maps an asset MIME type to a clean lowercase filename extension.
pub(crate) fn extension_for_mime(mime: &str) -> &'static str {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "image/jxl" => "jxl",
        "font/woff2" => "woff2",
        "font/woff" => "woff",
        "font/otf" => "otf",
        "font/ttf" => "ttf",
        _ => "bin",
    }
}
