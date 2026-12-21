//! Pure-Rust born-digital PDF text extractor & automatic scanned-page detector.
//!
//! Zero external C/C++/Python dependencies:
//! - Decompresses `/FlateDecode` content & `/ToUnicode` CMap streams via `flate2`.
//! - Extracts ordered page text from `BT..ET` operators (`Tj`, `TJ`, `'`, `"`, `Td`, `TD`, `T*`, `Tm`)
//!   with WinAnsi, UTF-16BE, and `/ToUnicode` `beginbfchar` / `beginbfrange` mapping.
//! - Reconstructs clean paragraphs + academic `Block::PageBreak` anchors.
//! - Automatically flags image-only / scanned pages as Tier 3 [`FacsimilePageRef`] fallbacks
//!   (`reason: "scanned_only_page"`, `confidence: 0`) and sets `provenance.needs_vlm_ocr = true`
//!   when >= 40% of pages require external VLM-OCR (`olmOCR`, `MinerU`, `Docling`, `Marker`).

use std::collections::{BTreeMap, HashMap};
use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};

use crate::error::CanonicalError;
use crate::ingest::text::split_blocks_into_chapters;
use crate::ingest::{collapse_whitespace, compute_source_provenance};
use crate::model::{
    Block, BookMetadata, CanonicalBook, FacsimilePageRef, IngestedCanonicalBook, Inline,
    StylePreset, RBOOK_SCHEMA_VERSION,
};

const MAX_INFLATED_STREAM_BYTES: u64 = 16 * 1024 * 1024;
const MIN_BORN_DIGITAL_PAGE_ALNUM: usize = 24;

