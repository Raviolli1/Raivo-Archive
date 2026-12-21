//! Pluggable external VLM-OCR -> [`CanonicalBook`] AST importer.
//!
//! Keeps Raivo Archive 100% pure Rust with zero Python/GPU runtime dependencies while
//! accepting structured OCR outputs from modern layout-aware Vision-Language Models:
//! - **olmOCR** JSON / JSONL (`text`, `attributes.pdf_page_numbers`, `metadata`)
//! - **MinerU** `content_list.json` arrays (`type`: `text`/`equation`/`table`/`code`/`image`, `page_idx`, `score`)
//! - **Docling / Marker / Raivo generic JSON** (`pages[]` with `markdown`/`text`/`blocks`, `confidence`)
//! - **Page-delimited Markdown** (`<!-- page: N confidence: X -->`)
//!
//! Every page scoring strictly below `min_confidence` (default `85`) automatically emits a
//! Tier 3 [`FacsimilePageRef`] anchor so readers can one-click peek at the original page scan.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::CanonicalError;
use crate::ingest::compute_source_provenance;
use crate::ingest::text::{parse_inline_markdown, parse_markdown_blocks, split_blocks_into_chapters};
use crate::model::{
    AssetKind, AssetRef, Block, BookMetadata, CanonicalBook, FacsimilePageRef,
    IngestedCanonicalBook, MathSyntax, StylePreset, RBOOK_SCHEMA_VERSION,
};

struct NormalizedOcrPage {
    page_number: u32,
    print_label: String,
    confidence: u8,
    reason: Option<String>,
    facsimile_asset_sha256: Option<String>,
    blocks: Vec<Block>,
    footnotes: BTreeMap<String, Vec<Block>>,
}

struct NormalizedOcrDoc {
    engine: String,
    title: Option<String>,
    authors: Vec<String>,
    language: Option<String>,
    year: Option<i64>,
    domain: Option<String>,
    source_sha256: Option<String>,
    source_md5: Option<String>,
    source_byte_len: Option<u64>,
    tier3_facsimile_infohash: Option<String>,
    cover_asset_sha256: Option<String>,
    assets: Vec<AssetRef>,
    pages: Vec<NormalizedOcrPage>,
}

