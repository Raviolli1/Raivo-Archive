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

/// Parses an `.epub` ZIP byte buffer into ordered sanitized chapters + metadata.
pub fn parse_epub_bytes(bytes: &[u8]) -> Result<ParsedEpubBook, ReaderCoreError> {
    let mut cursor = Cursor::new(bytes);
    let entries = scan_zip(&mut cursor, false)?;

    let mut entry_map: HashMap<String, Vec<u8>> = HashMap::with_capacity(entries.len());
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
        let raw_slice = &bytes[start..end];
        let unpacked = match entry.compression_flag {
            CompressionFlag::None => raw_slice.to_vec(),
            CompressionFlag::ZipDeflate => {
                let mut dec = DeflateDecoder::new(raw_slice);
                let mut out = Vec::with_capacity(entry.uncompressed_size.min(16 * 1024 * 1024) as usize);
                dec.read_to_end(&mut out)?;
                out
            }
            _ => continue,
        };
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

/// Strips executable or dangerous elements (`<script>`, `<style>`, `<iframe>`, `<object>`, `<embed>`)
/// and inline `on*=` / `javascript:` attributes so untrusted archival EPUBs cannot execute JS in WebView.
pub fn sanitize_reader_html(input: &str) -> String {
    let mut s = input.to_owned();
    for dangerous in ["script", "iframe", "object", "embed", "style"] {
        s = remove_paired_tag(&s, dangerous);
    }
    // Strip inline event handlers (`onload="..."`, `onclick='...'`) and `javascript:` links
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(end_rel) = s[i..].find('>') {
                let tag = &s[i..=i + end_rel];
                out.push_str(&sanitize_tag_attributes(tag));
                i += end_rel + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn remove_paired_tag(input: &str, tag: &str) -> String {
    let mut current = input.to_owned();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    loop {
        let lower = current.to_ascii_lowercase();
        let Some(start) = lower.find(&open_pat) else {
            break;
        };
        let after_open = start + open_pat.len();
        let boundary_ok = lower
            .as_bytes()
            .get(after_open)
            .map(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
            .unwrap_or(false);
        if !boundary_ok {
            break;
        }
        let end = match lower[after_open..].find(&close_pat) {
            Some(rel) => after_open + rel + close_pat.len(),
            None => match lower[after_open..].find('>') {
                Some(rel) => after_open + rel + 1,
                None => current.len(),
            },
        };
        current.replace_range(start..end, "");
    }
    current
}

fn sanitize_tag_attributes(tag: &str) -> String {
    let lower = tag.to_ascii_lowercase();
    if lower.starts_with("</") || lower.starts_with("<!--") {
        return tag.to_owned();
    }
    if !lower.contains("on") && !lower.contains("javascript:") {
        return tag.to_owned();
    }
    // Strip `on[a-z]+\s*=\s*("..."|'...')` and replace `javascript:` with `blocked:`
    let cleaned = tag.replace("javascript:", "blocked:").replace("JAVASCRIPT:", "blocked:");
    let mut result = String::with_capacity(cleaned.len());
    let chars: Vec<char> = cleaned.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let is_attr_start = i > 0 && chars[i - 1].is_ascii_whitespace();
        if is_attr_start
            && i + 2 < chars.len()
            && chars[i].eq_ignore_ascii_case(&'o')
            && chars[i + 1].eq_ignore_ascii_case(&'n')
            && chars[i + 2].is_ascii_alphabetic()
        {
            let mut j = i + 2;
            while j < chars.len() && chars[j].is_ascii_alphabetic() {
                j += 1;
            }
            while j < chars.len() && chars[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == '=' {
                j += 1;
                while j < chars.len() && chars[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < chars.len() && (chars[j] == '"' || chars[j] == '\'') {
                    let q = chars[j];
                    j += 1;
                    while j < chars.len() && chars[j] != q {
                        j += 1;
                    }
                    if j < chars.len() {
                        j += 1;
                    }
                } else {
                    while j < chars.len() && !chars[j].is_ascii_whitespace() && chars[j] != '>' {
                        j += 1;
                    }
                }
                i = j;
                continue;
            }
        }
        result.push(chars[i]);
        i += 1;
    }
    result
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
}
