//! Pure-Rust EPUB 2/3 -> [`CanonicalBook`] AST + Tier 2 Asset Pool importer.
//!
//! Deconstructs messy EPUB ZIP/XHTML/CSS soup into clean semantic blocks (`Heading`,
//! `Paragraph`, `BlockQuote`, `CodeBlock`, `Table`, `List`, `Figure`, `PageBreak`),
//! extracts all images/SVGs/fonts into deduplicated SHA-256 Tier 2 [`ExtractedAsset`]
//! blobs, maps standard publisher fonts to open font tokens, and preserves print page
//! anchors (`epub:type="pagebreak"` / `role="doc-pagebreak"`).

use std::collections::{BTreeMap, HashMap};

use crate::error::CanonicalError;
use crate::ingest::{
    build_extracted_asset, collapse_whitespace, compute_source_provenance, decode_xml_entities,
    normalize_rel_path, percent_decode_path, read_zip_entry_map, resolve_rel_href,
    sniff_asset_mime,
};
use crate::model::{
    AssetKind, AssetRef, Block, BookMetadata, CanonicalBook, CanonicalChapter, ExtractedAsset,
    IngestedCanonicalBook, Inline, StylePreset, TocEntry, RBOOK_SCHEMA_VERSION,
};

/// Ingests an `.epub` byte buffer into a finalized [`CanonicalBook`] plus Tier 2 assets.
pub fn ingest_epub_bytes(
    bytes: &[u8],
    title_hint: &str,
) -> Result<IngestedCanonicalBook, CanonicalError> {
    let provenance = compute_source_provenance(bytes, "epub");
    let entries = read_zip_entry_map(bytes)?;
    let lower_entry_keys: HashMap<String, String> = entries
        .keys()
        .map(|k| (k.to_ascii_lowercase(), k.clone()))
        .collect();
    let mut warnings = Vec::new();

    // 1. Locate OPF package document
    let opf_path = lookup_zip_entry(&entries, &lower_entry_keys, "META-INF/container.xml")
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|xml| extract_xml_attr(xml, "rootfile", "full-path"))
        .map(|p| normalize_rel_path(&percent_decode_path(&decode_xml_entities(&p))))
        .or_else(|| {
            entries
                .keys()
                .find(|k| k.to_ascii_lowercase().ends_with(".opf"))
                .cloned()
        })
        .ok_or_else(|| CanonicalError::Ingest("could not locate OPF package in EPUB".into()))?;

    let opf_xml = lookup_zip_entry(&entries, &lower_entry_keys, &opf_path)
        .and_then(|b| std::str::from_utf8(b).ok())
        .ok_or_else(|| CanonicalError::Ingest(format!("OPF '{opf_path}' missing or non-UTF-8")))?;

    // 2. Parse Dublin Core metadata + EPUB 2 cover `<meta name="cover" content="id"/>`
    let title = extract_xml_tag_text(opf_xml, "dc:title")
        .or_else(|| extract_xml_tag_text(opf_xml, "title"))
        .map(|s| decode_xml_entities(s.trim()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| title_hint.to_owned());
    let authors = extract_all_xml_tag_text(opf_xml, "dc:creator")
        .into_iter()
        .map(|s| decode_xml_entities(s.trim()))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let language = extract_xml_tag_text(opf_xml, "dc:language")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let publisher = extract_xml_tag_text(opf_xml, "dc:publisher")
        .map(|s| decode_xml_entities(s.trim()))
        .filter(|s| !s.is_empty());
    let year = extract_xml_tag_text(opf_xml, "dc:date").and_then(|d| {
        d.chars()
            .take(4)
            .collect::<String>()
            .parse::<i64>()
            .ok()
            .filter(|y| (1400..=2100).contains(y))
    });
    let subjects = extract_all_xml_tag_text(opf_xml, "dc:subject")
        .into_iter()
        .map(|s| decode_xml_entities(s.trim()))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let epub2_cover_id = extract_epub2_cover_id(opf_xml);

    // 3. Parse OPF manifest items & extract Tier 2 media/font assets (deduplicated by SHA-256)
    let manifest_items = parse_opf_manifest(opf_xml, &opf_path);
    let mut asset_by_path: HashMap<String, String> = HashMap::new();
    let mut extracted_assets_map: BTreeMap<String, ExtractedAsset> = BTreeMap::new();
    let mut cover_asset_sha256: Option<String> = None;

    for item in manifest_items.values() {
        let mime_low = item.media_type.to_ascii_lowercase();
        let path_low = item.full_path.to_ascii_lowercase();
        let is_image = mime_low.starts_with("image/");
        let is_font = mime_low.starts_with("font/")
            || mime_low.contains("opentype")
            || mime_low.contains("truetype")
            || mime_low.contains("font-woff")
            || path_low.ends_with(".ttf")
            || path_low.ends_with(".otf")
            || path_low.ends_with(".woff")
            || path_low.ends_with(".woff2");

        if !is_image && !is_font {
            continue;
        }
        let Some(raw) = lookup_zip_entry(&entries, &lower_entry_keys, &item.full_path) else {
            continue;
        };
        let is_cover = item.properties.contains("cover-image")
            || epub2_cover_id.as_deref() == Some(item.id.as_str())
            || item.id.to_ascii_lowercase().contains("cover");
        let kind = if is_font {
            AssetKind::FontSubset
        } else if mime_low == "image/svg+xml" || path_low.ends_with(".svg") {
            AssetKind::VectorDiagram
        } else if is_cover {
            AssetKind::CoverImage
        } else {
            AssetKind::FigureImage
        };
        let mime = if !mime_low.is_empty() {
            mime_low
        } else {
            sniff_asset_mime(&item.full_path, raw)
        };
        let orig_name = item
            .full_path
            .rsplit('/')
            .next()
            .map(ToOwned::to_owned);
        let asset = build_extracted_asset(raw.clone(), kind, mime, orig_name);
        let sha = asset.meta.sha256.clone();
        if is_cover && (cover_asset_sha256.is_none() || epub2_cover_id.as_deref() == Some(item.id.as_str()) || item.properties.contains("cover-image")) {
            cover_asset_sha256 = Some(sha.clone());
        }
        asset_by_path.insert(item.full_path.clone(), sha.clone());
        asset_by_path.insert(path_low, sha.clone());
        // If a standard font token was detected, record the AssetRef without keeping megabytes of redundant font bytes
        if asset.meta.font_family_token.is_some() {
            let mut token_only = asset;
            token_only.bytes.clear();
            extracted_assets_map.entry(sha).or_insert(token_only);
        } else {
            extracted_assets_map.entry(sha).or_insert(asset);
        }
    }

    // 4. Parse OPF spine into ordered CanonicalChapters
    let spine_ids = parse_opf_spine(opf_xml);
    let mut chapters: Vec<CanonicalChapter> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut footnotes: BTreeMap<String, Vec<Block>> = BTreeMap::new();

    for (idx, idref) in spine_ids.iter().enumerate() {
        let Some(item) = manifest_items.get(idref) else {
            continue;
        };
        let Some(raw_html) = lookup_zip_entry(&entries, &lower_entry_keys, &item.full_path) else {
            warnings.push(format!("Missing EPUB spine item '{}'", item.full_path));
            continue;
        };
        let html = String::from_utf8_lossy(raw_html);
        let (blocks, ch_footnotes, extracted_title) =
            parse_xhtml_to_blocks(&html, &item.full_path, &asset_by_path);
        footnotes.extend(ch_footnotes);

        if blocks.is_empty() {
            continue;
        }
        let ch_title = extracted_title.unwrap_or_else(|| format!("Chapter {}", chapters.len() + 1));
        toc.push(TocEntry {
            title: ch_title.clone(),
            level: 1,
            chapter_index: chapters.len() as u32,
            block_index: Some(0),
        });
        chapters.push(CanonicalChapter {
            id: if item.id.is_empty() {
                format!("ch-{}", idx + 1)
            } else {
                item.id.clone()
            },
            title: ch_title,
            blocks,
        });
    }

    if chapters.is_empty() {
        return Err(CanonicalError::Ingest(
            "EPUB contained zero readable content chapters".into(),
        ));
    }

    let asset_refs: Vec<AssetRef> = extracted_assets_map.values().map(|a| a.meta.clone()).collect();
    let extracted_assets: Vec<ExtractedAsset> = extracted_assets_map
        .into_values()
        .filter(|a| !a.bytes.is_empty())
        .collect();

    let work_id = provenance
        .source_sha256
        .as_ref()
        .map(|s| format!("sha256:{s}"))
        .unwrap_or_else(|| "work:epub".into());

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
            subjects,
            domain: Some("prose".into()),
            cover_asset_sha256,
            ..Default::default()
        },
        style_preset: StylePreset::TradeNovel,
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

