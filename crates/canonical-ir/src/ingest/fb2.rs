//! Pure-Rust FictionBook 2.0 (`.fb2` and `.fb2.zip`) -> [`CanonicalBook`] AST + Tier 2 Asset Pool importer.
//!
//! Handles UTF-8, UTF-16 LE/BE, and legacy Cyrillic Windows-1251 (`CP1251`) encodings,
//! preserves `<poem>` / `<stanza>` / `<v>`, `<epigraph>`, `<cite>`, `<table>`, footnotes
//! from `<body name="notes">`, and extracts all `<binary>` base64 blobs into the
//! deduplicated SHA-256 Tier 2 asset pool.

use std::collections::{BTreeMap, HashMap};

use base64::Engine as _;

use crate::error::CanonicalError;
use crate::ingest::{
    build_extracted_asset, collapse_whitespace, compute_source_provenance, decode_xml_entities,
    read_zip_entry_map, sniff_asset_mime,
};
use crate::model::{
    AssetKind, AssetRef, Block, BookMetadata, CanonicalBook, CanonicalChapter, ExtractedAsset,
    IngestedCanonicalBook, Inline, StylePreset, TocEntry, RBOOK_SCHEMA_VERSION,
};

/// Ingests raw `.fb2` XML or zipped `.fb2.zip` bytes into a finalized [`CanonicalBook`] + Tier 2 assets.
pub fn ingest_fb2_bytes(
    bytes: &[u8],
    title_hint: &str,
) -> Result<IngestedCanonicalBook, CanonicalError> {
    let is_zip = bytes.starts_with(b"PK\x03\x04");
    let provenance = compute_source_provenance(bytes, if is_zip { "fb2.zip" } else { "fb2" });
    let mut warnings = Vec::new();

    let xml_bytes = if is_zip {
        let entries = read_zip_entry_map(bytes)?;
        let mut keys: Vec<&String> = entries.keys().collect();
        keys.sort();
        let chosen_key = keys
            .iter()
            .copied()
            .find(|k| k.to_ascii_lowercase().ends_with(".fb2"))
            .or_else(|| {
                keys.iter()
                    .copied()
                    .find(|k| k.to_ascii_lowercase().ends_with(".xml"))
            })
            .ok_or_else(|| {
                CanonicalError::Ingest("FB2.ZIP archive contained no .fb2 document".into())
            })?
            .clone();
        entries.get(&chosen_key).cloned().unwrap_or_default()
    } else {
        bytes.to_vec()
    };

    let xml = decode_xml_document_bytes(&xml_bytes);
    let lower_xml = xml.to_ascii_lowercase();
    if !lower_xml.contains("<fictionbook") && !lower_xml.contains("<body") {
        return Err(CanonicalError::Ingest(
            "file does not contain a valid FictionBook 2.0 (<FictionBook>) document".into(),
        ));
    }

    // 1. Bibliographic metadata from <title-info> and <publish-info>
    let title_info = extract_tag_inner(&xml, "title-info").unwrap_or_default();
    let publish_info = extract_tag_inner(&xml, "publish-info").unwrap_or_default();

    let title = extract_tag_inner(&title_info, "book-title")
        .or_else(|| extract_tag_inner(&xml, "book-title"))
        .map(|s| strip_tags_plain(&decode_xml_entities(&s)))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| title_hint.to_owned());

    let authors = extract_fb2_authors(&title_info);
    let language = extract_tag_inner(&title_info, "lang")
        .or_else(|| extract_tag_inner(&xml, "lang"))
        .map(|s| decode_xml_entities(s.trim()).to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let subjects = extract_all_tag_inner(&title_info, "genre")
        .into_iter()
        .map(|s| decode_xml_entities(s.trim()))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();

    let publisher = extract_tag_inner(&publish_info, "publisher")
        .map(|s| strip_tags_plain(&decode_xml_entities(&s)))
        .filter(|s| !s.is_empty());

    let isbn13 = extract_tag_inner(&publish_info, "isbn")
        .map(|s| {
            s.chars()
                .filter(|c| c.is_ascii_digit() || *c == 'X' || *c == 'x')
                .collect::<String>()
        })
        .filter(|s| s.len() == 10 || s.len() == 13);

    let year = extract_tag_inner(&publish_info, "year")
        .or_else(|| extract_tag_inner(&title_info, "date"))
        .and_then(|s| {
            s.chars()
                .filter(|c| c.is_ascii_digit())
                .take(4)
                .collect::<String>()
                .parse::<i64>()
                .ok()
                .filter(|y| (1400..=2100).contains(y))
        });

    let cover_binary_id = extract_tag_inner(&title_info, "coverpage")
        .and_then(|cp| extract_image_href(&cp))
        .map(|h| h.trim_start_matches('#').to_owned());

    // 2. Extract <binary id="..." content-type="..."> blobs into deduplicated Tier 2 assets
    let (id_to_sha, extracted_assets_map) =
        extract_fb2_binaries(&xml, cover_binary_id.as_deref(), &mut warnings);
    let cover_asset_sha256 = cover_binary_id
        .as_deref()
        .and_then(|id| id_to_sha.get(id))
        .cloned();

    // 3. Extract primary <body> and optional <body name="notes"> footnotes
    let bodies = extract_all_bodies(&xml);
    let mut primary_body: Option<&str> = None;
    let mut footnotes: BTreeMap<String, Vec<Block>> = BTreeMap::new();

    for (name_attr, inner) in &bodies {
        let is_notes = name_attr
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case("notes") || n.eq_ignore_ascii_case("comments"));
        if is_notes {
            for (sec_id, sec_inner) in split_top_level_sections(inner) {
                let fn_id = sec_id.unwrap_or_else(|| format!("note-{}", footnotes.len() + 1));
                let blocks = parse_fb2_blocks(&sec_inner, &id_to_sha);
                if !blocks.is_empty() {
                    footnotes.insert(fn_id, blocks);
                }
            }
        } else if primary_body.is_none() {
            primary_body = Some(inner.as_str());
        }
    }

    let primary_body = primary_body
        .or_else(|| bodies.first().map(|(_, b)| b.as_str()))
        .ok_or_else(|| {
            CanonicalError::Ingest("FictionBook document contained no <body> element".into())
        })?;

    // 4. Parse sections into ordered CanonicalChapters
    let mut chapters: Vec<CanonicalChapter> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();

    if let Some(annotation_raw) = extract_tag_inner(&title_info, "annotation") {
        let ann_blocks = parse_fb2_blocks(&annotation_raw, &id_to_sha);
        if !ann_blocks.is_empty() {
            toc.push(TocEntry {
                title: "Annotation".into(),
                level: 1,
                chapter_index: 0,
                block_index: Some(0),
            });
            chapters.push(CanonicalChapter {
                id: "fb2-annotation".into(),
                title: "Annotation".into(),
                blocks: ann_blocks,
            });
        }
    }

    let top_sections = split_top_level_sections(primary_body);
    if top_sections.is_empty() {
        let blocks = parse_fb2_blocks(primary_body, &id_to_sha);
        if !blocks.is_empty() {
            let idx = chapters.len() as u32;
            toc.push(TocEntry {
                title: title.clone(),
                level: 1,
                chapter_index: idx,
                block_index: Some(0),
            });
            chapters.push(CanonicalChapter {
                id: "fb2-body".into(),
                title: title.clone(),
                blocks,
            });
        }
    } else {
        for (idx, (sec_id, sec_inner)) in top_sections.into_iter().enumerate() {
            let blocks = parse_fb2_blocks(&sec_inner, &id_to_sha);
            if blocks.is_empty() {
                continue;
            }
            let sec_title = extract_tag_inner(&sec_inner, "title")
                .map(|t| strip_tags_plain(&decode_xml_entities(&t)))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| format!("Section {}", idx + 1));
            let ch_idx = chapters.len() as u32;
            toc.push(TocEntry {
                title: sec_title.clone(),
                level: 1,
                chapter_index: ch_idx,
                block_index: Some(0),
            });
            chapters.push(CanonicalChapter {
                id: sec_id.unwrap_or_else(|| format!("fb2-sec-{}", idx + 1)),
                title: sec_title,
                blocks,
            });
        }
    }

    if chapters.is_empty() {
        return Err(CanonicalError::Ingest(
            "FictionBook <body> contained zero readable chapters".into(),
        ));
    }

    let poem_count: usize = chapters
        .iter()
        .flat_map(|c| c.blocks.iter())
        .filter(|b| matches!(b, Block::Poem { .. }))
        .count();
    let total_blocks: usize = chapters.iter().map(|c| c.blocks.len()).sum();
    let style_preset = if total_blocks > 0 && poem_count * 2 >= total_blocks {
        StylePreset::PoetryVerse
    } else {
        StylePreset::TradeNovel
    };

    let asset_refs: Vec<AssetRef> = extracted_assets_map
        .values()
        .map(|a| a.meta.clone())
        .collect();
    let extracted_assets: Vec<ExtractedAsset> = extracted_assets_map.into_values().collect();

    let work_id = isbn13
        .as_ref()
        .map(|isbn| format!("isbn:{isbn}"))
        .or_else(|| provenance.source_sha256.as_ref().map(|s| format!("sha256:{s}")))
        .unwrap_or_else(|| "work:fb2".into());

    let mut book = CanonicalBook {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: work_id,
        edition_id: String::new(),
        metadata: BookMetadata {
            title,
            authors,
            language,
            year,
            publisher,
            isbn13,
            subjects,
            domain: Some("literature".into()),
            cover_asset_sha256,
            ..Default::default()
        },
        style_preset,
        style_overrides: vec![],
        provenance,
        assets: asset_refs,
        toc,
        chapters,
        footnotes,
        facsimile_fallbacks: vec![],
    };
    book.finalize_edition_id()?;

    Ok(IngestedCanonicalBook {
        book,
        assets: extracted_assets,
        warnings,
    })
}

