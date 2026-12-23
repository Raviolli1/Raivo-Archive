//! Pure-Rust born-digital PDF text extractor & automatic scanned-page / unmapped-font detector.
//!
//! Zero external C/C++/Python dependencies:
//! - Safe `/Length`-aware stream extraction (single-EOL fallback, never corrupting binary Flate tail bytes)
//! - PDF 1.5+ `/Type /ObjStm` compressed object stream unpacking
//! - `/Root -> /Pages -> /Kids` page tree ordering with inherited `/Resources`
//! - Per-font `/ToUnicode` CMap (`begincodespacerange`, `beginbfchar`, sequential & array
//!   `beginbfrange`, full UTF-16BE surrogate pairs & multi-char ligatures) and `/Encoding`
//!   `/Differences` Adobe Glyph List mapping (NO global CMap clobbering!)
//! - Active font (`Tf`) tracking across `q`/`Q` graphics state stack
//! - Automatic Tier 3 [`FacsimilePageRef`] fallbacks for scanned pages (`"scanned_only_page"`)
//!   AND pages with unmapped custom/TeX math fonts (`"unmapped_custom_font"`, confidence `55`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};

use crate::error::CanonicalError;
use crate::ingest::text::split_blocks_into_chapters;
use crate::ingest::{collapse_whitespace, compute_source_provenance};
use crate::model::{
    Block, BookMetadata, CanonicalBook, FacsimilePageRef, IngestedCanonicalBook, Inline,
    StylePreset, DEFAULT_OCR_CONFIDENCE_THRESHOLD, RBOOK_SCHEMA_VERSION,
};

const MAX_INFLATED_STREAM_BYTES: u64 = 16 * 1024 * 1024;
const MIN_BORN_DIGITAL_PAGE_ALNUM: usize = 24;
const UNMAPPED_CUSTOM_FONT_CONFIDENCE: u8 = 55;

/// Ingests raw `.pdf` bytes into a [`CanonicalBook`] AST, automatically distinguishing
/// born-digital text pages from scanned raster pages or pages with unmapped custom fonts.
pub fn ingest_pdf_bytes(
    bytes: &[u8],
    title_hint: &str,
) -> Result<IngestedCanonicalBook, CanonicalError> {
    let head_len = bytes.len().min(1024);
    if find_subslice(&bytes[..head_len], b"%PDF-").is_none() {
        return Err(CanonicalError::Ingest(
            "buffer does not start with a valid %PDF- header".into(),
        ));
    }

    let mut provenance = compute_source_provenance(bytes, "pdf");
    let mut warnings = Vec::new();
    let mut objects = parse_pdf_objects(bytes);
    expand_object_streams(&mut objects);

    // 1. Parse /Info metadata (Title, Author, CreationDate)
    let (meta_title, meta_author, meta_year) = extract_pdf_info_metadata(&objects);

    // 2. Parse /ToUnicode CMap streams per object ID (never merged globally!)
    let mut cmaps_by_obj: HashMap<u32, ToUnicodeCMap> = HashMap::new();
    for (&obj_num, obj) in &objects {
        if let Some(ref stream) = obj.decoded_stream {
            if find_subslice(stream, b"begincmap").is_some()
                || find_subslice(stream, b"beginbfchar").is_some()
                || find_subslice(stream, b"beginbfrange").is_some()
            {
                let parsed = parse_tounicode_cmap(stream);
                if !parsed.is_empty() {
                    cmaps_by_obj.insert(obj_num, parsed);
                }
            }
        }
    }

    // 3. Identify /Subtype /Image XObject numbers so scanned pages are reliably detected
    let image_obj_nums: Vec<u32> = objects
        .iter()
        .filter(|(_, obj)| {
            obj.dict_str.contains("/Subtype /Image") || obj.dict_str.contains("/Subtype/Image")
        })
        .map(|(&n, _)| n)
        .collect();

    // 4. Collect ordered pages via /Root -> /Pages -> /Kids tree (with inherited /Resources)
    let ordered_pages = collect_ordered_pages(bytes, &objects);

    struct ExtractedPage {
        page_number: u32,
        text: String,
        has_image_draw: bool,
        decode_stats: GlyphDecodeStats,
    }

    let mut pages: Vec<ExtractedPage> = Vec::new();
    if !ordered_pages.is_empty() {
        for (idx, (page_id, inherited_resources)) in ordered_pages.iter().enumerate() {
            let Some(page_obj) = objects.get(page_id) else {
                continue;
            };
            let page_fonts = build_page_font_maps(inherited_resources, &objects, &cmaps_by_obj);
            let content_refs = extract_contents_refs(&page_obj.dict_str);
            let mut combined_text = String::new();
            let mut has_image_draw = references_any_image(&page_obj.dict_str, &image_obj_nums);
            for res in inherited_resources {
                if references_any_image(res, &image_obj_nums) {
                    has_image_draw = true;
                }
            }
            let mut total_stats = GlyphDecodeStats::default();

            for obj_id in content_refs {
                if let Some(stream_obj) = objects.get(&obj_id) {
                    if let Some(ref data) = stream_obj.decoded_stream {
                        if stream_draws_image(data) {
                            has_image_draw = true;
                        }
                        let (txt, st) = extract_text_from_content_stream(data, &page_fonts);
                        total_stats.merge(st);
                        if !txt.trim().is_empty() {
                            if !combined_text.is_empty() {
                                combined_text.push('\n');
                            }
                            combined_text.push_str(&txt);
                        }
                    }
                }
            }
            pages.push(ExtractedPage {
                page_number: (idx + 1) as u32,
                text: combined_text,
                has_image_draw,
                decode_stats: total_stats,
            });
        }
    } else {
        // Fallback when PDF lacks a recoverable /Pages tree or /Type /Page dictionaries
        let empty_fonts: HashMap<String, PdfFontMap> = HashMap::new();
        let mut page_num = 0u32;
        for obj in objects.values() {
            if let Some(ref data) = obj.decoded_stream {
                if find_subslice(data, b"BT").is_some() && find_subslice(data, b"ET").is_some() {
                    page_num += 1;
                    let (txt, st) = extract_text_from_content_stream(data, &empty_fonts);
                    pages.push(ExtractedPage {
                        page_number: page_num,
                        text: txt,
                        has_image_draw: stream_draws_image(data),
                        decode_stats: st,
                    });
                }
            }
        }
        if pages.is_empty() && !image_obj_nums.is_empty() {
            for (idx, _) in image_obj_nums.iter().enumerate() {
                pages.push(ExtractedPage {
                    page_number: (idx + 1) as u32,
                    text: String::new(),
                    has_image_draw: true,
                    decode_stats: GlyphDecodeStats::default(),
                });
            }
        }
    }

    if pages.is_empty() {
        warnings.push(
            "PDF contained compressed object streams or zero extractable text streams; flagged for external VLM-OCR."
                .into(),
        );
        pages.push(ExtractedPage {
            page_number: 1,
            text: String::new(),
            has_image_draw: true,
            decode_stats: GlyphDecodeStats::default(),
        });
    }

    // 5. Convert extracted pages into canonical Blocks + FacsimilePageRef fallbacks
    let mut blocks: Vec<Block> = Vec::new();
    let mut facsimile_fallbacks: Vec<FacsimilePageRef> = Vec::new();
    let mut scanned_pages = 0usize;
    let mut conf_sum = 0usize;
    let total_pages = pages.len();

    for page in &pages {
        let alnum_count = page.text.chars().filter(|c| c.is_alphanumeric()).count();
        let is_scanned = alnum_count < MIN_BORN_DIGITAL_PAGE_ALNUM
            && (page.has_image_draw || alnum_count == 0);
        let has_unmapped_custom_font = !is_scanned && page.decode_stats.has_significant_unmapped();

        let page_conf = if is_scanned {
            0u8
        } else if has_unmapped_custom_font {
            UNMAPPED_CUSTOM_FONT_CONFIDENCE
        } else {
            98u8
        };
        conf_sum += usize::from(if is_scanned {
            0u8
        } else if has_unmapped_custom_font {
            UNMAPPED_CUSTOM_FONT_CONFIDENCE
        } else {
            100u8
        });

        blocks.push(Block::PageBreak {
            print_label: page.page_number.to_string(),
            facsimile_page: Some(page.page_number),
            ocr_confidence: Some(page_conf),
        });

        if is_scanned {
            scanned_pages += 1;
            facsimile_fallbacks.push(FacsimilePageRef {
                page_number: page.page_number,
                print_label: Some(page.page_number.to_string()),
                confidence: 0,
                reason: "scanned_only_page".into(),
                facsimile_asset_sha256: None,
            });
            continue;
        }
        if has_unmapped_custom_font {
            debug_assert!(page_conf < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
            facsimile_fallbacks.push(FacsimilePageRef {
                page_number: page.page_number,
                print_label: Some(page.page_number.to_string()),
                confidence: page_conf,
                reason: "unmapped_custom_font".into(),
                facsimile_asset_sha256: None,
            });
            warnings.push(format!(
                "Page {} uses unmapped custom/symbolic font glyphs ({} unmapped / {} total); retained Tier 3 facsimile fallback.",
                page.page_number,
                page.decode_stats.unmapped_codes,
                page.decode_stats.total_codes
            ));
        }

        for para in reconstruct_pdf_paragraphs(&page.text) {
            blocks.push(Block::Paragraph {
                c: vec![Inline::Text { v: para }],
                align: None,
            });
        }
    }

    let overall_confidence = conf_sum
        .checked_div(total_pages)
        .map_or(0, |v| v.min(100) as u8);
    let needs_vlm_ocr = total_pages > 0 && (scanned_pages * 100 >= total_pages * 40);

    provenance.overall_confidence = overall_confidence;
    provenance.needs_vlm_ocr = needs_vlm_ocr;
    if needs_vlm_ocr {
        warnings.push(format!(
            "{scanned_pages}/{total_pages} PDF pages appear raster-scanned; run external VLM-OCR (olmOCR/MinerU/Docling) and import via ingest_vlm_ocr_bytes for full Tier 1 fidelity."
        ));
    }

    let title = meta_title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| title_hint.to_owned());
    let authors = meta_author.into_iter().collect::<Vec<_>>();
    let (chapters, toc) = split_blocks_into_chapters(blocks, &title);

    let work_id = provenance
        .source_sha256
        .as_ref()
        .map(|s| format!("sha256:{s}"))
        .unwrap_or_else(|| "work:pdf".into());

    let mut book = CanonicalBook {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: work_id,
        edition_id: String::new(),
        metadata: BookMetadata {
            title,
            authors,
            year: meta_year,
            domain: Some("document".into()),
            ..Default::default()
        },
        style_preset: StylePreset::AcademicSingleCol,
        style_overrides: vec![],
        provenance,
        assets: vec![],
        toc,
        chapters,
        footnotes: BTreeMap::new(),
        facsimile_fallbacks,
    };
    book.finalize_edition_id()?;

    Ok(IngestedCanonicalBook {
        book,
        assets: vec![],
        warnings,
    })
}