struct OpfManifestItem {
    id: String,
    full_path: String,
    media_type: String,
    properties: String,
}

fn lookup_zip_entry<'a>(
    entries: &'a HashMap<String, Vec<u8>>,
    lower_keys: &HashMap<String, String>,
    path: &str,
) -> Option<&'a Vec<u8>> {
    if let Some(v) = entries.get(path) {
        return Some(v);
    }
    let decoded = normalize_rel_path(&percent_decode_path(path));
    if let Some(v) = entries.get(&decoded) {
        return Some(v);
    }
    let key = lower_keys.get(&decoded.to_ascii_lowercase())?;
    entries.get(key)
}

fn resolve_asset_sha<'a>(
    asset_by_path: &'a HashMap<String, String>,
    base_path: &str,
    src: &str,
) -> Option<&'a String> {
    let decoded = percent_decode_path(&decode_xml_entities(src));
    let resolved = resolve_rel_href(base_path, &decoded);
    asset_by_path
        .get(&resolved)
        .or_else(|| asset_by_path.get(&resolved.to_ascii_lowercase()))
}

fn extract_epub2_cover_id(opf_xml: &str) -> Option<String> {
    let mut rest = opf_xml;
    while let Some(pos) = find_tag_start(rest, "meta") {
        rest = &rest[pos..];
        let Some(end) = rest.find('>') else {
            break;
        };
        let tag = &rest[..=end];
        rest = &rest[end + 1..];
        if let (Some(name), Some(content)) = (extract_attr(tag, "name"), extract_attr(tag, "content"))
        {
            if name.eq_ignore_ascii_case("cover") && !content.trim().is_empty() {
                return Some(decode_xml_entities(content.trim()));
            }
        }
    }
    None
}