fn extract_fb2_authors(title_info: &str) -> Vec<String> {
    let mut out = Vec::new();
    for author_block in extract_all_tag_inner(title_info, "author") {
        let mut parts = Vec::new();
        for tag in ["first-name", "middle-name", "last-name"] {
            if let Some(val) = extract_tag_inner(&author_block, tag) {
                let clean = strip_tags_plain(&decode_xml_entities(&val));
                if !clean.is_empty() {
                    parts.push(clean);
                }
            }
        }
        if parts.is_empty() {
            if let Some(nick) = extract_tag_inner(&author_block, "nickname") {
                let clean = strip_tags_plain(&decode_xml_entities(&nick));
                if !clean.is_empty() {
                    parts.push(clean);
                }
            }
        }
        if !parts.is_empty() {
            out.push(parts.join(" "));
        }
    }
    out
}

fn extract_fb2_binaries(
    xml: &str,
    cover_id: Option<&str>,
    warnings: &mut Vec<String>,
) -> (HashMap<String, String>, BTreeMap<String, ExtractedAsset>) {
    let mut id_to_sha = HashMap::new();
    let mut assets_by_sha: BTreeMap<String, ExtractedAsset> = BTreeMap::new();

    let lower = xml.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find("<binary") {
        let start = offset + rel;
        let next = lower.as_bytes().get(start + 7).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>')) {
            offset = start + 7;
            continue;
        }
        let Some(gt) = lower[start..].find('>') else {
            break;
        };
        let open_tag = &xml[start..start + gt + 1];
        let body_start = start + gt + 1;
        let Some(rel_close) = lower[body_start..].find("</binary>") else {
            break;
        };
        let raw_b64 = &xml[body_start..body_start + rel_close];
        offset = body_start + rel_close + 9;

        let Some(id) = extract_attr_ci(open_tag, "id") else {
            continue;
        };
        let cleaned_b64: String = raw_b64.chars().filter(|c| !c.is_whitespace()).collect();
        match base64::engine::general_purpose::STANDARD.decode(&cleaned_b64) {
            Ok(decoded) if !decoded.is_empty() => {
                let mime = extract_attr_ci(open_tag, "content-type")
                    .filter(|m| !m.trim().is_empty())
                    .unwrap_or_else(|| sniff_asset_mime(&id, &decoded));
                let kind = if cover_id == Some(id.as_str()) {
                    AssetKind::CoverImage
                } else if mime == "image/svg+xml" {
                    AssetKind::VectorDiagram
                } else {
                    AssetKind::FigureImage
                };
                let asset = build_extracted_asset(decoded, kind, mime, Some(id.clone()));
                let sha = asset.meta.sha256.clone();
                id_to_sha.insert(id, sha.clone());
                assets_by_sha.entry(sha).or_insert(asset);
            }
            Ok(_) => {}
            Err(err) => {
                warnings.push(format!("Failed to decode FB2 <binary id=\"{id}\">: {err}"));
            }
        }
    }

    (id_to_sha, assets_by_sha)
}