/// Ingests raw `.pdf` bytes into a [`CanonicalBook`] AST, automatically distinguishing
/// born-digital text pages from scanned raster pages needing external VLM-OCR.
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
    let objects = parse_pdf_objects(bytes);

    // 1. Parse /Info metadata (Title, Author, Subject, CreationDate)
    let (meta_title, meta_author, meta_year) = extract_pdf_info_metadata(&objects);

    // 2. Parse all /ToUnicode CMap streams globally (fallback lookup + per-object map)
    let mut cmaps: HashMap<u32, HashMap<u32, String>> = HashMap::new();
    let mut merged_cmap: HashMap<u32, String> = HashMap::new();
    for (&obj_num, obj) in &objects {
        if let Some(ref stream) = obj.decoded_stream {
            if find_subslice(stream, b"begincmap").is_some()
                || find_subslice(stream, b"beginbfchar").is_some()
                || find_subslice(stream, b"beginbfrange").is_some()
            {
                let parsed = parse_tounicode_cmap(stream);
                if !parsed.is_empty() {
                    for (k, v) in &parsed {
                        merged_cmap.entry(*k).or_insert_with(|| v.clone());
                    }
                    cmaps.insert(obj_num, parsed);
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

    // 4. Locate ordered /Type /Page objects
    let page_objs: Vec<&PdfObject> = objects
        .values()
        .filter(|obj| is_pdf_page_dict(&obj.dict_str))
        .collect();

    struct ExtractedPage {
        page_number: u32,
        text: String,
        has_image_draw: bool,
    }

    let mut pages: Vec<ExtractedPage> = Vec::new();
    if !page_objs.is_empty() {
        for (idx, page_obj) in page_objs.iter().enumerate() {
            let content_refs = extract_contents_refs(&page_obj.dict_str);
            let mut combined_text = String::new();
            let mut has_image_draw = references_any_image(&page_obj.dict_str, &image_obj_nums);

            for obj_id in content_refs {
                if let Some(stream_obj) = objects.get(&obj_id) {
                    if let Some(ref data) = stream_obj.decoded_stream {
                        if stream_draws_image(data) {
                            has_image_draw = true;
                        }
                        let txt = extract_text_from_content_stream(data, &merged_cmap);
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
            });
        }
    } else {
        // Fallback when PDF lacks explicit uncompressed /Type /Page dictionaries (e.g. ObjStm-only PDF)
        let mut page_num = 0u32;
        for obj in objects.values() {
            if let Some(ref data) = obj.decoded_stream {
                if find_subslice(data, b"BT").is_some() && find_subslice(data, b"ET").is_some() {
                    page_num += 1;
                    pages.push(ExtractedPage {
                        page_number: page_num,
                        text: extract_text_from_content_stream(data, &merged_cmap),
                        has_image_draw: stream_draws_image(data),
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
        });
    }

    // 5. Convert extracted pages into canonical Blocks + FacsimilePageRef fallbacks
    let mut blocks: Vec<Block> = Vec::new();
    let mut facsimile_fallbacks: Vec<FacsimilePageRef> = Vec::new();
    let mut scanned_pages = 0usize;
    let total_pages = pages.len();

    for page in &pages {
        let alnum_count = page.text.chars().filter(|c| c.is_alphanumeric()).count();
        let is_scanned = alnum_count < MIN_BORN_DIGITAL_PAGE_ALNUM
            && (page.has_image_draw || alnum_count == 0);

        let page_conf = if is_scanned { 0u8 } else { 98u8 };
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

        for para in reconstruct_pdf_paragraphs(&page.text) {
            blocks.push(Block::Paragraph {
                c: vec![Inline::Text { v: para }],
                align: None,
            });
        }
    }

    let born_digital_pages = total_pages.saturating_sub(scanned_pages);
    let overall_confidence = (born_digital_pages * 100)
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

/// Scans top-level PDF indirect objects (`N M obj ... endobj`) and decompresses `/FlateDecode` streams.
fn parse_pdf_objects(bytes: &[u8]) -> BTreeMap<u32, PdfObject> {
    let mut map = BTreeMap::new();
    let mut pos = 0usize;

    while pos < bytes.len() {
        // Look for `<digits> <digits> obj`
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
        let end_rel = find_subslice(&body[data_start..], b"endstream")
            .unwrap_or(body.len().saturating_sub(data_start));
        let mut raw_stream = &body[data_start..data_start + end_rel];
        while raw_stream.ends_with(b"\n") || raw_stream.ends_with(b"\r") {
            raw_stream = &raw_stream[..raw_stream.len() - 1];
        }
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

fn decode_pdf_stream(dict: &str, raw: &[u8]) -> Option<Vec<u8>> {
    if dict.contains("/FlateDecode") {
        // Try standard zlib wrapper first, then raw deflate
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
        // Skip binary image/DCTDecode/JPXDecode/CCITTFaxDecode streams for text extraction
        None
    } else {
        Some(raw.to_vec())
    }
}

fn is_pdf_page_dict(dict: &str) -> bool {
    let mut offset = 0usize;
    while let Some(rel) = dict[offset..].find("/Type") {
        let pos = offset + rel + 5;
        let rest = dict[pos..].trim_start();
        if let Some(after_page) = rest.strip_prefix("/Page") {
            let next = after_page.bytes().next();
            // Exclude `/Pages` (which has trailing `'s'`)
            if !matches!(next, Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')) {
                return true;
            }
        }
        offset = pos;
    }
    false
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
    // Check for inline image `BI ... ID ... EI` or XObject draw operator ` Do`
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
                if cleaned.len() >= 4 {
                    year = cleaned[..4]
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
        let decoded = decode_pdf_bytes(&raw, None);
        let clean = decoded.trim().to_owned();
        (!clean.is_empty()).then_some(clean)
    } else if rest.starts_with('<') && !rest.starts_with("<<") {
        let (raw, _) = read_pdf_hex_string(rest.as_bytes(), 0)?;
        let decoded = decode_pdf_bytes(&raw, None);
        let clean = decoded.trim().to_owned();
        (!clean.is_empty()).then_some(clean)
    } else {
        None
    }
}

/// Parses PDF `/ToUnicode` CMap `beginbfchar` and `beginbfrange` sections.
fn parse_tounicode_cmap(stream: &[u8]) -> HashMap<u32, String> {
    let text = String::from_utf8_lossy(stream);
    let mut map = HashMap::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let l = lines[i].trim();
        if l.ends_with("beginbfchar") {
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("endbfchar") {
                let hexes = extract_angle_hex_tokens(lines[i]);
                if hexes.len() >= 2 {
                    if let Ok(code) = u32::from_str_radix(&hexes[0], 16) {
                        if let Some(unicode) = decode_hex_utf16be(&hexes[1]) {
                            map.insert(code, unicode);
                        }
                    }
                }
                i += 1;
            }
        } else if l.ends_with("beginbfrange") {
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("endbfrange") {
                let hexes = extract_angle_hex_tokens(lines[i]);
                if hexes.len() >= 3 {
                    if let (Ok(start), Ok(end), Ok(mut dst)) = (
                        u32::from_str_radix(&hexes[0], 16),
                        u32::from_str_radix(&hexes[1], 16),
                        u32::from_str_radix(&hexes[2], 16),
                    ) {
                        let span = end.saturating_sub(start).min(1024);
                        for offset in 0..=span {
                            if let Some(ch) = char::from_u32(dst) {
                                map.insert(start + offset, ch.to_string());
                            }
                            dst = dst.saturating_add(1);
                        }
                    }
                }
                i += 1;
            }
        }
        i += 1;
    }

    map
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

/// Extracts readable UTF-8 text from a PDF page content stream (`BT .. ET` blocks).
fn extract_text_from_content_stream(stream: &[u8], cmap: &HashMap<u32, String>) -> String {
    let cmap_opt = (!cmap.is_empty()).then_some(cmap);
    let mut out = String::new();
    let mut in_text = false;
    let mut pos = 0usize;
    let mut operand_strings: Vec<Vec<u8>> = Vec::new();
    let mut operand_nums: Vec<f64> = Vec::new();

    while pos < stream.len() {
        let b = stream[pos];
        if b.is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        // PDF comment `% ... \n`
        if b == b'%' {
            while pos < stream.len() && !matches!(stream[pos], b'\n' | b'\r') {
                pos += 1;
            }
            continue;
        }
        // Literal string `(...)`
        if b == b'(' {
            if let Some((raw, next)) = read_pdf_literal_string(stream, pos) {
                operand_strings.push(raw);
                pos = next;
                continue;
            }
            pos += 1;
            continue;
        }
        // Hex string `<...>` (not dictionary `<<`)
        if b == b'<' && stream.get(pos + 1) != Some(&b'<') {
            if let Some((raw, next)) = read_pdf_hex_string(stream, pos) {
                operand_strings.push(raw);
                pos = next;
                continue;
            }
            pos += 1;
            continue;
        }
        // Array `[ ... ]` (primarily for `TJ` operator)
        if b == b'[' {
            let (pieces, next) = read_pdf_tj_array(stream, pos);
            pos = next;
            // Peek ahead for `TJ` operator
            let mut p = pos;
            while p < stream.len() && stream[p].is_ascii_whitespace() {
                p += 1;
            }
            if in_text && stream[p..].starts_with(b"TJ") {
                for piece in pieces {
                    match piece {
                        TjPiece::Bytes(raw) => {
                            out.push_str(&decode_pdf_bytes(&raw, cmap_opt));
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
        // Skip dictionary delimiters `<<` / `>>`
        if (b == b'<' && stream.get(pos + 1) == Some(&b'<'))
            || (b == b'>' && stream.get(pos + 1) == Some(&b'>'))
        {
            pos += 2;
            continue;
        }

        // Read token (operator, number, or /Name)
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

        match tok {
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
                    out.push_str(&decode_pdf_bytes(&raw, cmap_opt));
                }
                operand_strings.clear();
                operand_nums.clear();
            }
            "'" | "\"" if in_text => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                if let Some(raw) = operand_strings.pop() {
                    out.push_str(&decode_pdf_bytes(&raw, cmap_opt));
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
                if !tok.starts_with('/') {
                    operand_strings.clear();
                    operand_nums.clear();
                }
            }
        }
    }

    out
}

enum TjPiece {
    Bytes(Vec<u8>),
    Adjust(f64),
}

fn read_pdf_tj_array(stream: &[u8], start: usize) -> (Vec<TjPiece>, usize) {
    let mut pieces = Vec::new();
    let mut pos = start + 1; // after '['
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

fn decode_pdf_bytes(raw: &[u8], cmap: Option<&HashMap<u32, String>>) -> String {
    // UTF-16BE BOM (`FE FF`)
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
    if let Some(map) = cmap {
        let mut out = String::new();
        // Try 2-byte big-endian codes first if the string is even length and maps cleanly
        if raw.len() >= 2 && raw.len().is_multiple_of(2) {
            let mut matched_2b = 0usize;
            let mut tmp = String::new();
            for &pair in raw.as_chunks::<2>().0 {
                let code = u32::from(u16::from_be_bytes(pair));
                if let Some(s) = map.get(&code) {
                    matched_2b += 1;
                    tmp.push_str(s);
                }
            }
            if matched_2b * 2 >= raw.len() / 2 && matched_2b > 0 {
                return tmp;
            }
        }
        for &b in raw {
            if let Some(s) = map.get(&u32::from(b)) {
                out.push_str(s);
            } else {
                out.push(decode_winansi_byte(b));
            }
        }
        return out;
    }
    // Standard WinAnsi / UTF-8 fallback
    if let Ok(utf8) = std::str::from_utf8(raw) {
        return utf8.to_owned();
    }
    raw.iter().copied().map(decode_winansi_byte).collect()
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
            // Re-join soft line-break hyphenation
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