fn parse_opf_manifest(opf_xml: &str, opf_path: &str) -> HashMap<String, OpfManifestItem> {
    let mut map = HashMap::new();
    let mut rest = opf_xml;
    while let Some(pos) = find_tag_start(rest, "item") {
        rest = &rest[pos..];
        let Some(end) = rest.find('>') else {
            break;
        };
        let tag = &rest[..=end];
        rest = &rest[end + 1..];
        if let (Some(id), Some(href)) = (extract_attr(tag, "id"), extract_attr(tag, "href")) {
            let decoded_href = percent_decode_path(&decode_xml_entities(&href));
            let full_path = resolve_rel_href(opf_path, &decoded_href);
            let media_type = extract_attr(tag, "media-type").unwrap_or_default();
            let properties = extract_attr(tag, "properties").unwrap_or_default();
            map.insert(
                id.clone(),
                OpfManifestItem {
                    id,
                    full_path,
                    media_type,
                    properties,
                },
            );
        }
    }
    map
}

fn parse_opf_spine(opf_xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = opf_xml;
    while let Some(pos) = find_tag_start(rest, "itemref") {
        rest = &rest[pos..];
        let Some(end) = rest.find('>') else {
            break;
        };
        let tag = &rest[..=end];
        rest = &rest[end + 1..];
        if let Some(idref) = extract_attr(tag, "idref") {
            out.push(idref);
        }
    }
    out
}

#[derive(Debug)]
enum HtmlTok {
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

fn tokenize_html(html: &str) -> Vec<HtmlTok> {
    // Isolate `<body>...</body>` when present so `<head>/<style>/<script>` never leak into prose
    let body = extract_body_inner(html);
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let bytes = body.as_bytes();
    let mut skip_tag: Option<(String, usize)> = None;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Skip HTML comments
            if body[i..].starts_with("<!--") {
                if let Some(end) = body[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                break;
            }
            // Preserve XML `<![CDATA[...]]>` text chunks verbatim
            if body[i..].starts_with("<![CDATA[") {
                let cdata_start = i + 9;
                if let Some(end) = body[cdata_start..].find("]]>") {
                    if skip_tag.is_none() {
                        let txt = &body[cdata_start..cdata_start + end];
                        if !txt.is_empty() {
                            tokens.push(HtmlTok::Text(txt.to_owned()));
                        }
                    }
                    i = cdata_start + end + 3;
                    continue;
                }
                break;
            }
            let Some(rel_end) = body[i + 1..].find('>') else {
                break;
            };
            let raw_tag = body[i + 1..i + 1 + rel_end].trim();
            i = i + 1 + rel_end + 1;

            if raw_tag.is_empty() || raw_tag.starts_with('!') || raw_tag.starts_with('?') {
                continue;
            }
            if let Some(close_name_raw) = raw_tag.strip_prefix('/') {
                let name = close_name_raw
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if let Some((ref skipping, ref mut depth)) = skip_tag {
                    if skipping == &name {
                        *depth = depth.saturating_sub(1);
                        if *depth == 0 {
                            skip_tag = None;
                        }
                    }
                    continue;
                }
                tokens.push(HtmlTok::Close { name });
                continue;
            }

            let self_closing = raw_tag.ends_with('/');
            let clean_tag = raw_tag.trim_end_matches('/').trim();
            let (name_raw, attrs) = match clean_tag.find(char::is_whitespace) {
                Some(ws) => (&clean_tag[..ws], clean_tag[ws..].trim()),
                None => (clean_tag, ""),
            };
            let name = name_raw.to_ascii_lowercase();
            if let Some((ref skipping, ref mut depth)) = skip_tag {
                if !self_closing && skipping == &name {
                    *depth += 1;
                }
                continue;
            }
            if matches!(name.as_str(), "script" | "style" | "head" | "nav" | "noscript") {
                if !self_closing {
                    skip_tag = Some((name, 1));
                }
                continue;
            }
            tokens.push(HtmlTok::Open {
                name,
                attrs: attrs.to_owned(),
                self_closing,
            });
        } else {
            let next_lt = body[i..].find('<').map(|p| i + p).unwrap_or(bytes.len());
            if skip_tag.is_none() {
                let raw_txt = &body[i..next_lt];
                let decoded = decode_xml_entities(raw_txt);
                if !decoded.is_empty() {
                    tokens.push(HtmlTok::Text(decoded));
                }
            }
            i = next_lt;
        }
    }
    tokens
}