/// Ingests an external VLM-OCR output buffer (JSON, JSONL, or page-delimited Markdown)
/// into a finalized [`CanonicalBook`] with automatic Tier 3 [`FacsimilePageRef`] links
/// for every page below `min_confidence` (`0..=100`).
pub fn ingest_vlm_ocr_bytes(
    bytes: &[u8],
    title_hint: &str,
    min_confidence: u8,
) -> Result<IngestedCanonicalBook, CanonicalError> {
    let mut provenance = compute_source_provenance(bytes, "vlm_ocr");
    let raw = String::from_utf8_lossy(bytes);
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(CanonicalError::Ingest(
            "empty VLM-OCR input document".into(),
        ));
    }

    let doc = if trimmed.starts_with('[') {
        let val: Value = serde_json::from_str(trimmed)?;
        parse_mineru_array(&val)?
    } else if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            parse_json_ocr_object(&val)?
        } else {
            parse_jsonl_ocr(trimmed)?
        }
    } else {
        parse_page_delimited_markdown(trimmed)
    };

    if doc.pages.is_empty() {
        return Err(CanonicalError::Ingest(
            "VLM-OCR input contained zero pages".into(),
        ));
    }

    let mut all_blocks: Vec<Block> = Vec::new();
    let mut all_footnotes: BTreeMap<String, Vec<Block>> = BTreeMap::new();
    let mut facsimile_fallbacks: Vec<FacsimilePageRef> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut conf_sum: u64 = 0;

    for page in &doc.pages {
        conf_sum += u64::from(page.confidence);
        all_blocks.push(Block::PageBreak {
            print_label: page.print_label.clone(),
            facsimile_page: Some(page.page_number),
            ocr_confidence: Some(page.confidence),
        });
        all_blocks.extend(page.blocks.clone());
        all_footnotes.extend(page.footnotes.clone());

        if page.confidence < min_confidence {
            let reason = page.reason.clone().unwrap_or_else(|| {
                if page.confidence == 0 {
                    "scanned_only_page".into()
                } else {
                    "low_ocr_confidence".into()
                }
            });
            facsimile_fallbacks.push(FacsimilePageRef {
                page_number: page.page_number,
                print_label: Some(page.print_label.clone()),
                confidence: page.confidence,
                reason,
                facsimile_asset_sha256: page.facsimile_asset_sha256.clone(),
            });
        }
    }

    let overall_confidence = (conf_sum / doc.pages.len() as u64).min(100) as u8;
    provenance.ocr_engine = Some(doc.engine);
    provenance.overall_confidence = overall_confidence;
    provenance.needs_vlm_ocr = false;
    if let Some(sha) = doc.source_sha256 {
        provenance.source_sha256 = Some(sha);
    }
    if let Some(md5) = doc.source_md5 {
        provenance.source_md5 = Some(md5);
    }
    if let Some(byte_len) = doc.source_byte_len.filter(|&n| n > 0) {
        provenance.source_byte_len = byte_len;
    }
    provenance.tier3_facsimile_infohash = doc.tier3_facsimile_infohash;

    if !facsimile_fallbacks.is_empty() {
        warnings.push(format!(
            "{} of {} OCR pages scored below {min_confidence}% confidence and were linked to Tier 3 facsimile fallbacks.",
            facsimile_fallbacks.len(),
            doc.pages.len()
        ));
    }

    let title = doc
        .title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| title_hint.to_owned());

    let has_math = all_blocks.iter().any(|b| matches!(b, Block::MathBlock { .. }));
    let has_table = all_blocks.iter().any(|b| matches!(b, Block::Table { .. }));
    let (chapters, toc) = split_blocks_into_chapters(all_blocks, &title);

    let work_id = provenance
        .source_sha256
        .as_ref()
        .map(|s| format!("sha256:{s}"))
        .unwrap_or_else(|| "work:vlm_ocr".into());

    let mut book = CanonicalBook {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: work_id,
        edition_id: String::new(),
        metadata: BookMetadata {
            title,
            authors: doc.authors,
            language: doc.language,
            year: doc.year,
            domain: doc.domain.or_else(|| {
                Some(if has_math {
                    "stem".into()
                } else {
                    "document".into()
                })
            }),
            is_stem: has_math,
            cover_asset_sha256: doc.cover_asset_sha256,
            ..Default::default()
        },
        style_preset: if has_math || has_table {
            StylePreset::AcademicSingleCol
        } else {
            StylePreset::TradeNovel
        },
        style_overrides: vec![],
        provenance,
        assets: doc.assets,
        toc,
        chapters,
        footnotes: all_footnotes,
        facsimile_fallbacks,
    };
    book.finalize_edition_id()?;

    Ok(IngestedCanonicalBook {
        book,
        assets: vec![],
        warnings,
    })
}

