//! Native pure-Rust EPUB 2/3 parser & XSS-safe XHTML sanitizer backed by Phase 1's
//! [`container_index::zip::scan_zip`] + `flate2`.
//!
//! Enables 100% offline, deterministic EPUB reading inside desktop and mobile Tauri v2
//! WebViews without relying on fragile external CDNs or iframe blob URLs.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;

use archive_schema::CompressionFlag;
use container_index::zip::scan_zip;
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};

use crate::error::ReaderCoreError;

/// Parsed EPUB chapter ready for safe rendering in the built-in reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpubChapter {
    pub index: usize,
    pub id: String,
    pub href: String,
    pub title: String,
    /// Sanitized inner HTML body safe for reader display (`<script>`, `<iframe>`, and `on*=` stripped).
    pub body_html: String,
    pub word_count: usize,
}

/// Complete parsed EPUB book structure returned to the native reader UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedEpubBook {
    pub title: String,
    pub author: Option<String>,
    pub language: Option<String>,
    pub chapters: Vec<EpubChapter>,
    pub total_words: usize,
}

/// Parses an `.epub` file from disk into ordered sanitized chapters + metadata.
pub fn parse_epub_file(path: &Path) -> Result<ParsedEpubBook, ReaderCoreError> {
    let bytes = fs::read(path)?;
    parse_epub_bytes(&bytes)
}

const MAX_EPUB_ZIP_ENTRIES: usize = 4_096;
const MAX_EPUB_ENTRY_UNCOMPRESSED: usize = 16 * 1024 * 1024;
const MAX_EPUB_TOTAL_UNCOMPRESSED: usize = 128 * 1024 * 1024;

/// Parses an `.epub` ZIP byte buffer into ordered sanitized chapters + metadata.
pub fn parse_epub_bytes(bytes: &[u8]) -> Result<ParsedEpubBook, ReaderCoreError> {
    let mut cursor = Cursor::new(bytes);
    let entries = scan_zip(&mut cursor, false)?;
    if entries.len() > MAX_EPUB_ZIP_ENTRIES {
        return Err(ReaderCoreError::EpubParse(format!(
            "EPUB archive has {} entries (max {MAX_EPUB_ZIP_ENTRIES})",
            entries.len()
        )));
    }

    let mut entry_map: HashMap<String, Vec<u8>> = HashMap::with_capacity(entries.len().min(1024));
    let mut total_unpacked = 0usize;
    for entry in &entries {
        if entry.path.ends_with('/') {
            continue;
        }
        let start = entry.payload_offset as usize;
        let end = start
            .checked_add(entry.compressed_size as usize)
            .ok_or_else(|| ReaderCoreError::EpubParse("ZIP entry offset overflow".into()))?;
        if end > bytes.len() {
            return Err(ReaderCoreError::EpubParse(format!(
                "ZIP entry '{}' exceeds buffer length",
                entry.path
            )));
        }
        let remaining_budget = MAX_EPUB_TOTAL_UNCOMPRESSED.saturating_sub(total_unpacked);
        let entry_cap = MAX_EPUB_ENTRY_UNCOMPRESSED.min(remaining_budget);
        let raw_slice = &bytes[start..end];
        let unpacked = match entry.compression_flag {
            CompressionFlag::None => {
                if raw_slice.len() > entry_cap {
                    return Err(ReaderCoreError::EpubParse(format!(
                        "ZIP entry '{}' ({} bytes) exceeds decompression budget ({entry_cap} bytes)",
                        entry.path,
                        raw_slice.len()
                    )));
                }
                raw_slice.to_vec()
            }
            CompressionFlag::ZipDeflate => {
                let mut dec =
                    DeflateDecoder::new(raw_slice).take((entry_cap as u64).saturating_add(1));
                let init_cap = raw_slice
                    .len()
                    .saturating_mul(4)
                    .min(entry_cap)
                    .min(1024 * 1024);
                let mut out = Vec::with_capacity(init_cap);
                dec.read_to_end(&mut out)?;
                if out.len() > entry_cap {
                    return Err(ReaderCoreError::EpubParse(format!(
                        "ZIP entry '{}' exceeds decompression budget ({entry_cap} bytes)",
                        entry.path
                    )));
                }
                out
            }
            _ => continue,
        };
        total_unpacked = total_unpacked.saturating_add(unpacked.len());
        entry_map.insert(normalize_zip_path(&entry.path), unpacked);
    }

    // 1. Locate OPF package path from `META-INF/container.xml` (fallback: first `.opf` entry)
    let opf_path = entry_map
        .get("META-INF/container.xml")
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|xml| extract_xml_attr(xml, "rootfile", "full-path"))
        .map(|p| normalize_zip_path(&p))
        .or_else(|| {
            entry_map
                .keys()
                .find(|k| k.to_ascii_lowercase().ends_with(".opf"))
                .cloned()
        })
        .ok_or_else(|| {
            ReaderCoreError::EpubParse("could not locate OPF package inside EPUB".into())
        })?;

    let opf_bytes = entry_map.get(&opf_path).ok_or_else(|| {
        ReaderCoreError::EpubParse(format!("OPF file '{opf_path}' missing from EPUB archive"))
    })?;
    let opf_xml = String::from_utf8_lossy(opf_bytes);
    let opf_dir = opf_path
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");

    let title = extract_tag_text(&opf_xml, "dc:title")
        .or_else(|| extract_tag_text(&opf_xml, "title"))
        .map(|s| decode_xml_entities(&s))
        .unwrap_or_else(|| "Untitled EPUB".to_owned());
    let author = extract_tag_text(&opf_xml, "dc:creator")
        .or_else(|| extract_tag_text(&opf_xml, "creator"))
        .map(|s| decode_xml_entities(&s));
    let language = extract_tag_text(&opf_xml, "dc:language")
        .or_else(|| extract_tag_text(&opf_xml, "language"))
        .map(|s| decode_xml_entities(&s));

    // 2. Parse <manifest> items (id -> (href, media-type))
    let mut manifest_items: HashMap<String, (String, String)> = HashMap::new();
    for tag in find_xml_tags(&opf_xml, "item") {
        if let (Some(id), Some(href)) = (
            extract_attr_from_tag(tag, "id"),
            extract_attr_from_tag(tag, "href"),
        ) {
            let media = extract_attr_from_tag(tag, "media-type").unwrap_or_default();
            manifest_items.insert(id, (href, media));
        }
    }

    // 3. Walk <spine> <itemref idref="..."> in reading order
    let mut spine_ids: Vec<String> = Vec::new();
    for tag in find_xml_tags(&opf_xml, "itemref") {
        if let Some(idref) = extract_attr_from_tag(tag, "idref") {
            spine_ids.push(idref);
        }
    }

    // Fallback: if spine is empty, sort HTML/XHTML files lexicographically
    if spine_ids.is_empty() {
        let mut fallback: Vec<String> = manifest_items
            .iter()
            .filter(|(_, (href, mt))| {
                mt.contains("html")
                    || href.ends_with(".xhtml")
                    || href.ends_with(".html")
                    || href.ends_with(".htm")
            })
            .map(|(id, _)| id.clone())
            .collect();
        fallback.sort();
        spine_ids = fallback;
    }

    let mut chapters = Vec::new();
    let mut total_words = 0usize;

    for idref in spine_ids {
        let Some((rel_href, _media_type)) = manifest_items.get(&idref) else {
            continue;
        };
        let resolved = resolve_rel_path(opf_dir, rel_href);
        let Some(raw_html_bytes) = entry_map.get(&resolved) else {
            continue;
        };
        let raw_html = String::from_utf8_lossy(raw_html_bytes);
        let body = extract_body_inner(&raw_html);
        let sanitized = sanitize_reader_html(&body);
        let plain_words = count_plain_words(&sanitized);
        let chapter_title = extract_tag_text(&raw_html, "h1")
            .or_else(|| extract_tag_text(&raw_html, "h2"))
            .or_else(|| extract_tag_text(&raw_html, "title"))
            .map(|t| strip_html_tags(&decode_xml_entities(&t)).trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("Section {}", chapters.len() + 1));

        total_words += plain_words;
        chapters.push(EpubChapter {
            index: chapters.len(),
            id: idref,
            href: resolved,
            title: chapter_title,
            body_html: sanitized,
            word_count: plain_words,
        });
    }

    if chapters.is_empty() {
        return Err(ReaderCoreError::EpubParse(
            "EPUB archive contained no readable XHTML/HTML spine chapters".into(),
        ));
    }

    Ok(ParsedEpubBook {
        title,
        author,
        language,
        chapters,
        total_words,
    })
}