#[derive(Debug)]
enum XmlTok {
    Open {
        name: String,
        attrs: String,
        self_closing: bool,
    },
    Close {
        name: String,
    },
    Text(String),
}

fn tokenize_xml(fragment: &str) -> Vec<XmlTok> {
    let mut tokens = Vec::new();
    let bytes = fragment.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if fragment[i..].starts_with("<!--") {
                if let Some(end) = fragment[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                break;
            }
            let Some(rel_end) = fragment[i + 1..].find('>') else {
                break;
            };
            let raw = fragment[i + 1..i + 1 + rel_end].trim();
            i = i + 1 + rel_end + 1;
            if raw.is_empty() || raw.starts_with('!') || raw.starts_with('?') {
                continue;
            }
            if let Some(close_raw) = raw.strip_prefix('/') {
                let name = close_raw
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                tokens.push(XmlTok::Close { name });
                continue;
            }
            let self_closing = raw.ends_with('/');
            let clean = raw.trim_end_matches('/').trim();
            let (name_raw, attrs) = match clean.find(char::is_whitespace) {
                Some(ws) => (&clean[..ws], clean[ws..].trim()),
                None => (clean, ""),
            };
            tokens.push(XmlTok::Open {
                name: name_raw.to_ascii_lowercase(),
                attrs: attrs.to_owned(),
                self_closing,
            });
        } else {
            let next_lt = fragment[i..].find('<').map(|p| i + p).unwrap_or(bytes.len());
            let decoded = decode_xml_entities(&fragment[i..next_lt]);
            if !decoded.is_empty() {
                tokens.push(XmlTok::Text(decoded));
            }
            i = next_lt;
        }
    }
    tokens
}