/// Parses Docling / Marker / Raivo generic JSON object OR single-document olmOCR JSON object.
fn parse_json_ocr_object(val: &Value) -> Result<NormalizedOcrDoc, CanonicalError> {
    let obj = val
        .as_object()
        .ok_or_else(|| CanonicalError::Ingest("expected JSON object for VLM-OCR document".into()))?;

    let meta_obj = obj.get("metadata").and_then(Value::as_object);
    let title = str_field(obj, &["title"])
        .or_else(|| meta_obj.and_then(|m| str_field(m, &["title"])));
    let authors = extract_authors(obj)
        .or_else(|| meta_obj.and_then(extract_authors))
        .unwrap_or_default();
    let language = str_field(obj, &["language", "lang"])
        .or_else(|| meta_obj.and_then(|m| str_field(m, &["language", "lang"])));
    let year = obj
        .get("year")
        .or_else(|| meta_obj.and_then(|m| m.get("year")))
        .and_then(Value::as_i64);
    let domain = str_field(obj, &["domain", "subject"]);
    let source_sha256 = str_field(obj, &["source_sha256", "pdf_sha256"]);
    let source_md5 = str_field(obj, &["source_md5", "pdf_md5"]);
    let source_byte_len = obj
        .get("source_byte_len")
        .or_else(|| obj.get("pdf_byte_len"))
        .and_then(Value::as_u64);
    let tier3_facsimile_infohash =
        str_field(obj, &["tier3_facsimile_infohash", "facsimile_infohash"]);
    let cover_asset_sha256 = str_field(obj, &["cover_asset_sha256"]);

    let mut assets: Vec<AssetRef> = obj
        .get("assets")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value::<AssetRef>(v.clone()).ok())
                .collect()
        })
        .unwrap_or_default();

    // Case A: Docling / Marker / Raivo `pages: [...]` schema
    if let Some(pages_arr) = obj.get("pages").and_then(Value::as_array) {
        let engine = str_field(obj, &["ocr_engine", "engine", "generator"])
            .unwrap_or_else(|| "docling-generic".into());
        let mut pages = Vec::with_capacity(pages_arr.len());
        for (idx, p) in pages_arr.iter().enumerate() {
            let pobj = p.as_object().ok_or_else(|| {
                CanonicalError::Ingest(format!("VLM-OCR page entry {idx} is not a JSON object"))
            })?;
            let page_number = pobj
                .get("page_number")
                .or_else(|| pobj.get("page"))
                .and_then(Value::as_u64)
                .map(|n| n as u32)
                .or_else(|| {
                    pobj.get("page_idx")
                        .and_then(Value::as_u64)
                        .map(|n| (n + 1) as u32)
                })
                .unwrap_or((idx + 1) as u32);
            let print_label = str_field(pobj, &["print_label", "label"])
                .unwrap_or_else(|| page_number.to_string());
            let confidence = parse_confidence(
                pobj.get("ocr_confidence")
                    .or_else(|| pobj.get("confidence"))
                    .or_else(|| pobj.get("score")),
            )
            .unwrap_or(95);
            let reason = str_field(pobj, &["reason", "fallback_reason"]);
            let facsimile_asset_sha256 = str_field(pobj, &["facsimile_asset_sha256"]);

            let md_text = str_field(pobj, &["markdown", "text", "content"]).unwrap_or_default();
            let (mut blocks, footnotes) = parse_markdown_blocks(&md_text);

            // Optional Tier 2 figures attached to this page (`figures: [{ asset_sha256, alt, caption, ... }]`)
            if let Some(figs) = pobj.get("figures").and_then(Value::as_array) {
                for fig in figs {
                    let Some(fobj) = fig.as_object() else {
                        continue;
                    };
                    let Some(sha) = str_field(fobj, &["asset_sha256", "sha256"]) else {
                        continue;
                    };
                    let alt = str_field(fobj, &["alt"]).unwrap_or_else(|| "Figure".into());
                    let caption = str_field(fobj, &["caption"]).map(|c| parse_inline_markdown(&c));
                    let width_pct = fobj
                        .get("width_pct")
                        .and_then(Value::as_u64)
                        .map(|w| w.clamp(10, 100) as u8);
                    blocks.push(Block::Figure {
                        asset_sha256: sha.clone(),
                        alt,
                        caption,
                        width_pct,
                    });
                    if !assets.iter().any(|a| a.sha256.eq_ignore_ascii_case(&sha)) {
                        assets.push(AssetRef {
                            sha256: sha,
                            kind: AssetKind::FigureImage,
                            mime_type: str_field(fobj, &["mime_type"])
                                .unwrap_or_else(|| "image/png".into()),
                            byte_len: fobj.get("byte_len").and_then(Value::as_u64).unwrap_or(0),
                            width: fobj.get("width").and_then(Value::as_u64).map(|n| n as u32),
                            height: fobj.get("height").and_then(Value::as_u64).map(|n| n as u32),
                            original_name: str_field(fobj, &["original_name"]),
                            font_family_token: None,
                        });
                    }
                }
            }

            pages.push(NormalizedOcrPage {
                page_number,
                print_label,
                confidence,
                reason,
                facsimile_asset_sha256,
                blocks,
                footnotes,
            });
        }
        return Ok(NormalizedOcrDoc {
            engine,
            title,
            authors,
            language,
            year,
            domain,
            source_sha256,
            source_md5,
            source_byte_len,
            tier3_facsimile_infohash,
            cover_asset_sha256,
            assets,
            pages,
        });
    }

    // Case B: olmOCR Dolma document `{ "text": "...", "attributes": { "pdf_page_numbers": [[start, end, page], ...] } }`
    if let Some(full_text) = obj.get("text").and_then(Value::as_str) {
        let engine = str_field(obj, &["ocr_engine", "engine"])
            .or_else(|| meta_obj.and_then(|m| str_field(m, &["olmocr-version", "engine"])))
            .map(|v| {
                if v.to_ascii_lowercase().contains("olmocr") {
                    v
                } else {
                    format!("olmocr-{v}")
                }
            })
            .unwrap_or_else(|| "olmocr".into());

        let doc_conf = parse_confidence(
            obj.get("ocr_confidence")
                .or_else(|| obj.get("confidence"))
                .or_else(|| obj.get("score")),
        )
        .unwrap_or(95);

        let page_spans = obj
            .get("attributes")
            .and_then(Value::as_object)
            .and_then(|a| a.get("pdf_page_numbers"))
            .and_then(Value::as_array);

        let page_conf_arr = obj
            .get("attributes")
            .and_then(Value::as_object)
            .and_then(|a| a.get("page_confidences"))
            .and_then(Value::as_array);

        let mut pages = Vec::new();
        if let Some(spans) = page_spans {
            for (idx, span) in spans.iter().enumerate() {
                let Some(arr) = span.as_array() else {
                    continue;
                };
                if arr.len() < 3 {
                    continue;
                }
                let start = arr[0].as_u64().unwrap_or(0) as usize;
                let end = arr[1].as_u64().unwrap_or(full_text.len() as u64) as usize;
                let page_num = arr[2].as_u64().unwrap_or((idx + 1) as u64) as u32;
                let slice = slice_utf8_safe(full_text, start, end);
                let conf = page_conf_arr
                    .and_then(|c| c.get(idx))
                    .and_then(|v| parse_confidence(Some(v)))
                    .unwrap_or(doc_conf);
                let (blocks, footnotes) = parse_markdown_blocks(slice);
                pages.push(NormalizedOcrPage {
                    page_number: page_num,
                    print_label: page_num.to_string(),
                    confidence: conf,
                    reason: None,
                    facsimile_asset_sha256: None,
                    blocks,
                    footnotes,
                });
            }
        }
        if pages.is_empty() {
            let (blocks, footnotes) = parse_markdown_blocks(full_text);
            pages.push(NormalizedOcrPage {
                page_number: 1,
                print_label: "1".into(),
                confidence: doc_conf,
                reason: None,
                facsimile_asset_sha256: None,
                blocks,
                footnotes,
            });
        }
        return Ok(NormalizedOcrDoc {
            engine,
            title,
            authors,
            language,
            year,
            domain,
            source_sha256,
            source_md5,
            source_byte_len,
            tier3_facsimile_infohash,
            cover_asset_sha256,
            assets,
            pages,
        });
    }

    Err(CanonicalError::Ingest(
        "unrecognized VLM-OCR JSON schema (expected 'pages', 'text', or MinerU content_list array)"
            .into(),
    ))
}