fn normalize_zip_path(path: &str) -> String {
    let cleaned = path.trim().replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in cleaned.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn resolve_rel_path(base_dir: &str, href: &str) -> String {
    let no_frag = href.split('#').next().unwrap_or(href);
    let unescaped = percent_decode(no_frag);
    if base_dir.is_empty() {
        normalize_zip_path(&unescaped)
    } else {
        normalize_zip_path(&format!("{base_dir}/{unescaped}"))
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find_xml_tags<'a>(xml: &'a str, tag_name: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let needle = format!("<{tag_name}");
    let mut rest = xml;
    while let Some(pos) = rest.find(&needle) {
        let after = &rest[pos + needle.len()..];
        let boundary_ok = after
            .as_bytes()
            .first()
            .map(|&b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
            .unwrap_or(false);
        if boundary_ok {
            if let Some(end) = after.find('>') {
                out.push(&rest[pos..pos + needle.len() + end + 1]);
                rest = &after[end + 1..];
                continue;
            }
        }
        rest = after;
    }
    out
}

fn extract_xml_attr(xml: &str, tag_name: &str, attr_name: &str) -> Option<String> {
    for tag in find_xml_tags(xml, tag_name) {
        if let Some(val) = extract_attr_from_tag(tag, attr_name) {
            return Some(val);
        }
    }
    None
}

fn extract_attr_from_tag(tag: &str, attr_name: &str) -> Option<String> {
    let mut search = tag;
    while let Some(pos) = search.find(attr_name) {
        let before_ok = pos == 0
            || search.as_bytes()[pos - 1].is_ascii_whitespace()
            || search.as_bytes()[pos - 1] == b'<';
        let after = &search[pos + attr_name.len()..];
        let trimmed = after.trim_start();
        if before_ok && trimmed.starts_with('=') {
            let val_part = trimmed[1..].trim_start();
            if let Some(quote) = val_part.bytes().next().filter(|&b| b == b'"' || b == b'\'') {
                let inner = &val_part[1..];
                if let Some(end) = inner.find(quote as char) {
                    return Some(inner[..end].to_owned());
                }
            }
        }
        search = after;
    }
    None
}

pub(crate) fn extract_tag_text(xml: &str, tag_name: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let open = format!("<{}", tag_name.to_ascii_lowercase());
    let close = format!("</{}>", tag_name.to_ascii_lowercase());
    let start = lower.find(&open)?;
    let open_end = lower[start..].find('>')? + start + 1;
    let close_start = lower[open_end..].find(&close)? + open_end;
    Some(xml[open_end..close_start].trim().to_owned())
}

fn extract_body_inner(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(body_pos) = lower.find("<body") {
        if let Some(open_end_rel) = lower[body_pos..].find('>') {
            let content_start = body_pos + open_end_rel + 1;
            if let Some(close_rel) = lower[content_start..].find("</body>") {
                return html[content_start..content_start + close_rel].to_owned();
            }
            return html[content_start..].to_owned();
        }
    }
    html.to_owned()
}

/// Sanitizes untrusted archival EPUB/FB2 HTML via a single-pass, quote-aware, strict allowlist
/// tokenizer and canonical re-emitter so scripts, styles, event handlers, CSS overlays, SVG/DOM
/// injection, entity-encoded `javascript:` links, and external tracking images cannot survive.
pub fn sanitize_reader_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(rel_lt) = input[i..].find('<') else {
            push_sanitized_text(&input[i..], &mut out);
            break;
        };
        let lt = i + rel_lt;
        push_sanitized_text(&input[i..lt], &mut out);

        // Comments: <!-- ... --> (including HTML5 abrupt closures <!--> and <!--->)
        if input[lt..].starts_with("<!--") {
            if input[lt..].starts_with("<!-->") {
                i = lt + 5;
            } else if input[lt..].starts_with("<!--->") {
                i = lt + 6;
            } else if let Some(end_rel) = input[lt + 4..].find("-->") {
                i = lt + 4 + end_rel + 3;
            } else {
                break; // Unclosed comment drops to EOF
            }
            continue;
        }

        // CDATA sections, DOCTYPE/declarations, and XML processing instructions
        if input[lt..].starts_with("<![CDATA[") {
            if let Some(end_rel) = input[lt + 9..].find("]]>") {
                i = lt + 9 + end_rel + 3;
            } else {
                break;
            }
            continue;
        }
        if input[lt..].starts_with("<!") || input[lt..].starts_with("<?") {
            if let Some(end_rel) = input[lt + 2..].find('>') {
                i = lt + 2 + end_rel + 1;
            } else {
                break;
            }
            continue;
        }

        match scan_html_tag(input, lt) {
            TagScan::NestedLt(inner_lt) => {
                out.push_str("&lt;");
                push_sanitized_text(&input[lt + 1..inner_lt], &mut out);
                i = inner_lt;
            }
            TagScan::Unclosed => {
                out.push_str("&lt;");
                i = lt + 1;
            }
            TagScan::Tag { end } => {
                let raw_tag = &input[lt..end];
                i = end;

                let is_close = raw_tag.starts_with("</");
                let inner_start = if is_close { 2 } else { 1 };
                let inner = &raw_tag[inner_start..raw_tag.len() - 1];
                let trimmed_inner = inner.trim_start_matches(|c: char| c.is_ascii_whitespace());
                let name_end = trimmed_inner
                    .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                    .unwrap_or(trimmed_inner.len());
                let tag_name = trimmed_inner[..name_end].to_ascii_lowercase();
                if tag_name.is_empty()
                    || !tag_name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b':')
                {
                    continue;
                }

                if is_close {
                    if is_allowed_paired_tag(&tag_name) {
                        out.push_str("</");
                        out.push_str(&tag_name);
                        out.push('>');
                    }
                    continue;
                }

                let attr_slice = &trimmed_inner[name_end..];
                let self_closing = is_self_closing_tag_inner(attr_slice);

                if is_raw_text_dropped_tag(&tag_name) {
                    if !self_closing {
                        i = skip_raw_text_element(input, i, &tag_name);
                    }
                    continue;
                }

                if is_subtree_dropped_tag(&tag_name) {
                    if !self_closing {
                        i = skip_dropped_subtree(input, i, &tag_name);
                    }
                    continue;
                }

                if is_allowed_void_tag(&tag_name) {
                    emit_sanitized_open_tag(&tag_name, attr_slice, true, &mut out);
                } else if is_allowed_paired_tag(&tag_name) {
                    emit_sanitized_open_tag(&tag_name, attr_slice, false, &mut out);
                }
                // All other unknown/unsafe tags (meta, link, base, input, button, font, scripting, ...)
                // drop only the tag wrapper while preserving safe inner prose.
            }
        }
    }

    out
}