struct PdfObject {
    dict_str: String,
    decoded_stream: Option<Vec<u8>>,
}

#[derive(Default)]
struct ToUnicodeCMap {
    code_widths: Vec<usize>,
    map_1b: HashMap<u8, String>,
    map_2b: HashMap<u16, String>,
}

impl ToUnicodeCMap {
    fn is_empty(&self) -> bool {
        self.map_1b.is_empty() && self.map_2b.is_empty()
    }

    fn insert_code(&mut self, code: u32, byte_len: usize, unicode: String) {
        if byte_len >= 2 && code <= u16::MAX as u32 {
            self.map_2b.insert(code as u16, unicode);
        } else if code <= u8::MAX as u32 {
            self.map_1b.insert(code as u8, unicode);
        }
    }

    fn prefers_two_byte(&self) -> bool {
        !self.map_2b.is_empty() && (self.code_widths.contains(&2) || self.map_1b.is_empty())
    }
}

struct PdfFontMap {
    to_unicode: Option<ToUnicodeCMap>,
    differences: HashMap<u8, String>,
    is_mac_roman: bool,
    is_symbolic_unmapped: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct GlyphDecodeStats {
    total_codes: usize,
    unmapped_codes: usize,
    symbolic_unmapped_codes: usize,
}

impl GlyphDecodeStats {
    fn merge(&mut self, other: Self) {
        self.total_codes += other.total_codes;
        self.unmapped_codes += other.unmapped_codes;
        self.symbolic_unmapped_codes += other.symbolic_unmapped_codes;
    }

