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
        // Basic CSS sanitization: skip braces or semicolons in selector/property
        if !ov.selector.contains(['{', '}', '<', '>'])
            && !ov.property.contains(['{', '}', ';', '<', '>'])
            && !ov.value.contains(['{', '}', '<', '>'])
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

/// Filters external link URLs to safe schemes (`http://`, `https://`, `mailto:`, `#`).
pub(crate) fn sanitize_href(href: &str) -> Option<&str> {
    let trimmed = href.trim();
    if trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with('#')
    {
        Some(trimmed)
    } else {
        None
    }
}

/// Maps an asset MIME type to a clean lowercase filename extension.
pub(crate) fn extension_for_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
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