enum TagScan {
    Tag { end: usize },
    NestedLt(usize),
    Unclosed,
}

/// Scans a `<...>` tag starting at `lt` while respecting single/double-quoted attribute values
/// (so `>` inside quotes never prematurely ends a tag) and rejecting nested unquoted `<`.
fn scan_html_tag(input: &str, lt: usize) -> TagScan {
    let bytes = input.as_bytes();
    let mut i = lt + 1;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'<' => return TagScan::NestedLt(i),
                b'>' => return TagScan::Tag { end: i + 1 },
                _ => {}
            }
        }
        i += 1;
    }

    TagScan::Unclosed
}

fn push_sanitized_text(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_html_attr(input: &str) -> String {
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

fn is_raw_text_dropped_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style")
}

fn is_subtree_dropped_tag(tag: &str) -> bool {
    matches!(
        tag,
        "iframe"
            | "object"
            | "embed"
            | "applet"
            | "noscript"
            | "template"
            | "svg"
            | "head"
            | "title"
            | "textarea"
            | "select"
            | "form"
            | "frame"
            | "frameset"
            | "noframes"
    )
}

fn is_allowed_void_tag(tag: &str) -> bool {
    matches!(tag, "br" | "hr" | "img" | "wbr" | "col")
}

fn is_allowed_paired_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "aside"
            | "main"
            | "nav"
            | "blockquote"
            | "pre"
            | "figure"
            | "figcaption"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "th"
            | "td"
            | "caption"
            | "colgroup"
            | "details"
            | "summary"
            | "address"
            | "center"
            | "span"
            | "a"
            | "em"
            | "i"
            | "strong"
            | "b"
            | "u"
            | "s"
            | "del"
            | "ins"
            | "mark"
            | "small"
            | "sub"
            | "sup"
            | "code"
            | "kbd"
            | "samp"
            | "var"
            | "q"
            | "cite"
            | "abbr"
            | "dfn"
            | "time"
            | "ruby"
            | "rt"
            | "rp"
            | "bdi"
            | "bdo"
    )
}