/// Parses MinerU `content_list.json` arrays (`[{ "type": "text"|"equation"|"table"|..., "page_idx": 0, ... }]`).
fn parse_mineru_array(val: &Value) -> Result<NormalizedOcrDoc, CanonicalError> {
    let arr = val
        .as_array()
        .ok_or_else(|| CanonicalError::Ingest("expected JSON array for MinerU content_list".into()))?;

    let mut page_blocks: BTreeMap<u32, Vec<Block>> = BTreeMap::new();
    let mut page_min_conf: BTreeMap<u32, u8> = BTreeMap::new();
    let mut detected_title: Option<String> = None;
    let mut assets: Vec<AssetRef> = Vec::new();

    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let page_num = obj
            .get("page_idx")
            .and_then(Value::as_u64)
            .map(|n| (n + 1) as u32)
            .or_else(|| {
                obj.get("page_number")
                    .and_then(Value::as_u64)
                    .map(|n| n as u32)
            })
            .unwrap_or(1);

        let conf = parse_confidence(
            obj.get("confidence")
                .or_else(|| obj.get("ocr_confidence"))
                .or_else(|| obj.get("score")),
        )
        .unwrap_or(95);
        page_min_conf
            .entry(page_num)
            .and_modify(|prev| *prev = (*prev).min(conf))
            .or_insert(conf);

        let item_type = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_ascii_lowercase();
        let entry = page_blocks.entry(page_num).or_default();

        match item_type.as_str() {
            "equation" | "formula" | "math" => {
                let raw = str_field(obj, &["text", "latex", "content"]).unwrap_or_default();
                let cleaned = raw
                    .trim()
                    .trim_start_matches("$$")
                    .trim_end_matches("$$")
                    .trim()
                    .to_owned();
                if !cleaned.is_empty() {
                    entry.push(Block::MathBlock {
                        syntax: MathSyntax::Latex,
                        source: cleaned,
                        label: str_field(obj, &["label"]),
                    });
                }
            }
            "table" => {
                let caption = obj
                    .get("table_caption")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| parse_inline_markdown(&s));
                let body = str_field(obj, &["table_body", "markdown", "text"]).unwrap_or_default();
                if let Some(tbl) = parse_mineru_table(&body, caption) {
                    entry.push(tbl);
                }
            }
            "code" => {
                let code = str_field(obj, &["code_body", "text", "content"]).unwrap_or_default();
                if !code.trim().is_empty() {
                    entry.push(Block::CodeBlock {
                        language: str_field(obj, &["language", "lang"]),
                        code,
                    });
                }
            }
            "image" | "figure" => {
                let cap = obj
                    .get("img_caption")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .filter(|s| !s.trim().is_empty());
                if let Some(sha) = str_field(obj, &["asset_sha256", "sha256"]) {
                    entry.push(Block::Figure {
                        asset_sha256: sha.clone(),
                        alt: cap.clone().unwrap_or_else(|| "Figure".into()),
                        caption: cap.map(|s| parse_inline_markdown(&s)),
                        width_pct: None,
                    });
                    if !assets.iter().any(|a| a.sha256.eq_ignore_ascii_case(&sha)) {
                        assets.push(AssetRef {
                            sha256: sha,
                            kind: AssetKind::FigureImage,
                            mime_type: str_field(obj, &["mime_type"])
                                .unwrap_or_else(|| "image/png".into()),
                            byte_len: obj.get("byte_len").and_then(Value::as_u64).unwrap_or(0),
                            width: obj.get("width").and_then(Value::as_u64).map(|n| n as u32),
                            height: obj.get("height").and_then(Value::as_u64).map(|n| n as u32),
                            original_name: str_field(obj, &["img_path", "original_name"]),
                            font_family_token: None,
                        });
                    }
                } else if let Some(cap_txt) = cap {
                    entry.push(Block::Paragraph {
                        c: parse_inline_markdown(&cap_txt),
                        align: None,
                    });
                }
            }
            _ => {
                let text = str_field(obj, &["text", "content", "markdown"]).unwrap_or_default();
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(level) = obj.get("text_level").and_then(Value::as_u64) {
                    let lvl = (level as u8).clamp(1, 6);
                    if detected_title.is_none() && lvl == 1 {
                        detected_title = Some(trimmed.to_owned());
                    }
                    entry.push(Block::Heading {
                        level: lvl,
                        id: None,
                        c: parse_inline_markdown(trimmed),
                    });
                } else {
                    let (parsed, _) = parse_markdown_blocks(trimmed);
                    entry.extend(parsed);
                }
            }
        }
    }

    let pages = page_blocks
        .into_iter()
        .map(|(page_number, blocks)| {
            let confidence = page_min_conf.get(&page_number).copied().unwrap_or(95);
            NormalizedOcrPage {
                page_number,
                print_label: page_number.to_string(),
                confidence,
                reason: (confidence < 85).then(|| "low_ocr_confidence".into()),
                facsimile_asset_sha256: None,
                blocks,
                footnotes: BTreeMap::new(),
            }
        })
        .collect();

    Ok(NormalizedOcrDoc {
        engine: "mineru".into(),
        title: detected_title,
        authors: vec![],
        language: None,
        year: None,
        domain: None,
        source_sha256: None,
        source_md5: None,
        source_byte_len: None,
        tier3_facsimile_infohash: None,
        cover_asset_sha256: None,
        assets,
        pages,
    })
}

