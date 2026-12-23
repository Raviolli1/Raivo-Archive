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
        let sel = ov.selector.trim();
        let prop = ov.property.trim().to_ascii_lowercase();
        let val = ov.value.trim();
        if is_safe_css_selector(sel) && is_safe_css_property(&prop) && is_safe_css_value(val) {
            css.push_str(&format!("{sel}{{{prop}:{val};}}\n"));
        }
    }
    css
}

fn is_safe_css_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "blockquote"
            | "pre"
            | "code"
            | "em"
            | "strong"
            | "ul"
            | "ol"
            | "li"
            | "table"
            | "thead"
            | "tbody"
            | "tr"
            | "th"
            | "td"
            | "figure"
            | "figcaption"
            | "hr"
            | "sup"
            | "sub"
            | "small"
            | "a"
            | "span"
            | "div"
    )
}

fn is_safe_rbook_class(cls: &str) -> bool {
    let Some(rest) = cls.strip_prefix(".rbook-") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_safe_css_selector(sel: &str) -> bool {
    if sel.is_empty() || sel.len() > 64 {
        return false;
    }
    if sel.starts_with('.') {
        return is_safe_rbook_class(sel);
    }
    if let Some((tag, rest)) = sel.split_once('.') {
        let cls = format!(".{rest}");
        return is_safe_css_tag(tag) && is_safe_rbook_class(&cls);
    }
    is_safe_css_tag(sel)
}

fn is_safe_css_property(prop: &str) -> bool {
    matches!(
        prop,
        "font-size"
            | "font-style"
            | "font-weight"
            | "font-variant"
            | "line-height"
            | "text-align"
            | "text-indent"
            | "text-decoration"
            | "text-transform"
            | "letter-spacing"
            | "word-spacing"
            | "hyphens"
            | "margin"
            | "margin-top"
            | "margin-right"
            | "margin-bottom"
            | "margin-left"
            | "padding"
            | "padding-top"
            | "padding-right"
            | "padding-bottom"
            | "padding-left"
            | "color"
            | "border-color"
            | "border-top-color"
            | "border-right-color"
            | "border-bottom-color"
            | "border-left-color"
            | "border-width"
            | "border-style"
            | "white-space"
            | "widows"
            | "orphans"
            | "page-break-inside"
            | "break-inside"
    )
}

fn is_safe_css_value(val: &str) -> bool {
    if val.is_empty() || val.len() > 128 {
        return false;
    }
    if !val.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b' ' | b'.' | b',' | b'#' | b'%' | b'+' | b'-')
    }) {
        return false;
    }
    let low = val.to_ascii_lowercase();
    for forbidden in ["url", "http", "data", "javascript", "expression", "import", "var"] {
        if low.contains(forbidden) {
            return false;
        }
    }
    true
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

#[cfg(test)]
mod tests {
    use super::stylesheet_for_preset;
    use crate::model::{StyleOverride, StylePreset};

    #[test]
    fn style_overrides_enforce_strict_selector_property_and_value_allowlists() {
        let overrides = vec![
            // Legitimate rules
            StyleOverride {
                selector: "p".into(),
                property: "line-height".into(),
                value: "1.5".into(),
            },
            StyleOverride {
                selector: ".rbook-epigraph".into(),
                property: "font-style".into(),
                value: "italic".into(),
            },
            StyleOverride {
                selector: "table.rbook-grid".into(),
                property: "margin-left".into(),
                value: "2em".into(),
            },
            // Blocked attacks
            StyleOverride {
                selector: "@font-face".into(),
                property: "font-family".into(),
                value: "evil".into(),
            },
            StyleOverride {
                selector: "body".into(),
                property: "color".into(),
                value: "red".into(),
            },
            StyleOverride {
                selector: "*".into(),
                property: "color".into(),
                value: "red".into(),
            },
            StyleOverride {
                selector: "#app".into(),
                property: "color".into(),
                value: "red".into(),
            },
            StyleOverride {
                selector: "p".into(),
                property: "position".into(),
                value: "fixed".into(),
            },
            StyleOverride {
                selector: "p".into(),
                property: "background-image".into(),
                value: "image(evil.png)".into(),
            },
            StyleOverride {
                selector: "p".into(),
                property: "color".into(),
                value: "url (https://evil.example)".into(),
            },
            StyleOverride {
                selector: "p".into(),
                property: "color".into(),
                value: "var(--secret)".into(),
            },
            StyleOverride {
                selector: "p".into(),
                property: "color".into(),
                value: "src(evil)".into(),
            },
            StyleOverride {
                selector: "p:hover".into(),
                property: "color".into(),
                value: "red".into(),
            },
            StyleOverride {
                selector: "p, body".into(),
                property: "color".into(),
                value: "red".into(),
            },
        ];

        let css = stylesheet_for_preset(StylePreset::TradeNovel, &overrides);
        assert!(css.contains("p{line-height:1.5;}"), "{css}");
        assert!(css.contains(".rbook-epigraph{font-style:italic;}"), "{css}");
        assert!(css.contains("table.rbook-grid{margin-left:2em;}"), "{css}");
        assert!(!css.contains("@font-face"), "{css}");
        assert!(!css.contains("body{color:red"), "{css}");
        assert!(!css.contains("*{color:red"), "{css}");
        assert!(!css.contains("#app"), "{css}");
        assert!(!css.contains("position:fixed"), "{css}");
        assert!(!css.contains("background-image"), "{css}");
        assert!(!css.contains("url ("), "{css}");
        assert!(!css.contains("var(--secret)"), "{css}");
        assert!(!css.contains("src("), "{css}");
        assert!(!css.contains("p:hover"), "{css}");
        assert!(!css.contains("p, body"), "{css}");
    }
}