/// Checks whether a tag's attribute slice ends with an unquoted `/` self-closing marker.
fn is_self_closing_tag_inner(attr_slice: &str) -> bool {
    let bytes = attr_slice.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut last_non_ws: Option<(u8, bool)> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
                last_non_ws = Some((b, true));
            }
        } else {
            match b {
                b'"' | b'\'' => {
                    quote = Some(b);
                    last_non_ws = Some((b, true));
                }
                b if b.is_ascii_whitespace() => {}
                other => {
                    last_non_ws = Some((other, false));
                }
            }
        }
        i += 1;
    }
    last_non_ws == Some((b'/', false))
}

/// Advances past an HTML5 raw-text dropped element (`<script>` or `<style>`) to immediately after
/// its matching `</tag...>` end tag (or EOF if unclosed).
fn skip_raw_text_element(input: &str, start: usize, tag: &str) -> usize {
    let lower = input.to_ascii_lowercase();
    let close_pat = format!("</{tag}");
    let bytes = lower.as_bytes();
    let mut pos = start;
    while let Some(rel) = lower[pos..].find(&close_pat) {
        let idx = pos + rel;
        let after = idx + close_pat.len();
        let boundary_ok = bytes
            .get(after)
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'/' || b == b'>');
        if boundary_ok {
            if let Some(gt_rel) = lower[after..].find('>') {
                return after + gt_rel + 1;
            }
            return input.len();
        }
        pos = after;
    }
    input.len()
}

/// Advances past a non-raw-text dropped subtree (`<iframe>`, `<svg>`, `<object>`, etc.) with
/// proper nesting depth tracking and quote-aware tag scanning.
fn skip_dropped_subtree(input: &str, start: usize, tag: &str) -> usize {
    let mut pos = start;
    let mut depth = 1usize;
    while let Some(rel_lt) = input[pos..].find('<') {
        let lt = pos + rel_lt;
        if input[lt..].starts_with("<!--") {
            if input[lt..].starts_with("<!-->") {
                pos = lt + 5;
            } else if input[lt..].starts_with("<!--->") {
                pos = lt + 6;
            } else if let Some(end_rel) = input[lt + 4..].find("-->") {
                pos = lt + 4 + end_rel + 3;
            } else {
                return input.len();
            }
            continue;
        }
        match scan_html_tag(input, lt) {
            TagScan::NestedLt(inner_lt) => {
                pos = inner_lt;
            }
            TagScan::Unclosed => return input.len(),
            TagScan::Tag { end } => {
                let raw_tag = &input[lt..end];
                pos = end;
                let is_close = raw_tag.starts_with("</");
                let inner_start = if is_close { 2 } else { 1 };
                let inner = &raw_tag[inner_start..raw_tag.len() - 1];
                let trimmed = inner.trim_start_matches(|c: char| c.is_ascii_whitespace());
                let name_end = trimmed
                    .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                    .unwrap_or(trimmed.len());
                if trimmed[..name_end].eq_ignore_ascii_case(tag) {
                    if is_close {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return pos;
                        }
                    } else if !is_self_closing_tag_inner(&trimmed[name_end..]) {
                        depth += 1;
                    }
                }
            }
        }
    }
    input.len()
}