/// Parses newline-delimited JSONL (native olmOCR batch stream).
fn parse_jsonl_ocr(input: &str) -> Result<NormalizedOcrDoc, CanonicalError> {
    let mut pages = Vec::new();
    let mut title = None;
    let mut engine = "olmocr-jsonl".to_owned();
    let mut assets: Vec<AssetRef> = Vec::new();

    for (idx, line) in input.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed)?;
        let sub = parse_json_ocr_object(&val)?;
        if title.is_none() {
            title = sub.title;
        }
        if idx == 0 {
            engine = sub.engine;
        }
        for a in sub.assets {
            if !assets.iter().any(|e| e.sha256.eq_ignore_ascii_case(&a.sha256)) {
                assets.push(a);
            }
        }
        for mut p in sub.pages {
            if pages.iter().any(|existing: &NormalizedOcrPage| existing.page_number == p.page_number)
            {
                p.page_number = (pages.len() + 1) as u32;
                p.print_label = p.page_number.to_string();
            }
            pages.push(p);
        }
    }

    Ok(NormalizedOcrDoc {
        engine,
        title,
        authors: vec![],
        language: None,
        year: None,
        domain: None,
        source_sha256: None,
        source_md5: None,
        source_byte_len: None,
        tier3_facsimile_infohash: None,
        cover_asset_sha256: None,
        assets,
        pages,
    })
}