    fn has_significant_unmapped(&self) -> bool {
        self.symbolic_unmapped_codes >= 4
            || (self.total_codes >= 20 && self.unmapped_codes * 100 / self.total_codes >= 10)
    }
}

/// Scans top-level PDF indirect objects (`N M obj ... endobj`) and decompresses `/FlateDecode` streams.
fn parse_pdf_objects(bytes: &[u8]) -> BTreeMap<u32, PdfObject> {
    let mut map = BTreeMap::new();
    let mut pos = 0usize;

    while pos < bytes.len() {
        if bytes[pos].is_ascii_digit() {
            let line_start = pos == 0 || matches!(bytes[pos - 1], b'\n' | b'\r' | b' ' | b'\t');
            if line_start {
                if let Some((obj_num, after_obj)) = parse_obj_header(bytes, pos) {
                    if let Some(rel_end) = find_subslice(&bytes[after_obj..], b"endobj") {
                        let body = &bytes[after_obj..after_obj + rel_end];
                        let obj = parse_single_object(body);
                        map.insert(obj_num, obj);
                        pos = after_obj + rel_end + 6;
                        continue;
                    }
                }
            }
        }
        pos += 1;
    }

    map
}

/// Expands PDF 1.5+ `/Type /ObjStm` compressed object streams into `objects`.
fn expand_object_streams(objects: &mut BTreeMap<u32, PdfObject>) {
    let mut extracted: Vec<(u32, PdfObject)> = Vec::new();
    for obj in objects.values() {
        if !is_pdf_type(&obj.dict_str, "/ObjStm") {
            continue;
        }
        let Some(ref stream) = obj.decoded_stream else {
            continue;
        };
        let Some(n) = extract_direct_int(&obj.dict_str, "/N").map(|v| v as usize) else {
            continue;
        };
        let Some(first) = extract_direct_int(&obj.dict_str, "/First").map(|v| v as usize) else {
            continue;
        };
        if n == 0 || first > stream.len() {
            continue;
        }
        let header_str = String::from_utf8_lossy(&stream[..first]);
        let nums: Vec<usize> = header_str
            .split_whitespace()
            .filter_map(|t| t.parse::<usize>().ok())
            .collect();
        let pairs = n.min(nums.len() / 2);
        let mut entries: Vec<(u32, usize)> = Vec::with_capacity(pairs);
        for i in 0..pairs {
            entries.push((nums[i * 2] as u32, nums[i * 2 + 1]));
        }
        for i in 0..entries.len() {
            let (obj_num, rel_start) = entries[i];
            let abs_start = first.saturating_add(rel_start);
            if abs_start >= stream.len() {
                continue;
            }
            let abs_end = entries
                .get(i + 1)
                .map(|&(_, next_rel)| first.saturating_add(next_rel).min(stream.len()))
                .unwrap_or(stream.len());
            if abs_end <= abs_start {
                continue;
            }
            let body = &stream[abs_start..abs_end];
            extracted.push((
                obj_num,
                PdfObject {
                    dict_str: String::from_utf8_lossy(body).into_owned(),
                    decoded_stream: None,
                },
            ));
        }
    }
    for (obj_num, obj) in extracted {
        objects.entry(obj_num).or_insert(obj);
    }
}

fn parse_obj_header(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start || i - start > 9 {
        return None;
    }
    let obj_num = std::str::from_utf8(&bytes[start..i]).ok()?.parse::<u32>().ok()?;
    if i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let gen_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == gen_start || i - gen_start > 5 {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if !bytes[i..].starts_with(b"obj") {
        return None;
    }
    let after = i + 3;
    if after < bytes.len()
        && !matches!(
            bytes[after],
            b' ' | b'\t' | b'\r' | b'\n' | b'<' | b'[' | b'/' | b'('
        )
    {
        return None;
    }
    Some((obj_num, after))
}

fn parse_single_object(body: &[u8]) -> PdfObject {
    if let Some(stream_pos) = find_stream_keyword(body) {
        let dict_bytes = &body[..stream_pos];
        let dict_str = String::from_utf8_lossy(dict_bytes).into_owned();
        let mut data_start = stream_pos + 6; // after "stream"
        if bytes_at(body, data_start) == Some(b'\r') && bytes_at(body, data_start + 1) == Some(b'\n')
        {
            data_start += 2;
        } else if matches!(bytes_at(body, data_start), Some(b'\n' | b'\r')) {
            data_start += 1;
        }

        // Prefer exact direct integer `/Length N` (skipping indirect `N G R`).
        let raw_stream = if let Some(len) = extract_direct_int(&dict_str, "/Length") {
            let len_usize = len as usize;
            if let Some(end) = data_start.checked_add(len_usize) {
                if end <= body.len() {
                    &body[data_start..end]
                } else {
                    slice_until_endstream(body, data_start)
                }
            } else {
                slice_until_endstream(body, data_start)
            }
        } else {
            slice_until_endstream(body, data_start)
        };

        let decoded = decode_pdf_stream(&dict_str, raw_stream);
        PdfObject {
            dict_str,
            decoded_stream: decoded,
        }
    } else {
        PdfObject {
            dict_str: String::from_utf8_lossy(body).into_owned(),
            decoded_stream: None,
        }
    }
}

fn slice_until_endstream(body: &[u8], data_start: usize) -> &[u8] {
    let end_rel = find_subslice(&body[data_start..], b"endstream")
        .unwrap_or(body.len().saturating_sub(data_start));
    let raw = &body[data_start..data_start + end_rel];
    // Strip at most ONE trailing EOL before `endstream` (never loop, which corrupts zlib streams).
    if let Some(stripped) = raw.strip_suffix(b"\r\n") {
        stripped
    } else if let Some(stripped) = raw.strip_suffix(b"\n") {
        stripped
    } else if let Some(stripped) = raw.strip_suffix(b"\r") {
        stripped
    } else {
        raw
    }
}

fn extract_direct_int(dict: &str, key: &str) -> Option<u64> {
    let mut offset = 0usize;
    while let Some(rel) = dict[offset..].find(key) {
        let pos = offset + rel + key.len();
        let next = dict.as_bytes().get(pos).copied();
        if matches!(next, Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')) {
            offset = pos;
            continue;
        }
        let rest = dict[pos..].trim_start();
        let mut iter = rest.split_whitespace();
        let first = iter.next()?;
        let val = first.parse::<u64>().ok()?;
        let second = iter.next();
        let third = iter.next();
        // Reject indirect references (`N G R`)
        if second.is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
            && third.is_some_and(|t| t == "R" || t.starts_with("R>>") || t.starts_with("R/"))
        {
            return None;
        }
        return Some(val);
    }
    None
}

fn decode_pdf_stream(dict: &str, raw: &[u8]) -> Option<Vec<u8>> {
    if dict.contains("/FlateDecode") {
        let mut zdec = ZlibDecoder::new(raw).take(MAX_INFLATED_STREAM_BYTES);
        let mut out = Vec::new();
        if zdec.read_to_end(&mut out).is_ok() && !out.is_empty() {
            return Some(out);
        }
        let mut rdec = DeflateDecoder::new(raw).take(MAX_INFLATED_STREAM_BYTES);
        let mut out2 = Vec::new();
        if rdec.read_to_end(&mut out2).is_ok() && !out2.is_empty() {
            return Some(out2);
        }
        None
    } else if dict.contains("/Filter") {
        None
    } else {
        Some(raw.to_vec())
    }
}

fn is_pdf_type(dict: &str, expected_type: &str) -> bool {
    let mut offset = 0usize;
    while let Some(rel) = dict[offset..].find("/Type") {
        let pos = offset + rel + 5;
        let rest = dict[pos..].trim_start();
        if let Some(after) = rest.strip_prefix(expected_type) {
            let next = after.bytes().next();
            if !matches!(next, Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')) {
                return true;
            }
        }
        offset = pos;
    }
    false
}

fn is_pdf_page_dict(dict: &str) -> bool {
    is_pdf_type(dict, "/Page")
}

/// Walks `/Root -> /Pages -> /Kids` recursively in document order collecting inherited `/Resources`.
fn collect_ordered_pages(
    pdf_bytes: &[u8],
    objects: &BTreeMap<u32, PdfObject>,
) -> Vec<(u32, Vec<String>)> {
    let tail_start = pdf_bytes.len().saturating_sub(4096);
    let tail_str = String::from_utf8_lossy(&pdf_bytes[tail_start..]);
    let root_id = extract_single_indirect_ref(&tail_str, "/Root").or_else(|| {
        objects
            .iter()
            .find(|(_, obj)| is_pdf_type(&obj.dict_str, "/Catalog"))
            .map(|(&id, _)| id)
    });

    if let Some(rid) = root_id {
        if let Some(catalog) = objects.get(&rid) {
            if let Some(pages_id) = extract_single_indirect_ref(&catalog.dict_str, "/Pages") {
                let mut out = Vec::new();
                let mut visited = HashSet::new();
                walk_pages_node(pages_id, objects, &mut visited, &mut out);
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }

    // Fallback: flat scan of `/Type /Page` objects in object-ID order
    objects
        .iter()
        .filter(|(_, obj)| is_pdf_page_dict(&obj.dict_str))
        .map(|(&id, obj)| {
            let mut res = Vec::new();
            if let Some(r) = resolve_dict_value(&obj.dict_str, "/Resources", objects) {
                res.push(r);
            }
            (id, res)
        })
        .collect()
}

const MAX_PDF_PAGE_TREE_DEPTH: usize = 64;
const MAX_PDF_PAGES: usize = 20_000;

fn walk_pages_node(
    root_pages_id: u32,
    objects: &BTreeMap<u32, PdfObject>,
    visited: &mut HashSet<u32>,
    out: &mut Vec<(u32, Vec<String>)>,
) {
    let mut stack: Vec<(u32, usize, Vec<String>)> = vec![(root_pages_id, 0, Vec::new())];
    while let Some((node_id, depth, mut eff_resources)) = stack.pop() {
        if out.len() >= MAX_PDF_PAGES {
            break;
        }
        if depth > MAX_PDF_PAGE_TREE_DEPTH || !visited.insert(node_id) {
            continue;
        }
        let Some(obj) = objects.get(&node_id) else {
            continue;
        };
        if let Some(r) = resolve_dict_value(&obj.dict_str, "/Resources", objects) {
            eff_resources.push(r);
        }

        if is_pdf_type(&obj.dict_str, "/Pages") {
            if let Some(kids_str) = extract_bracket_array(&obj.dict_str, "/Kids") {
                let kids = parse_indirect_refs(&kids_str);
                for kid_id in kids.into_iter().rev() {
                    stack.push((kid_id, depth + 1, eff_resources.clone()));
                }
            }
        } else if is_pdf_page_dict(&obj.dict_str) {
            out.push((node_id, eff_resources));
        }
    }
}

fn extract_bracket_array(dict: &str, key: &str) -> Option<String> {
    let pos = dict.find(key)?;
    let rest = dict[pos + key.len()..].trim_start();
    let arr_rest = rest.strip_prefix('[')?;
    let mut depth = 1usize;
    for (i, b) in arr_rest.bytes().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(arr_rest[..i].to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_balanced_dict(s: &str, key: &str) -> Option<String> {
    let mut offset = 0usize;
    while let Some(rel) = s[offset..].find(key) {
        let pos = offset + rel + key.len();
        let next = s.as_bytes().get(pos).copied();
        if matches!(next, Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')) {
            offset = pos;
            continue;
        }
        let rest = s[pos..].trim_start();
        if !rest.starts_with("<<") {
            return None;
        }
        let mut i = 0usize;
        let mut depth = 0i32;
        let rb = rest.as_bytes();
        while i + 1 < rb.len() {
            if rb[i] == b'<' && rb[i + 1] == b'<' {
                depth += 1;
                i += 2;
                continue;
            }
            if rb[i] == b'>' && rb[i + 1] == b'>' {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return Some(rest[..i].to_owned());
                }
                continue;
            }
            i += 1;
        }
        return None;
    }
    None
}

fn resolve_dict_value(
    container_dict: &str,
    key: &str,
    objects: &BTreeMap<u32, PdfObject>,
) -> Option<String> {
    if let Some(inline) = extract_balanced_dict(container_dict, key) {
        return Some(inline);
    }
    let obj_id = extract_single_indirect_ref(container_dict, key)?;
    Some(objects.get(&obj_id)?.dict_str.clone())
}

fn extract_single_indirect_ref(dict: &str, key: &str) -> Option<u32> {
    let mut offset = 0usize;
    while let Some(rel) = dict[offset..].find(key) {
        let pos = offset + rel + key.len();
        let next = dict.as_bytes().get(pos).copied();
        if matches!(next, Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')) {
            offset = pos;
            continue;
        }
        let rest = dict[pos..].trim_start();
        if rest.starts_with("<<") || rest.starts_with('[') {
            return None;
        }
        return parse_indirect_refs(rest).into_iter().next();
    }
    None
}

fn build_page_font_maps(
    resources_chain: &[String],
    objects: &BTreeMap<u32, PdfObject>,
    cmaps_by_obj: &HashMap<u32, ToUnicodeCMap>,
) -> HashMap<String, PdfFontMap> {
    let mut fonts: HashMap<String, PdfFontMap> = HashMap::new();
    for res_dict in resources_chain {
        let Some(font_dict) = resolve_dict_value(res_dict, "/Font", objects) else {
            continue;
        };
        let inner = font_dict
            .trim()
            .strip_prefix("<<")
            .and_then(|s| s.strip_suffix(">>"))
            .unwrap_or(&font_dict);

        // Parse `/FontName N 0 R` and inline `/FontName << ... >>` entries at top level of `inner`
        let bytes = inner.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'/' {
                let name_start = i + 1;
                i += 1;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'/' | b'<' | b'>' | b'[' | b']')
                {
                    i += 1;
                }
                let font_name = String::from_utf8_lossy(&bytes[name_start..i]).into_owned();
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i + 1 < bytes.len() && bytes[i] == b'<' && bytes[i + 1] == b'<' {
                    // Inline font dict
                    let start = i;
                    let mut depth = 0i32;
                    while i + 1 < bytes.len() {
                        if bytes[i] == b'<' && bytes[i + 1] == b'<' {
                            depth += 1;
                            i += 2;
                        } else if bytes[i] == b'>' && bytes[i + 1] == b'>' {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            i += 1;
                        }
                    }
                    let fdict = String::from_utf8_lossy(&bytes[start..i]);
                    fonts.insert(
                        font_name,
                        build_single_font_map(&fdict, objects, cmaps_by_obj),
                    );
                } else if let Some((obj_id, consumed)) = parse_leading_indirect_ref(&inner[i..]) {
                    if let Some(fobj) = objects.get(&obj_id) {
                        fonts.insert(
                            font_name,
                            build_single_font_map(&fobj.dict_str, objects, cmaps_by_obj),
                        );
                    }
                    i += consumed;
                }
            } else {
                i += 1;
            }
        }
    }
    fonts
}

fn parse_leading_indirect_ref(s: &str) -> Option<(u32, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let n_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == n_start {
        return None;
    }
    let obj_id = s[n_start..i].parse::<u32>().ok()?;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let g_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == g_start {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'R') {
        return None;
    }
    Some((obj_id, i + 1))
}

fn build_single_font_map(
    font_dict: &str,
    objects: &BTreeMap<u32, PdfObject>,
    cmaps_by_obj: &HashMap<u32, ToUnicodeCMap>,
) -> PdfFontMap {
    let to_unicode = extract_single_indirect_ref(font_dict, "/ToUnicode")
        .and_then(|id| cmaps_by_obj.get(&id))
        .map(|m| ToUnicodeCMap {
            code_widths: m.code_widths.clone(),
            map_1b: m.map_1b.clone(),
            map_2b: m.map_2b.clone(),
        });

    let mut differences = HashMap::new();
    let mut is_mac_roman = false;
    if let Some(enc_inline) = extract_balanced_dict(font_dict, "/Encoding") {
        is_mac_roman = enc_inline.contains("/MacRomanEncoding");
        differences = parse_encoding_differences(&enc_inline);
    } else if let Some(enc_id) = extract_single_indirect_ref(font_dict, "/Encoding") {
        if let Some(enc_obj) = objects.get(&enc_id) {
            is_mac_roman = enc_obj.dict_str.contains("/MacRomanEncoding");
            differences = parse_encoding_differences(&enc_obj.dict_str);
        }
    } else if font_dict.contains("/MacRomanEncoding") {
        is_mac_roman = true;
    }

    let base_font_upper = extract_pdf_name_value(font_dict, "/BaseFont")
        .unwrap_or_default()
        .to_ascii_uppercase();
    let is_known_symbolic = ["CMMI", "CMSY", "CMEX", "MSAM", "MSBM", "EUFM", "SYMBOL", "MTEXTRA"]
        .iter()
        .any(|tok| base_font_upper.contains(tok));
    let is_symbolic_unmapped = is_known_symbolic && to_unicode.is_none() && differences.is_empty();

    PdfFontMap {
        to_unicode,
        differences,
        is_mac_roman,
        is_symbolic_unmapped,
    }
}

fn extract_pdf_name_value(dict: &str, key: &str) -> Option<String> {
    let pos = dict.find(key)?;
    let rest = dict[pos + key.len()..].trim_start();
    let after_slash = rest.strip_prefix('/')?;
    let end = after_slash
        .find(|c: char| c.is_ascii_whitespace() || matches!(c, '/' | '<' | '>' | '[' | ']'))
        .unwrap_or(after_slash.len());
    let name = &after_slash[..end];
    (!name.is_empty()).then(|| name.to_owned())
}

fn parse_encoding_differences(enc_dict: &str) -> HashMap<u8, String> {
    let mut map = HashMap::new();
    let Some(arr) = extract_bracket_array(enc_dict, "/Differences") else {
        return map;
    };
    let mut cur_code: u32 = 0;
    let bytes = arr.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'/' {
            let start = i + 1;
            i += 1;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
                i += 1;
            }
            let glyph = &arr[start..i];
            if cur_code <= 255 {
                if let Some(ch) = adobe_glyph_to_unicode(glyph) {
                    map.insert(cur_code as u8, ch.to_owned());
                }
            }
            cur_code = cur_code.saturating_add(1);
        } else {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > start {
                if let Ok(code) = arr[start..i].parse::<u32>() {
                    cur_code = code;
                }
            } else {
                i += 1;
            }
        }
    }
    map
}

fn adobe_glyph_to_unicode(glyph: &str) -> Option<&'static str> {
    Some(match glyph {
        "space" => " ",
        "exclam" => "!",
        "quotedbl" => "\"",
        "numbersign" => "#",
        "dollar" => "$",
        "percent" => "%",
        "ampersand" => "&",
        "quotesingle" => "'",
        "parenleft" => "(",
        "parenright" => ")",
        "asterisk" => "*",
        "plus" => "+",
        "comma" => ",",
        "hyphen" => "-",
        "period" => ".",
        "slash" => "/",
        "colon" => ":",
        "semicolon" => ";",
        "less" => "<",
        "equal" => "=",
        "greater" => ">",
        "question" => "?",
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",
        "endash" => "–",
        "emdash" => "—",
        "quoteleft" => "‘",
        "quoteright" => "’",
        "quotedblleft" => "“",
        "quotedblright" => "”",
        "bullet" => "•",
        "ellipsis" => "…",
        "minus" => "−",
        "multiply" => "×",
        "divide" => "÷",
        "plusminus" => "±",
        "infinity" => "∞",
        "summation" => "∑",
        "integral" => "∫",
        "product" => "∏",
        "lessequal" => "≤",
        "greaterequal" => "≥",
        "notequal" => "≠",
        "approxequal" => "≈",
        "partialdiff" => "∂",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Alpha" => "Α",
        "Beta" => "Β",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Epsilon" => "Ε",
        "Zeta" => "Ζ",
        "Eta" => "Η",
        "Theta" => "Θ",
        "Iota" => "Ι",
        "Kappa" => "Κ",
        "Lambda" => "Λ",
        "Mu" => "Μ",
        "Nu" => "Ν",
        "Xi" => "Ξ",
        "Omicron" => "Ο",
        "Pi" => "Π",
        "Rho" => "Ρ",
        "Sigma" => "Σ",
        "Tau" => "Τ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Chi" => "Χ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        _ => {
            if glyph.len() == 1 && glyph.as_bytes()[0].is_ascii_alphanumeric() {
                return Some(glyph_ascii_single(glyph.as_bytes()[0]));
            }
            return None;
        }
    })
}