fn parse_html_attributes(attr_slice: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = attr_slice.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Treat both ASCII whitespace and `/` as attribute delimiters (`<img/src="x"/onerror=1>`).
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = attr_slice[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let value = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let val = &attr_slice[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                val.to_owned()
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let raw_val = &attr_slice[val_start..i];
                raw_val.trim_end_matches('/').to_owned()
            }
        } else {
            String::new()
        };

        if !name.is_empty() {
            attrs.push((name, value));
        }
    }

    attrs
}

fn emit_sanitized_open_tag(tag: &str, attr_slice: &str, is_void: bool, out: &mut String) {
    out.push('<');
    out.push_str(tag);

    let mut emitted_href = false;
    let mut emitted_rel = false;
    let mut emitted_src = false;
    let mut emitted_id = false;
    let mut emitted_class = false;
    let mut emitted_title = false;
    let mut emitted_aria_label = false;
    let mut emitted_lang = false;
    let mut emitted_dir = false;
    let mut emitted_math_syntax = false;

    for (name, raw_val) in parse_html_attributes(attr_slice) {
        match name.as_str() {
            "id" if !emitted_id => {
                let cleaned: String = decode_xml_entities(&raw_val)
                    .chars()
                    .filter(|c| !c.is_whitespace() && !c.is_control())
                    .take(128)
                    .collect();
                if !cleaned.is_empty() {
                    out.push_str(" id=\"");
                    out.push_str(&escape_html_attr(&cleaned));
                    out.push('"');
                    emitted_id = true;
                }
            }
            "class" if !emitted_class => {
                let tokens: Vec<String> = raw_val
                    .split_ascii_whitespace()
                    .filter(|tok| {
                        !tok.is_empty()
                            && tok.len() <= 64
                            && tok
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    })
                    .take(16)
                    .map(ToOwned::to_owned)
                    .collect();
                if !tokens.is_empty() {
                    out.push_str(" class=\"");
                    out.push_str(&tokens.join(" "));
                    out.push('"');
                    emitted_class = true;
                }
            }
            "title" if !emitted_title => {
                let decoded = decode_xml_entities(&raw_val);
                out.push_str(" title=\"");
                out.push_str(&escape_html_attr(&decoded));
                out.push('"');
                emitted_title = true;
            }
            "aria-label" if !emitted_aria_label => {
                let decoded = decode_xml_entities(&raw_val);
                out.push_str(" aria-label=\"");
                out.push_str(&escape_html_attr(&decoded));
                out.push('"');
                emitted_aria_label = true;
            }
            "lang" if !emitted_lang => {
                let cleaned: String = raw_val
                    .trim()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .take(32)
                    .collect();
                if !cleaned.is_empty() {
                    out.push_str(" lang=\"");
                    out.push_str(&cleaned);
                    out.push('"');
                    emitted_lang = true;
                }
            }
            "dir" if !emitted_dir => {
                let low = raw_val.trim().to_ascii_lowercase();
                if matches!(low.as_str(), "ltr" | "rtl" | "auto") {
                    out.push_str(" dir=\"");
                    out.push_str(&low);
                    out.push('"');
                    emitted_dir = true;
                }
            }
            "data-math-syntax" if !emitted_math_syntax => {
                let low = raw_val.trim().to_ascii_lowercase();
                if matches!(low.as_str(), "latex" | "typst" | "mathml") {
                    out.push_str(" data-math-syntax=\"");
                    out.push_str(&low);
                    out.push('"');
                    emitted_math_syntax = true;
                }
            }
            "href" if tag == "a" && !emitted_href => {
                if let Some(safe) = sanitize_reader_href(&raw_val) {
                    out.push_str(" href=\"");
                    out.push_str(&escape_html_attr(&safe));
                    out.push('"');
                    emitted_href = true;
                    emitted_rel = true;
                    out.push_str(" rel=\"noopener noreferrer\"");
                }
            }
            "src" if tag == "img" && !emitted_src => {
                if let Some(safe) = sanitize_reader_img_src(&raw_val) {
                    out.push_str(" src=\"");
                    out.push_str(&safe);
                    out.push('"');
                    emitted_src = true;
                }
            }
            "alt" if tag == "img" => {
                let decoded = decode_xml_entities(&raw_val);
                out.push_str(" alt=\"");
                out.push_str(&escape_html_attr(&decoded));
                out.push('"');
            }
            "width" | "height" if tag == "img" => {
                if let Ok(n) = raw_val.trim().parse::<u32>() {
                    if (1..=4096).contains(&n) {
                        out.push(' ');
                        out.push_str(&name);
                        out.push_str("=\"");
                        out.push_str(&n.to_string());
                        out.push('"');
                    }
                }
            }
            "start" if tag == "ol" => {
                if let Ok(n) = raw_val.trim().parse::<u32>() {
                    out.push_str(" start=\"");
                    out.push_str(&n.to_string());
                    out.push('"');
                }
            }
            "colspan" | "rowspan" if matches!(tag, "td" | "th") => {
                if let Ok(n) = raw_val.trim().parse::<u32>() {
                    if (1..=64).contains(&n) {
                        out.push(' ');
                        out.push_str(&name);
                        out.push_str("=\"");
                        out.push_str(&n.to_string());
                        out.push('"');
                    }
                }
            }
            "scope" if matches!(tag, "td" | "th") => {
                let low = raw_val.trim().to_ascii_lowercase();
                if matches!(low.as_str(), "row" | "col" | "rowgroup" | "colgroup") {
                    out.push_str(" scope=\"");
                    out.push_str(&low);
                    out.push('"');
                }
            }
            "span" if matches!(tag, "col" | "colgroup") => {
                if let Ok(n) = raw_val.trim().parse::<u32>() {
                    if (1..=64).contains(&n) {
                        out.push_str(" span=\"");
                        out.push_str(&n.to_string());
                        out.push('"');
                    }
                }
            }
            _ => {}
        }
    }

    let _ = emitted_rel;
    if is_void {
        out.push_str(" />");
    } else {
        out.push('>');
    }
}