fn parse_fb2_blocks(fragment: &str, id_to_sha: &HashMap<String, String>) -> Vec<Block> {
    let tokens = tokenize_xml(fragment);
    let mut pos = 0usize;
    parse_fb2_block_stream(&tokens, &mut pos, None, id_to_sha, 0)
}

fn parse_fb2_block_stream(
    tokens: &[XmlTok],
    pos: &mut usize,
    stop_tag: Option<&str>,
    id_to_sha: &HashMap<String, String>,
    depth: usize,
) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut skipped_stop_depth = 0usize;
    while *pos < tokens.len() {
        match &tokens[*pos] {
            XmlTok::Close { name } if stop_tag == Some(name.as_str()) => {
                if skipped_stop_depth > 0 {
                    skipped_stop_depth -= 1;
                    *pos += 1;
                    continue;
                }
                *pos += 1;
                break;
            }
            XmlTok::Open {
                name,
                attrs,
                self_closing,
            } => match name.as_str() {
                "title" => {
                    *pos += 1;
                    if !self_closing {
                        let inlines = collect_fb2_inlines(tokens, pos, "title", id_to_sha, depth);
                        if !inlines.is_empty() {
                            blocks.push(Block::Heading {
                                level: 2,
                                id: None,
                                c: inlines,
                            });
                        }
                    }
                }
                "subtitle" => {
                    *pos += 1;
                    if !self_closing {
                        let inlines =
                            collect_fb2_inlines(tokens, pos, "subtitle", id_to_sha, depth);
                        if !inlines.is_empty() {
                            blocks.push(Block::Heading {
                                level: 3,
                                id: None,
                                c: inlines,
                            });
                        }
                    }
                }
                "p" => {
                    *pos += 1;
                    if !self_closing {
                        let inlines = collect_fb2_inlines(tokens, pos, "p", id_to_sha, depth);
                        if !inlines.is_empty() {
                            if inlines.len() == 1 {
                                if let Inline::InlineImage { asset_sha256, alt } = &inlines[0] {
                                    blocks.push(Block::Figure {
                                        asset_sha256: asset_sha256.clone(),
                                        alt: alt.clone(),
                                        caption: None,
                                        width_pct: None,
                                    });
                                    continue;
                                }
                            }
                            blocks.push(Block::Paragraph {
                                c: inlines,
                                align: None,
                            });
                        }
                    }
                }
                "text-author" => {
                    *pos += 1;
                    if !self_closing {
                        let inlines =
                            collect_fb2_inlines(tokens, pos, "text-author", id_to_sha, depth);
                        if !inlines.is_empty() {
                            blocks.push(Block::Paragraph {
                                c: vec![Inline::Emphasis { c: inlines }],
                                align: Some(crate::model::TextAlign::End),
                            });
                        }
                    }
                }
                "epigraph" | "cite" => {
                    let close_name = name.clone();
                    *pos += 1;
                    if !self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if stop_tag == Some(close_name.as_str()) {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner = parse_fb2_block_stream(
                            tokens,
                            pos,
                            Some(&close_name),
                            id_to_sha,
                            depth + 1,
                        );
                        if !inner.is_empty() {
                            blocks.push(Block::BlockQuote { blocks: inner });
                        }
                    }
                }
                "poem" => {
                    *pos += 1;
                    if !self_closing {
                        let mut poem_title: Option<Vec<Inline>> = None;
                        let mut stanzas: Vec<Vec<Vec<Inline>>> = Vec::new();
                        while *pos < tokens.len() {
                            match &tokens[*pos] {
                                XmlTok::Close { name: cn } if cn == "poem" => {
                                    *pos += 1;
                                    break;
                                }
                                XmlTok::Open {
                                    name: on,
                                    self_closing: sc,
                                    ..
                                } if on == "title" => {
                                    *pos += 1;
                                    if !sc {
                                        let t = collect_fb2_inlines(
                                            tokens, pos, "title", id_to_sha, depth,
                                        );
                                        if !t.is_empty() {
                                            poem_title = Some(t);
                                        }
                                    }
                                }
                                XmlTok::Open {
                                    name: on,
                                    self_closing: sc,
                                    ..
                                } if on == "stanza" => {
                                    *pos += 1;
                                    if !sc {
                                        let mut lines = Vec::new();
                                        while *pos < tokens.len() {
                                            match &tokens[*pos] {
                                                XmlTok::Close { name: cn } if cn == "stanza" => {
                                                    *pos += 1;
                                                    break;
                                                }
                                                XmlTok::Open {
                                                    name: vn,
                                                    self_closing: vsc,
                                                    ..
                                                } if vn == "v" => {
                                                    *pos += 1;
                                                    if !vsc {
                                                        let line = collect_fb2_inlines(
                                                            tokens, pos, "v", id_to_sha, depth,
                                                        );
                                                        if !line.is_empty() {
                                                            lines.push(line);
                                                        }
                                                    }
                                                }
                                                _ => *pos += 1,
                                            }
                                        }
                                        if !lines.is_empty() {
                                            stanzas.push(lines);
                                        }
                                    }
                                }
                                XmlTok::Open {
                                    name: on,
                                    self_closing: sc,
                                    ..
                                } if on == "v" => {
                                    *pos += 1;
                                    if !sc {
                                        let line = collect_fb2_inlines(
                                            tokens, pos, "v", id_to_sha, depth,
                                        );
                                        if !line.is_empty() {
                                            stanzas.push(vec![line]);
                                        }
                                    }
                                }
                                _ => *pos += 1,
                            }
                        }
                        if !stanzas.is_empty() {
                            blocks.push(Block::Poem {
                                title: poem_title,
                                stanzas,
                            });
                        }
                    }
                }
                "table" => {
                    *pos += 1;
                    if !self_closing {
                        let mut headers = Vec::new();
                        let mut rows = Vec::new();
                        while *pos < tokens.len() {
                            match &tokens[*pos] {
                                XmlTok::Close { name: cn } if cn == "table" => {
                                    *pos += 1;
                                    break;
                                }
                                XmlTok::Open {
                                    name: on,
                                    self_closing: sc,
                                    ..
                                } if on == "tr" => {
                                    *pos += 1;
                                    if !sc {
                                        let mut cells = Vec::new();
                                        let mut is_hdr = false;
                                        while *pos < tokens.len() {
                                            match &tokens[*pos] {
                                                XmlTok::Close { name: cn } if cn == "tr" => {
                                                    *pos += 1;
                                                    break;
                                                }
                                                XmlTok::Open {
                                                    name: ct,
                                                    self_closing: csc,
                                                    ..
                                                } if ct == "th" || ct == "td" => {
                                                    if ct == "th" {
                                                        is_hdr = true;
                                                    }
                                                    let tag = ct.clone();
                                                    *pos += 1;
                                                    if !csc {
                                                        cells.push(collect_fb2_inlines(
                                                            tokens, pos, &tag, id_to_sha, depth,
                                                        ));
                                                    }
                                                }
                                                _ => *pos += 1,
                                            }
                                        }
                                        if !cells.is_empty() {
                                            if is_hdr {
                                                headers.push(cells);
                                            } else {
                                                rows.push(cells);
                                            }
                                        }
                                    }
                                }
                                _ => *pos += 1,
                            }
                        }
                        if !headers.is_empty() || !rows.is_empty() {
                            blocks.push(Block::Table {
                                caption: None,
                                headers,
                                rows,
                            });
                        }
                    }
                }
                "image" => {
                    if let Some(href) = extract_attr_ci(attrs, "l:href")
                        .or_else(|| extract_attr_ci(attrs, "xlink:href"))
                        .or_else(|| extract_attr_ci(attrs, "href"))
                    {
                        let key = href.trim().trim_start_matches('#');
                        if let Some(sha) = id_to_sha.get(key) {
                            let alt = extract_attr_ci(attrs, "alt").unwrap_or_default();
                            blocks.push(Block::Figure {
                                asset_sha256: sha.clone(),
                                alt,
                                caption: None,
                                width_pct: None,
                            });
                        }
                    }
                    *pos += 1;
                }
                "empty-line" => {
                    blocks.push(Block::ThematicBreak);
                    *pos += 1;
                }
                _ => *pos += 1,
            },
            XmlTok::Text(_) | XmlTok::Close { .. } => *pos += 1,
        }
    }
    blocks
}