fn glyph_ascii_single(b: u8) -> &'static str {
    const TABLE: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    if let Some(idx) = TABLE.as_bytes().iter().position(|&c| c == b) {
        &TABLE[idx..idx + 1]
    } else {
        ""
    }
}

fn extract_contents_refs(dict: &str) -> Vec<u32> {
    let Some(pos) = dict.find("/Contents") else {
        return vec![];
    };
    let rest = dict[pos + 9..].trim_start();
    if let Some(arr_rest) = rest.strip_prefix('[') {
        if let Some(end) = arr_rest.find(']') {
            return parse_indirect_refs(&arr_rest[..end]);
        }
    }
    parse_indirect_refs(rest).into_iter().take(1).collect()
}

fn parse_indirect_refs(s: &str) -> Vec<u32> {
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let mut refs = Vec::new();
    let mut i = 0usize;
    while i + 2 < tokens.len() {
        if tokens[i + 2].starts_with('R') {
            if let (Ok(obj_num), Ok(_gen)) = (tokens[i].parse::<u32>(), tokens[i + 1].parse::<u32>())
            {
                refs.push(obj_num);
                i += 3;
                continue;
            }
        }
        i += 1;
    }
    refs
}

fn references_any_image(dict: &str, image_objs: &[u32]) -> bool {
    if dict.contains("/XObject") {
        for obj_num in image_objs {
            let needle = format!("{obj_num} 0 R");
            if dict.contains(&needle) {
                return true;
            }
        }
    }
    false
}