/// Decodes HTML entities including semicolon-optional legacy numeric references (e.g. `&#106`,
/// `&#x6a`) so obfuscated `javascript:` / `vbscript:` / `data:` URIs cannot bypass validation.
fn decode_entities_for_url_check(input: &str) -> String {
    let mut current = input.to_owned();
    for _ in 0..3 {
        let step1 = decode_xml_entities(&current);
        let mut out = String::with_capacity(step1.len());
        let bytes = step1.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'&' && i + 2 < bytes.len() && bytes[i + 1] == b'#' {
                let (is_hex, dig_start) =
                    if bytes[i + 2] == b'x' || bytes[i + 2] == b'X' {
                        (true, i + 3)
                    } else {
                        (false, i + 2)
                    };
                let mut j = dig_start;
                while j < bytes.len()
                    && j - dig_start < 8
                    && if is_hex {
                        bytes[j].is_ascii_hexdigit()
                    } else {
                        bytes[j].is_ascii_digit()
                    }
                {
                    j += 1;
                }
                if j > dig_start {
                    let radix = if is_hex { 16 } else { 10 };
                    if let Ok(cp) = u32::from_str_radix(&step1[dig_start..j], radix) {
                        if cp > 0 {
                            if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                                i = if j < bytes.len() && bytes[j] == b';' {
                                    j + 1
                                } else {
                                    j
                                };
                                continue;
                            }
                        }
                    }
                }
            }
            let ch = step1[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        if out == current {
            return out;
        }
        current = out;
    }
    current
}