fn parse_xhtml_to_blocks(
    html: &str,
    base_path: &str,
    asset_by_path: &HashMap<String, String>,
) -> (Vec<Block>, BTreeMap<String, Vec<Block>>, Option<String>) {
    let tokens = tokenize_html(html);
    let mut footnotes: BTreeMap<String, Vec<Block>> = BTreeMap::new();
    let mut first_heading: Option<String> = None;
    let mut pos = 0usize;
    let blocks = parse_block_tokens(
        &tokens,
        &mut pos,
        None,
        base_path,
        asset_by_path,
        &mut footnotes,
        &mut first_heading,
        0,
    );
    (blocks, footnotes, first_heading)
}

#[allow(clippy::too_many_arguments)]
fn parse_block_tokens(
    tokens: &[HtmlTok],
    pos: &mut usize,
    stop_tag: Option<&str>,
    base_path: &str,
    asset_by_path: &HashMap<String, String>,
    footnotes: &mut BTreeMap<String, Vec<Block>>,
    first_heading: &mut Option<String>,
    depth: usize,
) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut skipped_stop_depth = 0usize;

    while *pos < tokens.len() {
        match &tokens[*pos] {
            HtmlTok::Close { name } => {
                if stop_tag == Some(name.as_str()) {
                    if skipped_stop_depth > 0 {
                        skipped_stop_depth -= 1;
                        *pos += 1;
                        continue;
                    }
                    *pos += 1;
                    break;
                }
                *pos += 1;
            }
            HtmlTok::Open {
                name,
                attrs,
                self_closing,
            } => {
                // EPUB 3 print pagebreak marker: `<span epub:type="pagebreak" title="42"/>`
                if is_pagebreak_attr(attrs) {
                    let label = extract_attr(attrs, "title")
                        .or_else(|| extract_attr(attrs, "aria-label"))
                        .unwrap_or_default();
                    let mut inner_text = String::new();
                    if !*self_closing {
                        *pos += 1;
                        while *pos < tokens.len() {
                            match &tokens[*pos] {
                                HtmlTok::Close { name: cn } if cn == name => {
                                    *pos += 1;
                                    break;
                                }
                                HtmlTok::Text(t) => {
                                    inner_text.push_str(t);
                                    *pos += 1;
                                }
                                _ => *pos += 1,
                            }
                        }
                    } else {
                        *pos += 1;
                    }
                    let final_label = if !label.trim().is_empty() {
                        label.trim().to_owned()
                    } else if !inner_text.trim().is_empty() {
                        inner_text.trim().to_owned()
                    } else {
                        "page".into()
                    };
                    let fac_page = final_label.parse::<u32>().ok();
                    blocks.push(Block::PageBreak {
                        print_label: final_label,
                        facsimile_page: fac_page,
                        ocr_confidence: Some(100),
                    });
                    continue;
                }

                // EPUB 3 footnote `<aside epub:type="footnote" id="fn1">...</aside>`
                let attrs_low = attrs.to_ascii_lowercase();
                if name == "aside"
                    && (attrs_low.contains("footnote")
                        || attrs_low.contains("endnote")
                        || attrs_low.contains("rearnote"))
                {
                    if *self_closing {
                        *pos += 1;
                        continue;
                    }
                    if depth >= super::MAX_AST_NESTING_DEPTH {
                        if stop_tag == Some(name.as_str()) {
                            skipped_stop_depth += 1;
                        }
                        *pos += 1;
                        continue;
                    }
                    let fn_id = extract_attr(attrs, "id")
                        .unwrap_or_else(|| format!("fn{}", footnotes.len() + 1));
                    *pos += 1;
                    let mut ignored_heading = None;
                    let fn_blocks = parse_block_tokens(
                        tokens,
                        pos,
                        Some("aside"),
                        base_path,
                        asset_by_path,
                        footnotes,
                        &mut ignored_heading,
                        depth + 1,
                    );
                    if !fn_blocks.is_empty() {
                        footnotes.insert(fn_id, fn_blocks);
                    }
                    continue;
                }

                match name.as_str() {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        if *self_closing {
                            *pos += 1;
                            continue;
                        }
                        let level = name.as_bytes()[1].saturating_sub(b'0').clamp(1, 6);
                        let id = extract_attr(attrs, "id");
                        let tag_name = name.clone();
                        *pos += 1;
                        let inlines = collect_inlines_until(
                            tokens,
                            pos,
                            &tag_name,
                            base_path,
                            asset_by_path,
                            depth,
                        );
                        if !inlines.is_empty() {
                            if first_heading.is_none() {
                                let mut txt = String::new();
                                crate::model::append_inlines_plain_text(&inlines, &mut txt);
                                let clean = txt.trim();
                                if !clean.is_empty() {
                                    *first_heading = Some(clean.to_owned());
                                }
                            }
                            blocks.push(Block::Heading {
                                level,
                                id,
                                c: inlines,
                            });
                        }
                    }
                    "p" => {
                        if *self_closing {
                            *pos += 1;
                            continue;
                        }
                        *pos += 1;
                        let inlines = collect_inlines_until(
                            tokens,
                            pos,
                            "p",
                            base_path,
                            asset_by_path,
                            depth,
                        );
                        if !inlines.is_empty() {
                            // Promote single-image paragraph into a semantic Figure block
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
                    "blockquote" => {
                        if *self_closing {
                            *pos += 1;
                            continue;
                        }
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if stop_tag == Some(name.as_str()) {
                                skipped_stop_depth += 1;
                            }
                            *pos += 1;
                            continue;
                        }
                        *pos += 1;
                        let mut ignored_heading = None;
                        let inner_blocks = parse_block_tokens(
                            tokens,
                            pos,
                            Some("blockquote"),
                            base_path,
                            asset_by_path,
                            footnotes,
                            &mut ignored_heading,
                            depth + 1,
                        );
                        if !inner_blocks.is_empty() {
                            blocks.push(Block::BlockQuote {
                                blocks: inner_blocks,
                            });
                        }
                    }
                    "figure" => {
                        if *self_closing {
                            *pos += 1;
                            continue;
                        }
                        *pos += 1;
                        let mut fig_sha: Option<(String, String)> = None;
                        let mut fig_caption: Option<Vec<Inline>> = None;
                        while *pos < tokens.len() {
                            match &tokens[*pos] {
                                HtmlTok::Close { name: cn } if cn == "figure" => {
                                    *pos += 1;
                                    break;
                                }
                                HtmlTok::Open {
                                    name: fn_tag,
                                    self_closing: fn_sc,
                                    ..
                                } if fn_tag == "figcaption" => {
                                    *pos += 1;
                                    if !*fn_sc {
                                        let cap = collect_inlines_until(
                                            tokens,
                                            pos,
                                            "figcaption",
                                            base_path,
                                            asset_by_path,
                                            depth,
                                        );
                                        if !cap.is_empty() {
                                            fig_caption = Some(cap);
                                        }
                                    }
                                }
                                HtmlTok::Open {
                                    name: im_tag,
                                    attrs: im_attrs,
                                    ..
                                } if im_tag == "img" || im_tag == "image" => {
                                    if let Some(src) = extract_attr(im_attrs, "src")
                                        .or_else(|| extract_attr(im_attrs, "xlink:href"))
                                        .or_else(|| extract_attr(im_attrs, "href"))
                                    {
                                        if let Some(sha) = resolve_asset_sha(asset_by_path, base_path, &src) {
                                            let alt = extract_attr(im_attrs, "alt")
                                                .map(|a| decode_xml_entities(&a))
                                                .unwrap_or_default();
                                            fig_sha = Some((sha.clone(), alt));
                                        }
                                    }
                                    *pos += 1;
                                }
                                _ => *pos += 1,
                            }
                        }
                        if let Some((asset_sha256, alt)) = fig_sha {
                            blocks.push(Block::Figure {
                                asset_sha256,
                                alt,
                                caption: fig_caption,
                                width_pct: None,
                            });
                        } else if let Some(cap) = fig_caption {
                            blocks.push(Block::Paragraph { c: cap, align: None });
                        }
                    }
                    "pre" => {
                        if *self_closing {
                            *pos += 1;
                            continue;
                        }
                        *pos += 1;
                        let mut code = String::new();
                        while *pos < tokens.len() {
                            match &tokens[*pos] {
                                HtmlTok::Close { name: cn } if cn == "pre" => {
                                    *pos += 1;
                                    break;
                                }
                                HtmlTok::Text(t) => {
                                    code.push_str(t);
                                    *pos += 1;
                                }
                                _ => *pos += 1,
                            }
                        }
                        if !code.trim().is_empty() {
                            blocks.push(Block::CodeBlock {
                                language: None,
                                code: code.trim_end().to_owned(),
                            });
                        }
                    }
                    "ul" | "ol" => {
                        if *self_closing {
                            *pos += 1;
                            continue;
                        }
                        let ordered = name == "ol";
                        let list_tag = name.clone();
                        *pos += 1;
                        let mut items: Vec<Vec<Block>> = Vec::new();
                        while *pos < tokens.len() {
                            match &tokens[*pos] {
                                HtmlTok::Close { name: cn } if cn == &list_tag => {
                                    *pos += 1;
                                    break;
                                }
                                HtmlTok::Open {
                                    name: on,
                                    self_closing: li_sc,
                                    ..
                                } if on == "li" => {
                                    *pos += 1;
                                    if *li_sc {
                                        continue;
                                    }
                                    let li_inlines = collect_inlines_until(
                                        tokens,
                                        pos,
                                        "li",
                                        base_path,
                                        asset_by_path,
                                        depth,
                                    );
                                    if !li_inlines.is_empty() {
                                        items.push(vec![Block::Paragraph {
                                            c: li_inlines,
                                            align: None,
                                        }]);
                                    }
                                }
                                _ => *pos += 1,
                            }
                        }
                        if !items.is_empty() {
                            blocks.push(Block::List {
                                ordered,
                                start: 1,
                                items,
                            });
                        }
                    }
                    "table" => {
                        if *self_closing {
                            *pos += 1;
                            continue;
                        }
                        *pos += 1;
                        let mut headers: Vec<Vec<Vec<Inline>>> = Vec::new();
                        let mut rows: Vec<Vec<Vec<Inline>>> = Vec::new();
                        while *pos < tokens.len() {
                            match &tokens[*pos] {
                                HtmlTok::Close { name: cn } if cn == "table" => {
                                    *pos += 1;
                                    break;
                                }
                                HtmlTok::Open {
                                    name: on,
                                    self_closing: tr_sc,
                                    ..
                                } if on == "tr" => {
                                    *pos += 1;
                                    if *tr_sc {
                                        continue;
                                    }
                                    let mut cells = Vec::new();
                                    let mut is_header_row = false;
                                    while *pos < tokens.len() {
                                        match &tokens[*pos] {
                                            HtmlTok::Close { name: cn } if cn == "tr" => {
                                                *pos += 1;
                                                break;
                                            }
                                            HtmlTok::Open {
                                                name: cell_tag,
                                                self_closing: cell_sc,
                                                ..
                                            } if cell_tag == "th" || cell_tag == "td" => {
                                                if cell_tag == "th" {
                                                    is_header_row = true;
                                                }
                                                let ct = cell_tag.clone();
                                                *pos += 1;
                                                if *cell_sc {
                                                    cells.push(vec![]);
                                                    continue;
                                                }
                                                let cell_inlines = collect_inlines_until(
                                                    tokens,
                                                    pos,
                                                    &ct,
                                                    base_path,
                                                    asset_by_path,
                                                    depth,
                                                );
                                                cells.push(cell_inlines);
                                            }
                                            _ => *pos += 1,
                                        }
                                    }
                                    if !cells.is_empty() {
                                        if is_header_row {
                                            headers.push(cells);
                                        } else {
                                            rows.push(cells);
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
                    "img" | "image" => {
                        if let Some(src) = extract_attr(attrs, "src")
                            .or_else(|| extract_attr(attrs, "xlink:href"))
                            .or_else(|| extract_attr(attrs, "href"))
                        {
                            if let Some(sha) = resolve_asset_sha(asset_by_path, base_path, &src) {
                                let alt = extract_attr(attrs, "alt")
                                    .map(|a| decode_xml_entities(&a))
                                    .unwrap_or_default();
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
                    "hr" => {
                        blocks.push(Block::ThematicBreak);
                        *pos += 1;
                    }
                    "aside" | "figcaption" if *self_closing => *pos += 1,
                    _ => *pos += 1,
                }
            }
            HtmlTok::Text(t) => {
                let clean = collapse_whitespace(t);
                let trimmed = clean.trim();
                if !trimmed.is_empty() {
                    blocks.push(Block::Paragraph {
                        c: vec![Inline::Text {
                            v: trimmed.to_owned(),
                        }],
                        align: None,
                    });
                }
                *pos += 1;
            }
        }
    }

    blocks
}

fn collect_inlines_until(
    tokens: &[HtmlTok],
    pos: &mut usize,
    stop_tag: &str,
    base_path: &str,
    asset_by_path: &HashMap<String, String>,
    depth: usize,
) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut skipped_stop_depth = 0usize;
    while *pos < tokens.len() {
        match &tokens[*pos] {
            HtmlTok::Close { name } if name == stop_tag => {
                if skipped_stop_depth > 0 {
                    skipped_stop_depth -= 1;
                    *pos += 1;
                    continue;
                }
                *pos += 1;
                break;
            }
            HtmlTok::Text(t) => {
                let collapsed = collapse_whitespace(t);
                if !collapsed.is_empty() && !(collapsed == " " && out.is_empty()) {
                    out.push(Inline::Text { v: collapsed });
                }
                *pos += 1;
            }
            HtmlTok::Open {
                name,
                attrs,
                self_closing,
            } => match name.as_str() {
                "em" | "i" => {
                    let tag = name.clone();
                    *pos += 1;
                    if !*self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if tag == stop_tag {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner = collect_inlines_until(
                            tokens,
                            pos,
                            &tag,
                            base_path,
                            asset_by_path,
                            depth + 1,
                        );
                        if !inner.is_empty() {
                            out.push(Inline::Emphasis { c: inner });
                        }
                    }
                }
                "strong" | "b" => {
                    let tag = name.clone();
                    *pos += 1;
                    if !*self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if tag == stop_tag {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner = collect_inlines_until(
                            tokens,
                            pos,
                            &tag,
                            base_path,
                            asset_by_path,
                            depth + 1,
                        );
                        if !inner.is_empty() {
                            out.push(Inline::Strong { c: inner });
                        }
                    }
                }
                "code" | "tt" => {
                    let tag = name.clone();
                    *pos += 1;
                    if !*self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if tag == stop_tag {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner = collect_inlines_until(
                            tokens,
                            pos,
                            &tag,
                            base_path,
                            asset_by_path,
                            depth + 1,
                        );
                        let mut txt = String::new();
                        crate::model::append_inlines_plain_text(&inner, &mut txt);
                        if !txt.is_empty() {
                            out.push(Inline::Code { v: txt });
                        }
                    }
                }
                "sup" => {
                    *pos += 1;
                    if !*self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if stop_tag == "sup" {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner = collect_inlines_until(
                            tokens,
                            pos,
                            "sup",
                            base_path,
                            asset_by_path,
                            depth + 1,
                        );
                        if !inner.is_empty() {
                            out.push(Inline::Superscript { c: inner });
                        }
                    }
                }
                "sub" => {
                    *pos += 1;
                    if !*self_closing {
                        if depth >= super::MAX_AST_NESTING_DEPTH {
                            if stop_tag == "sub" {
                                skipped_stop_depth += 1;
                            }
                            continue;
                        }
                        let inner = collect_inlines_until(
                            tokens,
                            pos,
                            "sub",
                            base_path,
                            asset_by_path,
                            depth + 1,
                        );
                        if !inner.is_empty() {
                            out.push(Inline::Subscript { c: inner });
                        }
                    }
                }
                "a" => {
                    let href = extract_attr(attrs, "href").unwrap_or_default();
                    let is_noteref = attrs.to_ascii_lowercase().contains("noteref");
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
                        collect_inlines_until(
                            tokens,
                            pos,
                            "a",
                            base_path,
                            asset_by_path,
                            depth + 1,
                        )
                    };
                    if is_noteref {
                        let fn_id = href
                            .rsplit('#')
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("1")
                            .to_owned();
                        out.push(Inline::FootnoteRef { id: fn_id });
                    } else if !inner.is_empty() {
                        if href.starts_with("http://") || href.starts_with("https://") {
                            out.push(Inline::Link { href, c: inner });
                        } else {
                            out.extend(inner);
                        }
                    }
                }
                "img" | "image" => {
                    if let Some(src) = extract_attr(attrs, "src")
                        .or_else(|| extract_attr(attrs, "xlink:href"))
                        .or_else(|| extract_attr(attrs, "href"))
                    {
                        if let Some(sha) = resolve_asset_sha(asset_by_path, base_path, &src) {
                            let alt = extract_attr(attrs, "alt")
                                .map(|a| decode_xml_entities(&a))
                                .unwrap_or_default();
                            out.push(Inline::InlineImage {
                                asset_sha256: sha.clone(),
                                alt,
                            });
                        }
                    }
                    *pos += 1;
                }
                "br" => {
                    out.push(Inline::SoftBreak);
                    *pos += 1;
                }
                _ => *pos += 1,
            },
            HtmlTok::Close { .. } => *pos += 1,
        }
    }
    trim_edge_whitespace(out)
}

fn trim_edge_whitespace(mut inlines: Vec<Inline>) -> Vec<Inline> {
    if let Some(Inline::Text { v }) = inlines.first_mut() {
        let trimmed = v.trim_start().to_owned();
        *v = trimmed;
    }
    if let Some(Inline::Text { v }) = inlines.last_mut() {
        let trimmed = v.trim_end().to_owned();
        *v = trimmed;
    }
    inlines.retain(|inl| !matches!(inl, Inline::Text { v } if v.is_empty()));
    inlines
}

fn is_pagebreak_attr(attrs: &str) -> bool {
    let low = attrs.to_ascii_lowercase();
    low.contains("pagebreak") || low.contains("doc-pagebreak")
}

fn extract_body_inner(html: &str) -> &str {
    let lower = html.to_ascii_lowercase();
    if let Some(body_pos) = lower.find("<body") {
        if let Some(open_end) = lower[body_pos..].find('>') {
            let start = body_pos + open_end + 1;
            let end = lower[start..]
                .rfind("</body>")
                .map(|p| start + p)
                .unwrap_or(html.len());
            return &html[start..end];
        }
    }
    html
}

fn find_tag_start(haystack: &str, tag: &str) -> Option<usize> {
    let needle = format!("<{tag}");
    let lower = haystack.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find(&needle) {
        let idx = offset + rel;
        let next_byte = lower.as_bytes().get(idx + needle.len()).copied();
        if matches!(next_byte, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')) {
            return Some(idx);
        }
        offset = idx + needle.len();
    }
    None
}

fn extract_xml_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let start = find_tag_start(xml, tag)?;
    let end = xml[start..].find('>')?;
    extract_attr(&xml[start..start + end + 1], attr)
}

fn extract_attr(tag: &str, attr: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let target = attr.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(rel) = lower[i..].find(&target) {
            let pos = i + rel;
            let before_ok = pos == 0 || bytes[pos - 1].is_ascii_whitespace();
            let after_pos = pos + target.len();
            if before_ok && after_pos < bytes.len() {
                let mut eq_pos = after_pos;
                while eq_pos < bytes.len() && bytes[eq_pos].is_ascii_whitespace() {
                    eq_pos += 1;
                }
                if bytes.get(eq_pos) == Some(&b'=') {
                    let mut val_pos = eq_pos + 1;
                    while val_pos < bytes.len() && bytes[val_pos].is_ascii_whitespace() {
                        val_pos += 1;
                    }
                    if let Some(&quote @ (b'"' | b'\'')) = bytes.get(val_pos) {
                        let start = val_pos + 1;
                        if let Some(rel_end) = tag[start..].find(quote as char) {
                            return Some(tag[start..start + rel_end].to_owned());
                        }
                    }
                }
            }
            i = after_pos;
        } else {
            break;
        }
    }
    None
}

fn extract_xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    extract_all_xml_tag_text(xml, tag).into_iter().next()
}

fn extract_all_xml_tag_text(xml: &str, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let open_prefix = format!("<{}", tag.to_ascii_lowercase());
    let close_tag = format!("</{}>", tag.to_ascii_lowercase());
    let lower = xml.to_ascii_lowercase();
    let mut offset = 0usize;

    while let Some(rel) = lower[offset..].find(&open_prefix) {
        let start = offset + rel;
        let next = lower.as_bytes().get(start + open_prefix.len()).copied();
        if !matches!(next, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            offset = start + open_prefix.len();
            continue;
        }
        let Some(gt) = lower[start..].find('>') else {
            break;
        };
        let content_start = start + gt + 1;
        let Some(rel_close) = lower[content_start..].find(&close_tag) else {
            break;
        };
        let raw = &xml[content_start..content_start + rel_close];
        out.push(raw.to_owned());
        offset = content_start + rel_close + close_tag.len();
    }
    out
}