fn stream_draws_image(stream: &[u8]) -> bool {
    let s = String::from_utf8_lossy(stream);
    s.contains(" Do\n")
        || s.contains(" Do\r")
        || s.contains(" Do ")
        || s.ends_with(" Do")
        || (s.contains("\nBI\n") && s.contains("\nEI"))
}

fn extract_pdf_info_metadata(
    objects: &BTreeMap<u32, PdfObject>,
) -> (Option<String>, Option<String>, Option<i64>) {
    let mut title = None;
    let mut author = None;
    let mut year = None;

    for obj in objects.values() {
        if obj.decoded_stream.is_some() {
            continue;
        }
        if title.is_none() && obj.dict_str.contains("/Title") {
            title = extract_pdf_dict_string(&obj.dict_str, "/Title");
        }
        if author.is_none() && obj.dict_str.contains("/Author") {
            author = extract_pdf_dict_string(&obj.dict_str, "/Author");
        }
        if year.is_none() && obj.dict_str.contains("/CreationDate") {
            if let Some(date) = extract_pdf_dict_string(&obj.dict_str, "/CreationDate") {
                let cleaned = date.trim_start_matches("D:");
                if let Some(year_str) = cleaned.get(..4) {
                    year = year_str
                        .parse::<i64>()
                        .ok()
                        .filter(|y| (1400..=2100).contains(y));
                }
            }
        }
    }

    (title, author, year)
}