/// Parses Markdown annotated with `<!-- page: N confidence: X -->` comments.
fn parse_page_delimited_markdown(input: &str) -> NormalizedOcrDoc {
    let (blocks, footnotes) = parse_markdown_blocks(input);
    let mut pages: Vec<NormalizedOcrPage> = Vec::new();
    let mut cur_page: Option<NormalizedOcrPage> = None;

    for block in blocks {
        if let Block::PageBreak {
            print_label,
            facsimile_page,
            ocr_confidence,
        } = block
        {
            if let Some(prev) = cur_page.take() {
                pages.push(prev);
            }
            let page_number = facsimile_page.unwrap_or((pages.len() + 1) as u32);
            cur_page = Some(NormalizedOcrPage {
                page_number,
                print_label,
                confidence: ocr_confidence.unwrap_or(95),
                reason: None,
                facsimile_asset_sha256: None,
                blocks: Vec::new(),
                footnotes: BTreeMap::new(),
            });
        } else {
            let target = cur_page.get_or_insert_with(|| NormalizedOcrPage {
                page_number: (pages.len() + 1) as u32,
                print_label: (pages.len() + 1).to_string(),
                confidence: 95,
                reason: None,
                facsimile_asset_sha256: None,
                blocks: Vec::new(),
                footnotes: BTreeMap::new(),
            });
            target.blocks.push(block);
        }
    }
    if let Some(last) = cur_page {
        pages.push(last);
    }
    if let Some(first) = pages.first_mut() {
        first.footnotes = footnotes;
    }

    NormalizedOcrDoc {
        engine: "vlm-markdown".into(),
        title: None,
        authors: vec![],
        language: None,
        year: None,
        domain: None,
        source_sha256: None,
        source_md5: None,
        source_byte_len: None,
        tier3_facsimile_infohash: None,
        cover_asset_sha256: None,
        assets: vec![],
        pages,
    }
}