fn sanitize_reader_href(raw: &str) -> Option<String> {
    let decoded = decode_entities_for_url_check(raw);
    if decoded.contains('\\') {
        return None;
    }
    // Strip all ASCII control chars and whitespace before scheme inspection so `java\tscript:`
    // or `\x01javascript:` cannot evade prefix checks.
    let collapsed: String = decoded
        .chars()
        .filter(|c| !c.is_control() && !c.is_ascii_whitespace())
        .collect();
    let trimmed = decoded.trim();
    if collapsed.is_empty() || trimmed.starts_with("//") {
        return None;
    }
    let low_collapsed = collapsed.to_ascii_lowercase();
    if low_collapsed.starts_with('#')
        || low_collapsed.starts_with("http://")
        || low_collapsed.starts_with("https://")
        || low_collapsed.starts_with("mailto:")
    {
        // Reject raw control chars in the emitted URL itself.
        if trimmed.chars().any(|c| c.is_control()) {
            return None;
        }
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn sanitize_reader_img_src(raw: &str) -> Option<String> {
    let decoded = decode_entities_for_url_check(raw);
    let compact: String = decoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if compact.chars().any(|c| c.is_control()) {
        return None;
    }
    let low = compact.to_ascii_lowercase();
    for (prefix, canon_mime) in [
        ("data:image/png;base64,", "image/png"),
        ("data:image/jpeg;base64,", "image/jpeg"),
        ("data:image/jpg;base64,", "image/jpeg"),
        ("data:image/gif;base64,", "image/gif"),
        ("data:image/webp;base64,", "image/webp"),
        ("data:image/avif;base64,", "image/avif"),
    ] {
        if low.starts_with(prefix) {
            let b64 = &compact[prefix.len()..];
            if !b64.is_empty()
                && b64
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
            {
                return Some(format!("data:{canon_mime};base64,{b64}"));
            }
            return None;
        }
    }
    None
}

pub(crate) fn strip_html_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

pub(crate) fn count_plain_words(html: &str) -> usize {
    strip_html_tags(html).split_whitespace().count()
}

/// Decodes XML/HTML named entities as well as decimal (`&#363;`) and hexadecimal (`&#x016B;`)
/// numeric character references (common in legacy FB2/EPUB/OPDS files for Latvian, Baltic,
/// Cyrillic, and other non-ASCII scripts).
pub(crate) fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let search_len = rest.len().min(16);
        if let Some(semi) = rest.as_bytes()[..search_len]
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
                "nbsp" => Some('\u{00A0}'),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "hellip" => Some('…'),
                "lsquo" => Some('‘'),
                "rsquo" => Some('’'),
                "ldquo" => Some('“'),
                "rdquo" => Some('”'),
                "bdquo" => Some('„'),
                "sbquo" => Some('‚'),
                "laquo" => Some('«'),
                "raquo" => Some('»'),
                "copy" => Some('©'),
                "reg" => Some('®'),
                "trade" => Some('™'),
                "times" => Some('×'),
                "divide" => Some('÷'),
                "plusmn" => Some('±'),
                "minus" => Some('−'),
                "deg" => Some('°'),
                "sect" => Some('§'),
                "para" => Some('¶'),
                "bull" => Some('•'),
                "middot" => Some('·'),
                "euro" => Some('€'),
                "pound" => Some('£'),
                "yen" => Some('¥'),
                "frac12" => Some('½'),
                "frac14" => Some('¼'),
                "frac34" => Some('¾'),
                "shy" => Some('\u{00AD}'),
                "thinsp" => Some('\u{2009}'),
                "ensp" => Some('\u{2002}'),
                "emsp" => Some('\u{2003}'),
                "aelig" => Some('æ'),
                "AElig" => Some('Æ'),
                "oelig" => Some('œ'),
                "OElig" => Some('Œ'),
                "eacute" => Some('é'),
                "Eacute" => Some('É'),
                "egrave" => Some('è'),
                "ecirc" => Some('ê'),
                "agrave" => Some('à'),
                "acirc" => Some('â'),
                "ccedil" => Some('ç'),
                "uuml" => Some('ü'),
                "Uuml" => Some('Ü'),
                "ouml" => Some('ö'),
                "Ouml" => Some('Ö'),
                "auml" => Some('ä'),
                "Auml" => Some('Ä'),
                "szlig" => Some('ß'),
                "ntilde" => Some('ñ'),
                "scaron" => Some('š'),
                "Scaron" => Some('Š'),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .filter(|&cp| cp > 0)
                        .and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..]
                    .parse::<u32>()
                    .ok()
                    .filter(|&cp| cp > 0)
                    .and_then(char::from_u32),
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

/// Builds a valid uncompressed (STORE) EPUB 3 archive in memory — useful for tests and fixtures.
pub fn build_minimal_epub_bytes(
    title: &str,
    author: &str,
    chapters: &[(&str, &str)],
) -> Vec<u8> {
    let container_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;

    let mut manifest_xml = String::new();
    let mut spine_xml = String::new();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("mimetype".into(), b"application/epub+zip".to_vec()),
        ("META-INF/container.xml".into(), container_xml.as_bytes().to_vec()),
    ];

    for (idx, (ch_title, ch_body)) in chapters.iter().enumerate() {
        let id = format!("ch{}", idx + 1);
        let href = format!("chapter_{}.xhtml", idx + 1);
        manifest_xml.push_str(&format!(
            "    <item id=\"{id}\" href=\"{href}\" media-type=\"application/xhtml+xml\"/>\n"
        ));
        spine_xml.push_str(&format!("    <itemref idref=\"{id}\"/>\n"));
        let xhtml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>{ch_title}</title></head><body><h1>{ch_title}</h1>{ch_body}</body></html>"
        );
        files.push((format!("OEBPS/{href}"), xhtml.into_bytes()));
    }

    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{title}</dc:title>
    <dc:creator>{author}</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
{manifest_xml}  </manifest>
  <spine>
{spine_xml}  </spine>
</package>"#
    );
    files.push(("OEBPS/content.opf".into(), opf.into_bytes()));

    build_store_zip(&files)
}