fn extract_pdf_dict_string(dict: &str, key: &str) -> Option<String> {
    let pos = dict.find(key)?;
    let rest = dict[pos + key.len()..].trim_start();
    if rest.starts_with('(') {
        let (raw, _) = read_pdf_literal_string(rest.as_bytes(), 0)?;
        let decoded = decode_pdf_bytes_fallback(&raw, false);
        let clean = decoded.trim().to_owned();
        (!clean.is_empty()).then_some(clean)
    } else if rest.starts_with('<') && !rest.starts_with("<<") {
        let (raw, _) = read_pdf_hex_string(rest.as_bytes(), 0)?;
        let decoded = decode_pdf_bytes_fallback(&raw, false);
        let clean = decoded.trim().to_owned();
        (!clean.is_empty()).then_some(clean)
    } else {
        None
    }
}

/// Parses PDF `/ToUnicode` CMap `begincodespacerange`, `beginbfchar`, and sequential + array `beginbfrange`.
fn parse_tounicode_cmap(stream: &[u8]) -> ToUnicodeCMap {
    let text = String::from_utf8_lossy(stream);
    let mut cmap = ToUnicodeCMap::default();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let l = lines[i].trim();
        if l.ends_with("begincodespacerange") {
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("endcodespacerange") {
                let hexes = extract_angle_hex_tokens(lines[i]);
                if hexes.len() >= 2 {
                    let byte_len = hexes[0].len().div_ceil(2);
                    if (1..=2).contains(&byte_len) && !cmap.code_widths.contains(&byte_len) {
                        cmap.code_widths.push(byte_len);
                    }
                }
                i += 1;
            }
        } else if l.ends_with("beginbfchar") {
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("endbfchar") {
                let hexes = extract_angle_hex_tokens(lines[i]);
                if hexes.len() >= 2 {
                    let byte_len = hexes[0].len().div_ceil(2).max(1);
                    if let Ok(code) = u32::from_str_radix(&hexes[0], 16) {
                        if let Some(unicode) = decode_hex_utf16be(&hexes[1]) {
                            cmap.insert_code(code, byte_len, unicode);
                        }
                    }
                }
                i += 1;
            }
        } else if l.ends_with("beginbfrange") {
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("endbfrange") {
                let line = lines[i].trim();
                // Support both single-line and array-form `<lo> <hi> [<d0> <d1> ...]`
                let mut combined = line.to_owned();
                if combined.contains('[') && !combined.contains(']') {
                    while i + 1 < lines.len() && !combined.contains(']') {
                        i += 1;
                        combined.push(' ');
                        combined.push_str(lines[i].trim());
                    }
                }
                if let Some(bracket_open) = combined.find('[') {
                    let prefix_hexes = extract_angle_hex_tokens(&combined[..bracket_open]);
                    let bracket_close = combined[bracket_open..]
                        .find(']')
                        .map(|p| bracket_open + p)
                        .unwrap_or(combined.len());
                    let array_hexes = extract_angle_hex_tokens(&combined[bracket_open + 1..bracket_close]);
                    if prefix_hexes.len() >= 2 {
                        let byte_len = prefix_hexes[0].len().div_ceil(2).max(1);
                        if let (Ok(start), Ok(end)) = (
                            u32::from_str_radix(&prefix_hexes[0], 16),
                            u32::from_str_radix(&prefix_hexes[1], 16),
                        ) {
                            for (offset, dst_hex) in array_hexes.iter().enumerate() {
                                let code = start.saturating_add(offset as u32);
                                if code > end {
                                    break;
                                }
                                if let Some(unicode) = decode_hex_utf16be(dst_hex) {
                                    cmap.insert_code(code, byte_len, unicode);
                                }
                            }
                        }
                    }
                } else {
                    let hexes = extract_angle_hex_tokens(&combined);
                    if hexes.len() >= 3 {
                        let byte_len = hexes[0].len().div_ceil(2).max(1);
                        if let (Ok(start), Ok(end), Some(first_unicode)) = (
                            u32::from_str_radix(&hexes[0], 16),
                            u32::from_str_radix(&hexes[1], 16),
                            decode_hex_utf16be(&hexes[2]),
                        ) {
                            let mut chars = first_unicode.chars();
                            if let (Some(start_ch), None) = (chars.next(), chars.next()) {
                                let mut dst = start_ch as u32;
                                let span = end.saturating_sub(start).min(1024);
                                for offset in 0..=span {
                                    if let Some(ch) = char::from_u32(dst) {
                                        cmap.insert_code(
                                            start + offset,
                                            byte_len,
                                            ch.to_string(),
                                        );
                                    }
                                    dst = dst.saturating_add(1);
                                }
                            } else {
                                cmap.insert_code(start, byte_len, first_unicode);
                            }
                        }
                    }
                }
                i += 1;
            }
        }
        i += 1;
    }

    cmap
}

fn extract_angle_hex_tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('>') else {
            break;
        };
        let token: String = rest[..close]
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .collect();
        if !token.is_empty() {
            out.push(token);
        }
        rest = &rest[close + 1..];
    }
    out
}

fn decode_hex_utf16be(hex_str: &str) -> Option<String> {
    let bytes = hex::decode(if !hex_str.len().is_multiple_of(2) {
        format!("0{hex_str}")
    } else {
        hex_str.to_owned()
    })
    .ok()?;
    if bytes.len() >= 2 && bytes.len().is_multiple_of(2) {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        Some(String::from_utf16_lossy(&units))
    } else if bytes.len() == 1 {
        Some((bytes[0] as char).to_string())
    } else {
        None
    }
}