fn collect_fb2_inlines(
    tokens: &[XmlTok],
    pos: &mut usize,
    stop_tag: &str,
    id_to_sha: &HashMap<String, String>,
    depth: usize,
) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut skipped_stop_depth = 0usize;
    while *pos < tokens.len() {
        match &tokens[*pos] {
            XmlTok::Close { name } if name == stop_tag => {
                if skipped_stop_depth > 0 {
                    skipped_stop_depth -= 1;
                    *pos += 1;
                    continue;
                }
                *pos += 1;
                break;
            }
            XmlTok::Text(t) => {
                let collapsed = collapse_whitespace(t);
                if !collapsed.is_empty() && !(collapsed == " " && out.is_empty()) {
                    out.push(Inline::Text { v: collapsed });
                }
                *pos += 1;
            }
            XmlTok::Open {
                name,
                attrs,
                self_closing,
            } => match name.as_str() {
                "emphasis" | "em" | "i" => {
                    let tag = name.clone();
                    *pos += 1;
                    if !self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if tag == stop_tag {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner =
                            collect_fb2_inlines(tokens, pos, &tag, id_to_sha, depth + 1);
                        if !inner.is_empty() {
                            out.push(Inline::Emphasis { c: inner });
                        }
                    }
                }
                "strong" | "b" => {
                    let tag = name.clone();
                    *pos += 1;
                    if !self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if tag == stop_tag {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner =
                            collect_fb2_inlines(tokens, pos, &tag, id_to_sha, depth + 1);
                        if !inner.is_empty() {
                            out.push(Inline::Strong { c: inner });
                        }
                    }
                }
                "code" => {
                    *pos += 1;
                    if !self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if stop_tag == "code" {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner =
                            collect_fb2_inlines(tokens, pos, "code", id_to_sha, depth + 1);
                        let mut txt = String::new();
                        crate::model::append_inlines_plain_text(&inner, &mut txt);
                        if !txt.is_empty() {
                            out.push(Inline::Code { v: txt });
                        }
                    }
                }
                "sup" => {
                    *pos += 1;
                    if !self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if stop_tag == "sup" {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner =
                            collect_fb2_inlines(tokens, pos, "sup", id_to_sha, depth + 1);
                        if !inner.is_empty() {
                            out.push(Inline::Superscript { c: inner });
                        }
                    }
                }
                "sub" => {
                    *pos += 1;
                    if !self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if stop_tag == "sub" {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner =
                            collect_fb2_inlines(tokens, pos, "sub", id_to_sha, depth + 1);
                        if !inner.is_empty() {
                            out.push(Inline::Subscript { c: inner });
                        }
                    }
                }
                "a" => {
                    let href = extract_attr_ci(attrs, "l:href")
                        .or_else(|| extract_attr_ci(attrs, "xlink:href"))
                        .or_else(|| extract_attr_ci(attrs, "href"))
                        .unwrap_or_default();
                    let link_type = extract_attr_ci(attrs, "type").unwrap_or_default();
                    *pos += 1;
                    if !*self_closing && depth >= super::MAX_AST_NESTING_DEPTH {
                        if stop_tag == "a" {
                            skipped_stop_depth += 1;
                        }
                        continue;
                    }
                    let inner = if *self_closing {
                        vec![]
                    } else {
                        collect_fb2_inlines(tokens, pos, "a", id_to_sha, depth + 1)
                    };
                    if link_type.eq_ignore_ascii_case("note") || href.starts_with('#') {
                        let fn_id = href.trim_start_matches('#').to_owned();
                        if !fn_id.is_empty() {
                            out.push(Inline::FootnoteRef { id: fn_id });
                        } else {
                            out.extend(inner);
                        }
                    } else if href.starts_with("http://") || href.starts_with("https://") {
                        if !inner.is_empty() {
                            out.push(Inline::Link { href, c: inner });
                        }
                    } else {
                        out.extend(inner);
                    }
                }
                "image" => {
                    if let Some(href) = extract_attr_ci(attrs, "l:href")
                        .or_else(|| extract_attr_ci(attrs, "xlink:href"))
                        .or_else(|| extract_attr_ci(attrs, "href"))
                    {
                        let key = href.trim().trim_start_matches('#');
                        if let Some(sha) = id_to_sha.get(key) {
                            let alt = extract_attr_ci(attrs, "alt").unwrap_or_default();
                            out.push(Inline::InlineImage {
                                asset_sha256: sha.clone(),
                                alt,
                            });
                        }
                    }
                    *pos += 1;
                }
                _ => *pos += 1,
            },
            XmlTok::Close { .. } => *pos += 1,
        }
    }

    if let Some(Inline::Text { v }) = out.first_mut() {
        *v = v.trim_start().to_owned();
    }
    if let Some(Inline::Text { v }) = out.last_mut() {
        *v = v.trim_end().to_owned();
    }
    out.retain(|inl| !matches!(inl, Inline::Text { v } if v.is_empty()));
    out
}