pub(crate) fn build_store_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for (name, data) in entries {
        let local_offset = out.len() as u32;
        let name_bytes = name.as_bytes();
        let crc = crc32_ieee(data);
        let size = data.len() as u32;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // compression = STORE
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&local_offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // EOCD
    let count = entries.len() as u16;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_epub3_spine_chapters_and_sanitizes_scripts_and_handlers() {
        let epub = build_minimal_epub_bytes(
            "Principia Mathematica (Public Domain)",
            "Isaac Newton",
            &[
                (
                    "Chapter 1: Axioms",
                    "<p>Every body perseveres in its state of rest.<script>alert('xss')</script></p><a href=\"javascript:evil()\" onclick=\"steal()\">note</a>",
                ),
                (
                    "Chapter 2: Motion",
                    "<p>The alteration of motion is ever proportional to the motive force.</p>",
                ),
            ],
        );

        let book = parse_epub_bytes(&epub).unwrap();
        assert_eq!(book.title, "Principia Mathematica (Public Domain)");
        assert_eq!(book.author.as_deref(), Some("Isaac Newton"));
        assert_eq!(book.language.as_deref(), Some("en"));
        assert_eq!(book.chapters.len(), 2);
        assert_eq!(book.chapters[0].title, "Chapter 1: Axioms");
        assert!(!book.chapters[0].body_html.contains("<script"));
        assert!(!book.chapters[0].body_html.contains("onclick"));
        assert!(!book.chapters[0].body_html.contains("javascript:"));
        assert!(book.chapters[0].body_html.contains("state of rest"));
        assert_eq!(book.chapters[1].title, "Chapter 2: Motion");
        assert!(book.total_words >= 15);
    }

    #[test]
    fn sanitize_reader_html_blocks_all_xss_bypasses_and_preserves_safe_markup() {
        // 1. Prefix non-boundary bug (`<scripting>` previously aborted loop before `<script>`)
        let prefix = sanitize_reader_html("<scripting>ok</scripting><script>alert(1)</script><p>safe</p>");
        assert!(!prefix.to_ascii_lowercase().contains("<script"), "{prefix}");
        assert!(!prefix.contains("alert(1)"), "{prefix}");
        assert!(prefix.contains("<p>safe</p>"), "{prefix}");

        // 2. Nested tag reconstruction (`<scr<script></script>ipt>`)
        let nested = sanitize_reader_html("<scr<script></script>ipt>alert(1)</script><sc<script>x</script>ript>evil()</script>");
        assert!(!nested.to_ascii_lowercase().contains("<script"), "{nested}");

        // 3. Quoted `>` breakout inside attribute value
        let quoted_gt = sanitize_reader_html("<img alt=\">\" onerror=\"alert(1)\">");
        assert!(!quoted_gt.to_ascii_lowercase().contains("onerror"), "{quoted_gt}");

        // 4. Slash / quote boundary event handlers
        let delim = sanitize_reader_html(
            "<svg/onload=alert(1)></svg><img/src=\"x\"/onerror=alert(1)><img src=\"x\"onerror=alert(2)><p onclick='x'>hi</p>",
        );
        assert!(!delim.to_ascii_lowercase().contains("<svg"), "{delim}");
        assert!(!delim.to_ascii_lowercase().contains("onload"), "{delim}");
        assert!(!delim.to_ascii_lowercase().contains("onerror"), "{delim}");
        assert!(!delim.to_ascii_lowercase().contains("onclick"), "{delim}");
        assert!(delim.contains("<p>hi</p>"), "{delim}");

        // 5. Mixed-case, entity-encoded, semicolon-optional, and control-char javascript:/vbscript:/data: URIs
        let schemes = sanitize_reader_html(
            concat!(
                "<a href=\"JaVaScRiPt:alert(1)\">a</a>",
                "<a href=\"&#106;avascript:alert(2)\">b</a>",
                "<a href=\"&#x6a;avascript:alert(3)\">c</a>",
                "<a href=\"&#106avascript:alert(4)\">d</a>",
                "<a href=\"java&#x09;script:alert(5)\">e</a>",
                "<a href=\"vbscript:evil()\">f</a>",
                "<a href=\"data:text/html,<script>alert(6)</script>\">g</a>",
                "<a href=\"//evil.example/phish\">h</a>",
            ),
        );
        assert!(!schemes.to_ascii_lowercase().contains("href="), "{schemes}");
        assert!(!schemes.to_ascii_lowercase().contains("<script"), "{schemes}");

        // 6. Active styles, meta refresh, base hijack, external tracking img, SVG data URI, CSS overlay
        let active = sanitize_reader_html(
            concat!(
                "<style>body{display:none}</style>",
                "<meta http-equiv=\"refresh\" content=\"0;url=https://evil.com\">",
                "<base href=\"https://evil.com/\">",
                "<img src=\"https://tracker.evil/pixel.png\" alt=\"t\">",
                "<img src=\"data:image/svg+xml;base64,PHN2Zz4=\" alt=\"s\">",
                "<p style=\"position:fixed;inset:0\">phish</p>",
                "<iframe src=\"https://evil.com\">x</iframe>",
                "<iframe srcdoc=\"<script>alert(1)</script>\">y</iframe>",
            ),
        );
        for forbidden in ["<style", "<meta", "<base", "tracker.evil", "svg+xml", "style=", "<iframe", "srcdoc", "display:none"] {
            assert!(!active.to_ascii_lowercase().contains(forbidden), "found {forbidden} in {active}");
        }

        // 7. Legitimate markup, entities, safe links, KaTeX syntax attr, and raster data URI survive
        let valid_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let valid = sanitize_reader_html(&format!(
            "<p class=\"lead\" dir=\"ltr\">Rīga &mdash; &#363; <a href=\"https://example.org/?a=1&amp;b=2\">link</a> <a href=\"#ch2\">ch2</a></p><span class=\"rbook-math-inline\" data-math-syntax=\"latex\">x^2</span><img src=\"data:image/png;base64,{valid_png_b64}\" alt=\"dot\" />"
        ));
        assert!(valid.contains("Rīga &mdash; &#363;"), "{valid}");
        assert!(valid.contains("href=\"https://example.org/?a=1&amp;b=2\" rel=\"noopener noreferrer\""), "{valid}");
        assert!(valid.contains("href=\"#ch2\" rel=\"noopener noreferrer\""), "{valid}");
        assert!(valid.contains("data-math-syntax=\"latex\""), "{valid}");
        assert!(valid.contains(&format!("src=\"data:image/png;base64,{valid_png_b64}\"")), "{valid}");
        assert_eq!(sanitize_reader_html("<p>1 < 2 < 3</p>"), "<p>1 &lt; 2 &lt; 3</p>");
    }

    #[test]
    fn parse_epub_bytes_rejects_deflate_bomb() {
        let huge = vec![0u8; MAX_EPUB_ENTRY_UNCOMPRESSED + 4096];
        let bomb = container_index::zip::build_test_zip(&[("bomb.xhtml", &huge, true)]);
        let err = parse_epub_bytes(&bomb).unwrap_err();
        assert!(
            err.to_string().contains("decompression budget"),
            "unexpected error: {err}"
        );
    }
}