/// Extracts readable UTF-8 text from a PDF page content stream tracking active `/FontName size Tf`
/// across `q`/`Q` graphics-state stack transitions.
fn extract_text_from_content_stream(
    stream: &[u8],
    page_fonts: &HashMap<String, PdfFontMap>,
) -> (String, GlyphDecodeStats) {
    let mut out = String::new();
    let mut stats = GlyphDecodeStats::default();
    let mut in_text = false;
    let mut pos = 0usize;
    let mut operand_strings: Vec<Vec<u8>> = Vec::new();
    let mut operand_nums: Vec<f64> = Vec::new();
    let mut last_name: Option<String> = None;
    let mut active_font: Option<String> = None;
    let mut font_stack: Vec<Option<String>> = Vec::new();

    while pos < stream.len() {
        let b = stream[pos];
        if b.is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if b == b'%' {
            while pos < stream.len() && !matches!(stream[pos], b'\n' | b'\r') {
                pos += 1;
            }
            continue;
        }
        if b == b'(' {
            if let Some((raw, next)) = read_pdf_literal_string(stream, pos) {
                operand_strings.push(raw);
                pos = next;
                continue;
            }
            pos += 1;
            continue;
        }
        if b == b'<' && stream.get(pos + 1) != Some(&b'<') {
            if let Some((raw, next)) = read_pdf_hex_string(stream, pos) {
                operand_strings.push(raw);
                pos = next;
                continue;
            }
            pos += 1;
            continue;
        }
        if b == b'[' {
            let (pieces, next) = read_pdf_tj_array(stream, pos);
            pos = next;
            let mut p = pos;
            while p < stream.len() && stream[p].is_ascii_whitespace() {
                p += 1;
            }
            if in_text && stream[p..].starts_with(b"TJ") {
                let fmap = active_font.as_deref().and_then(|n| page_fonts.get(n));
                for piece in pieces {
                    match piece {
                        TjPiece::Bytes(raw) => {
                            out.push_str(&decode_pdf_bytes_with_font(&raw, fmap, &mut stats));
                        }
                        TjPiece::Adjust(kern) => {
                            if kern <= -180.0 && !out.ends_with(' ') && !out.ends_with('\n') {
                                out.push(' ');
                            }
                        }
                    }
                }
                pos = p + 2;
                operand_strings.clear();
                operand_nums.clear();
                continue;
            }
            continue;
        }
        if (b == b'<' && stream.get(pos + 1) == Some(&b'<'))
            || (b == b'>' && stream.get(pos + 1) == Some(&b'>'))
        {
            pos += 2;
            continue;
        }

        let start = pos;
        while pos < stream.len()
            && !stream[pos].is_ascii_whitespace()
            && !matches!(stream[pos], b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'%')
        {
            pos += 1;
        }
        if pos == start {
            pos += 1;
            continue;
        }
        let tok = std::str::from_utf8(&stream[start..pos]).unwrap_or("");
        if let Ok(num) = tok.parse::<f64>() {
            operand_nums.push(num);
            continue;
        }

        if let Some(name) = tok.strip_prefix('/') {
            last_name = Some(name.to_owned());
            continue;
        }

        match tok {
            "q" => font_stack.push(active_font.clone()),
            "Q" => {
                if let Some(prev) = font_stack.pop() {
                    active_font = prev;
                }
            }
            "Tf" => {
                if let Some(name) = last_name.take() {
                    active_font = Some(name);
                }
                operand_strings.clear();
                operand_nums.clear();
            }
            "BT" => {
                in_text = true;
                operand_strings.clear();
                operand_nums.clear();
            }
            "ET" => {
                in_text = false;
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                operand_strings.clear();
                operand_nums.clear();
            }
            "Tj" if in_text => {
                if let Some(raw) = operand_strings.pop() {
                    let fmap = active_font.as_deref().and_then(|n| page_fonts.get(n));
                    out.push_str(&decode_pdf_bytes_with_font(&raw, fmap, &mut stats));
                }
                operand_strings.clear();
                operand_nums.clear();
            }
            "'" | "\"" if in_text => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                if let Some(raw) = operand_strings.pop() {
                    let fmap = active_font.as_deref().and_then(|n| page_fonts.get(n));
                    out.push_str(&decode_pdf_bytes_with_font(&raw, fmap, &mut stats));
                }
                operand_strings.clear();
                operand_nums.clear();
            }
            "T*" if in_text => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                operand_strings.clear();
                operand_nums.clear();
            }
            "Td" | "TD" if in_text => {
                let ty = operand_nums.last().copied().unwrap_or(0.0);
                if ty.abs() > 18.0 {
                    if !out.ends_with("\n\n") {
                        out.push_str("\n\n");
                    }
                } else if ty.abs() > 1.0 && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                } else if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
                    out.push(' ');
                }
                operand_strings.clear();
                operand_nums.clear();
            }
            "Tm" if in_text => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                operand_strings.clear();
                operand_nums.clear();
            }
            _ => {
                operand_strings.clear();
                operand_nums.clear();
            }
        }
    }

    (out, stats)
}

enum TjPiece {
    Bytes(Vec<u8>),
    Adjust(f64),
}

fn read_pdf_tj_array(stream: &[u8], start: usize) -> (Vec<TjPiece>, usize) {
    let mut pieces = Vec::new();
    let mut pos = start + 1;
    while pos < stream.len() {
        let b = stream[pos];
        if b == b']' {
            return (pieces, pos + 1);
        }
        if b.is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if b == b'(' {
            if let Some((raw, next)) = read_pdf_literal_string(stream, pos) {
                pieces.push(TjPiece::Bytes(raw));
                pos = next;
                continue;
            }
        } else if b == b'<' {
            if let Some((raw, next)) = read_pdf_hex_string(stream, pos) {
                pieces.push(TjPiece::Bytes(raw));
                pos = next;
                continue;
            }
        } else {
            let num_start = pos;
            while pos < stream.len()
                && !stream[pos].is_ascii_whitespace()
                && !matches!(stream[pos], b'(' | b'<' | b']')
            {
                pos += 1;
            }
            if let Ok(val) = std::str::from_utf8(&stream[num_start..pos])
                .unwrap_or("")
                .parse::<f64>()
            {
                pieces.push(TjPiece::Adjust(val));
            }
            continue;
        }
        pos += 1;
    }
    (pieces, pos)
}

fn read_pdf_literal_string(stream: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    if stream.get(start) != Some(&b'(') {
        return None;
    }
    let mut out = Vec::new();
    let mut pos = start + 1;
    let mut depth = 1usize;

    while pos < stream.len() {
        let b = stream[pos];
        if b == b'\\' {
            pos += 1;
            if pos >= stream.len() {
                break;
            }
            match stream[pos] {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'(' | b')' | b'\\' => out.push(stream[pos]),
                b'\r' => {
                    if stream.get(pos + 1) == Some(&b'\n') {
                        pos += 1;
                    }
                }
                b'\n' => {}
                d @ b'0'..=b'7' => {
                    let mut oct = u32::from(d - b'0');
                    for _ in 0..2 {
                        if let Some(&nd @ b'0'..=b'7') = stream.get(pos + 1) {
                            oct = oct * 8 + u32::from(nd - b'0');
                            pos += 1;
                        } else {
                            break;
                        }
                    }
                    out.push((oct & 0xff) as u8);
                }
                other => out.push(other),
            }
            pos += 1;
            continue;
        }
        if b == b'(' {
            depth += 1;
            out.push(b);
            pos += 1;
            continue;
        }
        if b == b')' {
            depth -= 1;
            pos += 1;
            if depth == 0 {
                return Some((out, pos));
            }
            out.push(b);
            continue;
        }
        out.push(b);
        pos += 1;
    }
    Some((out, pos))
}