fn parse_mineru_table(
    body: &str,
    caption: Option<Vec<crate::model::Inline>>,
) -> Option<Block> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Check Markdown pipe table first
    if !trimmed.to_ascii_lowercase().contains("<tr") {
        let (blocks, _) = parse_markdown_blocks(trimmed);
        for b in blocks {
            if let Block::Table {
                headers, rows, ..
            } = b
            {
                return Some(Block::Table {
                    caption,
                    headers,
                    rows,
                });
            }
        }
    }
    // Lightweight HTML <tr><th>/<td> table extractor (standard MinerU table_body output)
    let lower = trimmed.to_ascii_lowercase();
    let mut headers = Vec::new();
    let mut rows = Vec::new();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find("<tr") {
        let start = offset + rel;
        let Some(gt) = lower[start..].find('>') else {
            break;
        };
        let row_start = start + gt + 1;
        let Some(rel_end) = lower[row_start..].find("</tr>") else {
            break;
        };
        let row_html = &trimmed[row_start..row_start + rel_end];
        let row_lower = &lower[row_start..row_start + rel_end];
        offset = row_start + rel_end + 5;

        let mut cells = Vec::new();
        let mut is_hdr = false;
        let mut cpos = 0usize;
        while cpos < row_lower.len() {
            let next_th = row_lower[cpos..].find("<th");
            let next_td = row_lower[cpos..].find("<td");
            let (tag, rel_c) = match (next_th, next_td) {
                (Some(a), Some(b)) if a < b => ("th", a),
                (Some(a), None) => ("th", a),
                (_, Some(b)) => ("td", b),
                (None, None) => break,
            };
            if tag == "th" {
                is_hdr = true;
            }
            let cstart = cpos + rel_c;
            let Some(cgt) = row_lower[cstart..].find('>') else {
                break;
            };
            let inner_s = cstart + cgt + 1;
            let close = format!("</{tag}>");
            let Some(cend) = row_lower[inner_s..].find(&close) else {
                break;
            };
            let cell_plain = strip_simple_html(&row_html[inner_s..inner_s + cend]);
            cells.push(parse_inline_markdown(cell_plain.trim()));
            cpos = inner_s + cend + close.len();
        }
        if !cells.is_empty() {
            if is_hdr {
                headers.push(cells);
            } else {
                rows.push(cells);
            }
        }
    }
    if headers.is_empty() && rows.is_empty() {
        None
    } else {
        Some(Block::Table {
            caption,
            headers,
            rows,
        })
    }
}

fn strip_simple_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    crate::ingest::decode_xml_entities(&out)
}

fn str_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_authors(obj: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    if let Some(arr) = obj.get("authors").and_then(Value::as_array) {
        let list: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if !list.is_empty() {
            return Some(list);
        }
    }
    if let Some(s) = obj.get("author").and_then(Value::as_str) {
        let clean = s.trim();
        if !clean.is_empty() {
            return Some(vec![clean.to_owned()]);
        }
    }
    None
}

/// Normalizes either `0.0..=1.0` floating-point scores or `0..=100` integers to deterministic `u8`.
fn parse_confidence(val: Option<&Value>) -> Option<u8> {
    let v = val?;
    if let Some(u) = v.as_u64() {
        return Some(u.min(100) as u8);
    }
    if let Some(f) = v.as_f64() {
        if !f.is_finite() || f < 0.0 {
            return Some(0);
        }
        let pct = if f <= 1.0 {
            (f * 100.0).round()
        } else {
            f.round()
        };
        return Some(pct.clamp(0.0, 100.0) as u8);
    }
    None
}

fn slice_utf8_safe(s: &str, start: usize, end: usize) -> &str {
    let mut a = start.min(s.len());
    let mut b = end.min(s.len()).max(a);
    while a > 0 && !s.is_char_boundary(a) {
        a -= 1;
    }
    while b < s.len() && !s.is_char_boundary(b) {
        b += 1;
    }
    &s[a..b]
}