fn extract_all_bodies(xml: &str) -> Vec<(Option<String>, String)> {
    let mut out = Vec::new();
    let lower = xml.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find("<body") {
        let start = offset + rel;
        let next = lower.as_bytes().get(start + 5).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>')) {
            offset = start + 5;
            continue;
        }
        let Some(gt) = lower[start..].find('>') else {
            break;
        };
        let open_tag = &xml[start..start + gt + 1];
        let name_attr = extract_attr_ci(open_tag, "name");
        let content_start = start + gt + 1;
        let Some(rel_close) = lower[content_start..].find("</body>") else {
            break;
        };
        out.push((
            name_attr,
            xml[content_start..content_start + rel_close].to_owned(),
        ));
        offset = content_start + rel_close + 7;
    }
    out
}

fn split_top_level_sections(body: &str) -> Vec<(Option<String>, String)> {
    let lower = body.to_ascii_lowercase();
    let mut sections = Vec::new();
    let mut depth = 0usize;
    let mut sec_start: Option<(Option<String>, usize)> = None;
    let mut i = 0usize;

    while i < lower.len() {
        if lower[i..].starts_with("<section") {
            let next = lower.as_bytes().get(i + 8).copied();
            if matches!(next, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>')) {
                if let Some(gt) = lower[i..].find('>') {
                    let open_tag = &body[i..i + gt + 1];
                    if depth == 0 {
                        let id = extract_attr_ci(open_tag, "id");
                        sec_start = Some((id, i + gt + 1));
                    }
                    depth += 1;
                    i += gt + 1;
                    continue;
                }
            }
        } else if lower[i..].starts_with("</section>") {
            if depth > 0 {
                depth -= 1;
                if depth == 0 {
                    if let Some((id, start_pos)) = sec_start.take() {
                        sections.push((id, body[start_pos..i].to_owned()));
                    }
                }
            }
            i += 10;
            continue;
        }
        let ch = body[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    sections
}

fn extract_tag_inner(xml: &str, tag: &str) -> Option<String> {
    extract_all_tag_inner(xml, tag).into_iter().next()
}

fn extract_all_tag_inner(xml: &str, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let open = format!("<{}", tag.to_ascii_lowercase());
    let close = format!("</{}>", tag.to_ascii_lowercase());
    let lower = xml.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find(&open) {
        let start = offset + rel;
        let next = lower.as_bytes().get(start + open.len()).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>')) {
            offset = start + open.len();
            continue;
        }
        let Some(gt) = lower[start..].find('>') else {
            break;
        };
        let inner_start = start + gt + 1;
        let Some(rel_close) = lower[inner_start..].find(&close) else {
            break;
        };
        out.push(xml[inner_start..inner_start + rel_close].to_owned());
        offset = inner_start + rel_close + close.len();
    }
    out
}

fn extract_image_href(xml: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let start = lower.find("<image")?;
    let gt = lower[start..].find('>')?;
    let tag = &xml[start..start + gt + 1];
    extract_attr_ci(tag, "l:href")
        .or_else(|| extract_attr_ci(tag, "xlink:href"))
        .or_else(|| extract_attr_ci(tag, "href"))
}

fn strip_tags_plain(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    collapse_whitespace(&out).trim().to_owned()
}

fn extract_attr_ci(tag: &str, attr_name: &str) -> Option<String> {
    let lower_tag = tag.to_ascii_lowercase();
    let needle = attr_name.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower_tag[offset..].find(&needle) {
        let pos = offset + rel;
        let before_ok = pos == 0
            || lower_tag.as_bytes()[pos - 1].is_ascii_whitespace()
            || lower_tag.as_bytes()[pos - 1] == b'<';
        let after = pos + needle.len();
        let trimmed = tag[after..].trim_start();
        if before_ok && trimmed.starts_with('=') {
            let val_part = trimmed[1..].trim_start();
            if let Some(quote) = val_part.bytes().next().filter(|&b| b == b'"' || b == b'\'') {
                let inner = &val_part[1..];
                if let Some(end) = inner.find(quote as char) {
                    return Some(inner[..end].to_owned());
                }
            }
        }
        offset = after;
    }
    None
}

// ============================================================================
// Encoding Support (UTF-8, UTF-16 LE/BE, Windows-1251 Cyrillic)
// ============================================================================

fn decode_xml_document_bytes(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let head = String::from_utf8_lossy(&stripped[..stripped.len().min(256)]).to_ascii_lowercase();
    if head.contains("windows-1251") || head.contains("cp1251") {
        return decode_cp1251(stripped);
    }
    match std::str::from_utf8(stripped) {
        Ok(s) => s.to_owned(),
        Err(_) => decode_cp1251(stripped),
    }
}

#[rustfmt::skip]
const CP1251_HIGH: [char; 128] = [
    '\u{0402}', '\u{0403}', '\u{201A}', '\u{0453}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{20AC}', '\u{2030}', '\u{0409}', '\u{2039}', '\u{040A}', '\u{040C}', '\u{040B}', '\u{040F}',
    '\u{0452}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{FFFD}', '\u{2122}', '\u{0459}', '\u{203A}', '\u{045A}', '\u{045C}', '\u{045B}', '\u{045F}',
    '\u{00A0}', '\u{040E}', '\u{045E}', '\u{0408}', '\u{00A4}', '\u{0490}', '\u{00A6}', '\u{00A7}',
    '\u{0401}', '\u{00A9}', '\u{0404}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{0407}',
    '\u{00B0}', '\u{00B1}', '\u{0406}', '\u{0456}', '\u{0491}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{0451}', '\u{2116}', '\u{0454}', '\u{00BB}', '\u{0458}', '\u{0405}', '\u{0455}', '\u{0457}',
    '\u{0410}', '\u{0411}', '\u{0412}', '\u{0413}', '\u{0414}', '\u{0415}', '\u{0416}', '\u{0417}',
    '\u{0418}', '\u{0419}', '\u{041A}', '\u{041B}', '\u{041C}', '\u{041D}', '\u{041E}', '\u{041F}',
    '\u{0420}', '\u{0421}', '\u{0422}', '\u{0423}', '\u{0424}', '\u{0425}', '\u{0426}', '\u{0427}',
    '\u{0428}', '\u{0429}', '\u{042A}', '\u{042B}', '\u{042C}', '\u{042D}', '\u{042E}', '\u{042F}',
    '\u{0430}', '\u{0431}', '\u{0432}', '\u{0433}', '\u{0434}', '\u{0435}', '\u{0436}', '\u{0437}',
    '\u{0438}', '\u{0439}', '\u{043A}', '\u{043B}', '\u{043C}', '\u{043D}', '\u{043E}', '\u{043F}',
    '\u{0440}', '\u{0441}', '\u{0442}', '\u{0443}', '\u{0444}', '\u{0445}', '\u{0446}', '\u{0447}',
    '\u{0448}', '\u{0449}', '\u{044A}', '\u{044B}', '\u{044C}', '\u{044D}', '\u{044E}', '\u{044F}',
];

fn decode_cp1251(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b < 0x80 {
            out.push(b as char);
        } else {
            out.push(CP1251_HIGH[(b - 0x80) as usize]);
        }
    }
    out
}