fn read_pdf_hex_string(stream: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    if stream.get(start) != Some(&b'<') {
        return None;
    }
    let mut pos = start + 1;
    let mut hex_chars = Vec::new();
    while pos < stream.len() {
        let b = stream[pos];
        if b == b'>' {
            if hex_chars.len() % 2 == 1 {
                hex_chars.push(b'0');
            }
            let bytes = hex::decode(&hex_chars).ok()?;
            return Some((bytes, pos + 1));
        }
        if b.is_ascii_hexdigit() {
            hex_chars.push(b);
        }
        pos += 1;
    }
    None
}

fn decode_pdf_bytes_with_font(
    raw: &[u8],
    font: Option<&PdfFontMap>,
    stats: &mut GlyphDecodeStats,
) -> String {
    if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        return String::from_utf16_lossy(&units);
    }

    if let Some(f) = font {
        if let Some(ref cmap) = f.to_unicode {
            let mut out = String::new();
            if cmap.prefers_two_byte() && raw.len() >= 2 && raw.len().is_multiple_of(2) {
                for &pair in raw.as_chunks::<2>().0 {
                    let code = u16::from_be_bytes(pair);
                    stats.total_codes += 1;
                    if let Some(s) = cmap.map_2b.get(&code) {
                        out.push_str(s);
                    } else if let Some(s) = cmap.map_1b.get(&pair[1]).filter(|_| pair[0] == 0) {
                        out.push_str(s);
                    } else {
                        stats.unmapped_codes += 1;
                        if code < 0x20 || f.is_symbolic_unmapped {
                            stats.symbolic_unmapped_codes += 1;
                        }
                        out.push(decode_single_byte(pair[1], f.is_mac_roman));
                    }
                }
                return out;
            }
            let mut i = 0usize;
            while i < raw.len() {
                let b = raw[i];
                stats.total_codes += 1;
                if let Some(s) = cmap.map_1b.get(&b) {
                    out.push_str(s);
                    i += 1;
                } else if i + 1 < raw.len() {
                    let pair = u16::from_be_bytes([b, raw[i + 1]]);
                    if let Some(s) = cmap.map_2b.get(&pair) {
                        out.push_str(s);
                        i += 2;
                        continue;
                    }
                    if b < 0x20 || f.is_symbolic_unmapped {
                        stats.unmapped_codes += 1;
                        stats.symbolic_unmapped_codes += 1;
                    }
                    out.push(decode_single_byte(b, f.is_mac_roman));
                    i += 1;
                } else {
                    if b < 0x20 || f.is_symbolic_unmapped {
                        stats.unmapped_codes += 1;
                        stats.symbolic_unmapped_codes += 1;
                    }
                    out.push(decode_single_byte(b, f.is_mac_roman));
                    i += 1;
                }
            }
            return out;
        }
        if !f.differences.is_empty() {
            let mut out = String::new();
            for &b in raw {
                stats.total_codes += 1;
                if let Some(s) = f.differences.get(&b) {
                    out.push_str(s);
                } else {
                    out.push(decode_single_byte(b, f.is_mac_roman));
                }
            }
            return out;
        }
        if f.is_symbolic_unmapped {
            let mut out = String::new();
            for &b in raw {
                if b > 0x20 {
                    stats.total_codes += 1;
                    stats.unmapped_codes += 1;
                    stats.symbolic_unmapped_codes += 1;
                }
                out.push(decode_single_byte(b, f.is_mac_roman));
            }
            return out;
        }
        return decode_pdf_bytes_fallback(raw, f.is_mac_roman);
    }

    stats.total_codes += raw.iter().filter(|&&b| b > 0x20).count();
    decode_pdf_bytes_fallback(raw, false)
}

fn decode_pdf_bytes_fallback(raw: &[u8], is_mac_roman: bool) -> String {
    if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(utf8) = std::str::from_utf8(raw) {
        return utf8.to_owned();
    }
    raw.iter()
        .copied()
        .map(|b| decode_single_byte(b, is_mac_roman))
        .collect()
}

fn decode_single_byte(b: u8, is_mac_roman: bool) -> char {
    if is_mac_roman {
        match b {
            0xD0 => '–',
            0xD1 => '—',
            0xD2 => '“',
            0xD3 => '”',
            0xD4 => '‘',
            0xD5 => '’',
            _ => b as char,
        }
    } else {
        decode_winansi_byte(b)
    }
}

fn decode_winansi_byte(b: u8) -> char {
    match b {
        0x80 => '€',
        0x85 => '…',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x99 => '™',
        _ => b as char,
    }
}

/// De-hyphenates wrapped PDF lines and merges them into clean semantic paragraphs.
fn reconstruct_pdf_paragraphs(raw_text: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut cur = String::new();

    for raw_line in raw_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !cur.trim().is_empty() {
                paragraphs.push(collapse_whitespace(&cur).trim().to_owned());
                cur.clear();
            }
            continue;
        }
        if cur.ends_with('-') && !cur.ends_with(" -") {
            cur.pop();
            cur.push_str(trimmed);
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(trimmed);
        }
    }
    if !cur.trim().is_empty() {
        paragraphs.push(collapse_whitespace(&cur).trim().to_owned());
    }
    paragraphs
}

fn find_stream_keyword(body: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&body[pos..], b"stream") {
        let idx = pos + rel;
        let before_ok = idx == 0 || matches!(body[idx - 1], b'\n' | b'\r' | b' ' | b'>');
        let after = body.get(idx + 6).copied();
        if before_ok && matches!(after, Some(b'\n' | b'\r')) {
            return Some(idx);
        }
        pos = idx + 6;
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn bytes_at(buf: &[u8], idx: usize) -> Option<u8> {
    buf.get(idx).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_pdf_info_metadata_handles_multibyte_utf8_creation_date() {
        for date in [
            "D:Āāēīūčģķļņšž",
            "Āāēīūčģķ",
            "中文测试日期",
            "🔥📚🎉✨🚀",
        ] {
            let mut objects = BTreeMap::new();
            objects.insert(
                1,
                PdfObject {
                    dict_str: format!("<< /Title (Lāčplēsis) /CreationDate ({date}) >>"),
                    decoded_stream: None,
                },
            );
            let (_title, _author, year) = extract_pdf_info_metadata(&objects);
            assert_eq!(year, None, "expected None (not panic) for {date:?}");
        }

        let mut objects = BTreeMap::new();
        objects.insert(
            1,
            PdfObject {
                dict_str: "<< /Title (Valid) /CreationDate (D:20240501000000Z) >>".to_owned(),
                decoded_stream: None,
            },
        );
        let (_title, _author, year) = extract_pdf_info_metadata(&objects);
        assert_eq!(year, Some(2024));
    }
}
