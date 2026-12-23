//! PDF page rasterizer & pure-Rust embedded image extractor for VLM-OCR workers.
//!
//! Resolution strategy (`--renderer auto`):
//! 1. `pdftoppm` (Poppler — fast, standard for olmOCR / vLLM workers)
//! 2. `mutool` (MuPDF — high-throughput multi-page rasterizer)
//! 3. `gs` (Ghostscript)
//! 4. `embedded` (Pure-Rust zero-dependency fallback extracting `/Subtype /Image` XObjects
//!    from scanned PDFs — `/DCTDecode` JPEG passthrough and `/FlateDecode` / raw RGB/Grayscale
//!    re-encoded to spec-compliant PNG via `flate2` + `crc32fast`).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use flate2::read::{DeflateDecoder, ZlibDecoder};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use tempfile::tempdir;
use tracing::{debug, warn};

/// PDF-to-image rendering backend selectable via `--renderer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PdfRenderer {
    Auto,
    Pdftoppm,
    Mutool,
    Gs,
    Embedded,
}

/// One rasterized (or extracted) PDF page image ready for Vision-Language OCR and Tier 3 archival.
#[derive(Debug, Clone)]
pub struct RenderedPage {
    /// 1-indexed PDF page number.
    pub page_number: u32,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Detects the best available PDF renderer on this host when [`PdfRenderer::Auto`] is requested.
pub fn resolve_renderer(preferred: PdfRenderer) -> PdfRenderer {
    if preferred != PdfRenderer::Auto {
        return preferred;
    }
    if command_exists("pdftoppm", &["-v"]) {
        return PdfRenderer::Pdftoppm;
    }
    if command_exists("mutool", &["-v"]) {
        return PdfRenderer::Mutool;
    }
    if command_exists("gs", &["--version"]) {
        return PdfRenderer::Gs;
    }
    PdfRenderer::Embedded
}

/// Renders pages from `pdf_path` (at `dpi`, optionally constrained to `only_pages` 1-indexed set)
/// into ordered [`RenderedPage`] buffers.
pub fn render_pdf_pages(
    pdf_path: &Path,
    pdf_bytes: &[u8],
    renderer: PdfRenderer,
    dpi: u32,
    only_pages: Option<&HashSet<u32>>,
    max_pages: Option<u32>,
) -> Result<(Vec<RenderedPage>, PdfRenderer)> {
    let effective = resolve_renderer(renderer);
    let dpi = dpi.clamp(72, 400);

    let res = match effective {
        PdfRenderer::Pdftoppm => render_with_pdftoppm(pdf_path, dpi, only_pages, max_pages),
        PdfRenderer::Mutool => render_with_mutool(pdf_path, dpi, only_pages, max_pages),
        PdfRenderer::Gs => render_with_gs(pdf_path, dpi, only_pages, max_pages),
        PdfRenderer::Embedded | PdfRenderer::Auto => {
            extract_embedded_pdf_page_images(pdf_bytes, only_pages, max_pages)
        }
    };

    match res {
        Ok(pages) if !pages.is_empty() => Ok((pages, effective)),
        Ok(_) if renderer == PdfRenderer::Auto && effective != PdfRenderer::Embedded => {
            warn!(
                pdf = %pdf_path.display(),
                ?effective,
                "external renderer produced 0 pages; falling back to pure-Rust embedded image extractor"
            );
            let fallback = extract_embedded_pdf_page_images(pdf_bytes, only_pages, max_pages)?;
            Ok((fallback, PdfRenderer::Embedded))
        }
        Err(err) if renderer == PdfRenderer::Auto && effective != PdfRenderer::Embedded => {
            warn!(
                pdf = %pdf_path.display(),
                ?effective,
                error = %err,
                "external renderer failed; falling back to pure-Rust embedded image extractor"
            );
            let fallback = extract_embedded_pdf_page_images(pdf_bytes, only_pages, max_pages)?;
            Ok((fallback, PdfRenderer::Embedded))
        }
        other => other.map(|p| (p, effective)),
    }
}

fn command_exists(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

fn safe_cli_input_path(path: &Path) -> std::path::PathBuf {
    use std::path::Component;
    if path.is_relative() {
        let needs_prefix = !matches!(
            path.components().next(),
            Some(Component::CurDir | Component::ParentDir)
        );
        if needs_prefix {
            return Path::new(".").join(path);
        }
    }
    path.to_path_buf()
}

fn render_with_pdftoppm(
    pdf_path: &Path,
    dpi: u32,
    only_pages: Option<&HashSet<u32>>,
    max_pages: Option<u32>,
) -> Result<Vec<RenderedPage>> {
    let dir = tempdir().context("create temp dir for pdftoppm")?;
    let prefix = dir.path().join("page");
    let safe_pdf = safe_cli_input_path(pdf_path);
    let mut cmd = Command::new("pdftoppm");
    cmd.arg("-png").arg("-r").arg(dpi.to_string());
    if let Some(only) = only_pages {
        if let (Some(&min_p), Some(&max_p)) = (only.iter().min(), only.iter().max()) {
            let last = max_pages.map_or(max_p, |cap| max_p.min(cap));
            cmd.arg("-f")
                .arg(min_p.to_string())
                .arg("-l")
                .arg(last.to_string());
        }
    } else if let Some(cap) = max_pages {
        cmd.arg("-f").arg("1").arg("-l").arg(cap.to_string());
    }
    cmd.arg(&safe_pdf).arg(&prefix);

    let out = cmd.output().context("spawn pdftoppm")?;
    if !out.status.success() {
        bail!(
            "pdftoppm exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    collect_rendered_pngs(dir.path(), only_pages, max_pages)
}

fn render_with_mutool(
    pdf_path: &Path,
    dpi: u32,
    only_pages: Option<&HashSet<u32>>,
    max_pages: Option<u32>,
) -> Result<Vec<RenderedPage>> {
    let dir = tempdir().context("create temp dir for mutool")?;
    let pattern = dir.path().join("page-%05d.png");
    let safe_pdf = safe_cli_input_path(pdf_path);
    let mut cmd = Command::new("mutool");
    cmd.arg("draw")
        .arg("-r")
        .arg(dpi.to_string())
        .arg("-o")
        .arg(&pattern)
        .arg(&safe_pdf);
    if let Some(only) = only_pages {
        let mut sorted: Vec<u32> = only
            .iter()
            .copied()
            .filter(|&p| max_pages.is_none_or(|cap| p <= cap))
            .collect();
        sorted.sort_unstable();
        if !sorted.is_empty() {
            let spec = sorted
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            cmd.arg(spec);
        }
    } else if let Some(cap) = max_pages {
        cmd.arg(format!("1-{cap}"));
    }

    let out = cmd.output().context("spawn mutool")?;
    if !out.status.success() {
        bail!(
            "mutool exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    collect_rendered_pngs(dir.path(), only_pages, max_pages)
}

fn render_with_gs(
    pdf_path: &Path,
    dpi: u32,
    only_pages: Option<&HashSet<u32>>,
    max_pages: Option<u32>,
) -> Result<Vec<RenderedPage>> {
    let dir = tempdir().context("create temp dir for gs")?;
    let pattern = dir.path().join("page-%05d.png");
    let safe_pdf = safe_cli_input_path(pdf_path);
    let mut cmd = Command::new("gs");
    cmd.arg("-dNOPAUSE")
        .arg("-dBATCH")
        .arg("-dSAFER")
        .arg("-q")
        .arg("-sDEVICE=png16m")
        .arg(format!("-r{dpi}"))
        .arg(format!("-sOutputFile={}", pattern.display()));
    if let Some(only) = only_pages {
        if let (Some(&min_p), Some(&max_p)) = (only.iter().min(), only.iter().max()) {
            let last = max_pages.map_or(max_p, |cap| max_p.min(cap));
            cmd.arg(format!("-dFirstPage={min_p}"))
                .arg(format!("-dLastPage={last}"));
        }
    } else if let Some(cap) = max_pages {
        cmd.arg("-dFirstPage=1").arg(format!("-dLastPage={cap}"));
    }
    cmd.arg(&safe_pdf);

    let out = cmd.output().context("spawn gs")?;
    if !out.status.success() {
        bail!(
            "gs exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    collect_rendered_pngs(dir.path(), only_pages, max_pages)
}

fn collect_rendered_pngs(
    dir: &Path,
    only_pages: Option<&HashSet<u32>>,
    max_pages: Option<u32>,
) -> Result<Vec<RenderedPage>> {
    let mut numbered: Vec<(u32, Vec<u8>)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let digits: String = stem
            .rsplit('-')
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();
        let Ok(page_num) = digits.parse::<u32>() else {
            continue;
        };
        if let Some(cap) = max_pages {
            if page_num > cap {
                continue;
            }
        }
        if let Some(only) = only_pages {
            if !only.contains(&page_num) {
                continue;
            }
        }
        let bytes = fs::read(&path)?;
        if !bytes.is_empty() {
            numbered.push((page_num, bytes));
        }
    }
    numbered.sort_by_key(|(p, _)| *p);

    Ok(numbered
        .into_iter()
        .map(|(page_number, bytes)| {
            let (width, height) = probe_image_dimensions(&bytes);
            RenderedPage {
                page_number,
                mime_type: infer_image_mime(&bytes).to_owned(),
                bytes,
                width,
                height,
            }
        })
        .collect())
}

// ============================================================================
// Pure-Rust Zero-Dependency Embedded PDF Image Extractor + Spec-Compliant PNG
// ============================================================================

struct RawPdfObject {
    dict_str: String,
    raw_stream: Option<Vec<u8>>,
}

struct DecodedPdfImage {
    mime: String,
    bytes: Vec<u8>,
    width: Option<u32>,
    height: Option<u32>,
}

/// Extracts per-page scanned raster images directly from PDF `/Subtype /Image` XObjects
/// with zero external binaries (`pdftoppm`/`mutool`/`gs`).
///
/// Supports:
/// - `/DCTDecode` JPEG streams (passed through directly as `image/jpeg`)
/// - `/FlateDecode` or uncompressed 8-bit `/DeviceRGB` & `/DeviceGray` streams (re-encoded to PNG)
/// - Embedded PNG/JPEG/WebP streams
pub fn extract_embedded_pdf_page_images(
    pdf_bytes: &[u8],
    only_pages: Option<&HashSet<u32>>,
    max_pages: Option<u32>,
) -> Result<Vec<RenderedPage>> {
    let objects = scan_pdf_objects(pdf_bytes);

    let mut image_objects: BTreeMap<u32, DecodedPdfImage> = BTreeMap::new();
    for (&obj_num, obj) in &objects {
        if !obj.dict_str.contains("/Subtype /Image") && !obj.dict_str.contains("/Subtype/Image") {
            continue;
        }
        let Some(ref raw_stream) = obj.raw_stream else {
            continue;
        };
        if let Some(decoded) = decode_pdf_image_xobject(&obj.dict_str, raw_stream) {
            image_objects.insert(obj_num, decoded);
        }
    }

    if image_objects.is_empty() {
        bail!("no extractable /Subtype /Image XObjects found in PDF (install pdftoppm or mutool for vector/JBIG2/CCITT pages)");
    }

    // Map ordered `/Type /Page` objects to their referenced `/Subtype /Image` XObject(s).
    let page_objs: Vec<&RawPdfObject> = objects
        .values()
        .filter(|obj| is_pdf_page_dict(&obj.dict_str))
        .collect();

    let mut pages: Vec<RenderedPage> = Vec::new();
    if !page_objs.is_empty() {
        for (idx, page_obj) in page_objs.iter().enumerate() {
            let page_number = (idx + 1) as u32;
            if let Some(cap) = max_pages {
                if page_number > cap {
                    break;
                }
            }
            if let Some(only) = only_pages {
                if !only.contains(&page_number) {
                    continue;
                }
            }
            let refs = extract_indirect_refs(&page_obj.dict_str);
            // Collect direct image refs AND refs inside indirect `/Resources` / `/XObject` dicts.
            let mut candidate_imgs: Vec<u32> = Vec::new();
            for r in &refs {
                if image_objects.contains_key(r) {
                    candidate_imgs.push(*r);
                } else if let Some(ref_obj) = objects.get(r) {
                    for sub_r in extract_indirect_refs(&ref_obj.dict_str) {
                        if image_objects.contains_key(&sub_r) && !candidate_imgs.contains(&sub_r) {
                            candidate_imgs.push(sub_r);
                        }
                    }
                }
            }
            // Pick the largest image XObject on this page (full-page scan vs small watermark/logo).
            let best_img_id = candidate_imgs
                .into_iter()
                .max_by_key(|id| image_objects.get(id).map_or(0, |img| img.bytes.len()));

            if let Some(img_id) = best_img_id {
                if let Some(img) = image_objects.get(&img_id) {
                    pages.push(RenderedPage {
                        page_number,
                        mime_type: img.mime.clone(),
                        bytes: img.bytes.clone(),
                        width: img.width,
                        height: img.height,
                    });
                }
            }
        }
    }

    // Fallback: if `/Type /Page` dicts didn't reference image XObjects directly (e.g. ObjStm),
    // treat each `/Subtype /Image` XObject in ascending object-ID order as a scanned page.
    if pages.is_empty() {
        debug!(
            images = image_objects.len(),
            "mapping PDF image XObjects sequentially as scanned pages"
        );
        for (idx, (_, img)) in image_objects.into_iter().enumerate() {
            let page_number = (idx + 1) as u32;
            if let Some(cap) = max_pages {
                if page_number > cap {
                    break;
                }
            }
            if let Some(only) = only_pages {
                if !only.contains(&page_number) {
                    continue;
                }
            }
            pages.push(RenderedPage {
                page_number,
                mime_type: img.mime,
                bytes: img.bytes,
                width: img.width,
                height: img.height,
            });
        }
    }

    Ok(pages)
}

fn decode_pdf_image_xobject(dict_str: &str, raw_stream: &[u8]) -> Option<DecodedPdfImage> {
    if raw_stream.is_empty() {
        return None;
    }
    // 1. Direct JPEG (`/DCTDecode` or raw SOI marker `\xFF\xD8\xFF`)
    if dict_str.contains("/DCTDecode")
        || (raw_stream.len() >= 3
            && raw_stream[0] == 0xFF
            && raw_stream[1] == 0xD8
            && raw_stream[2] == 0xFF)
    {
        let (w, h) = probe_image_dimensions(raw_stream);
        let dict_w = parse_pdf_int_field(dict_str, "/Width").or(w);
        let dict_h = parse_pdf_int_field(dict_str, "/Height").or(h);
        return Some(DecodedPdfImage {
            mime: "image/jpeg".to_owned(),
            bytes: raw_stream.to_vec(),
            width: dict_w,
            height: dict_h,
        });
    }

    // 2. Direct PNG magic inside stream
    if raw_stream.starts_with(b"\x89PNG\r\n\x1a\n") {
        let (w, h) = probe_image_dimensions(raw_stream);
        return Some(DecodedPdfImage {
            mime: "image/png".to_owned(),
            bytes: raw_stream.to_vec(),
            width: w,
            height: h,
        });
    }

    // 3. `/FlateDecode` or uncompressed 8-bit RGB/Grayscale pixel buffer -> PNG
    let width = parse_pdf_int_field(dict_str, "/Width")?;
    let height = parse_pdf_int_field(dict_str, "/Height")?;
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return None;
    }
    let bpc = parse_pdf_int_field(dict_str, "/BitsPerComponent").unwrap_or(8);
    if bpc != 8 {
        return None;
    }

    let pixels = if dict_str.contains("/FlateDecode") {
        inflate_pdf_stream(raw_stream)?
    } else if dict_str.contains("/Filter") {
        // Unsupported compressed filter (e.g. /JBIG2Decode, /CCITTFaxDecode, /JPXDecode)
        return None;
    } else {
        raw_stream.to_vec()
    };

    let pixel_count = (width as usize).checked_mul(height as usize)?;
    if dict_str.contains("/DeviceGray") && pixels.len() >= pixel_count {
        let png = encode_png(width, height, 0, &pixels[..pixel_count]);
        return Some(DecodedPdfImage {
            mime: "image/png".to_owned(),
            bytes: png,
            width: Some(width),
            height: Some(height),
        });
    }
    let rgb_len = pixel_count.checked_mul(3)?;
    if pixels.len() >= rgb_len {
        let png = encode_png(width, height, 2, &pixels[..rgb_len]);
        return Some(DecodedPdfImage {
            mime: "image/png".to_owned(),
            bytes: png,
            width: Some(width),
            height: Some(height),
        });
    }
    if pixels.len() >= pixel_count {
        let png = encode_png(width, height, 0, &pixels[..pixel_count]);
        return Some(DecodedPdfImage {
            mime: "image/png".to_owned(),
            bytes: png,
            width: Some(width),
            height: Some(height),
        });
    }
    None
}

/// Encodes an 8-bit grayscale (`color_type = 0`, 1 byte/pixel) or RGB (`color_type = 2`, 3 bytes/pixel)
/// raw buffer into a spec-compliant PNG image using only `flate2` + `crc32fast`.
pub fn encode_png(width: u32, height: u32, color_type: u8, raw_pixels: &[u8]) -> Vec<u8> {
    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        6 => 4,
        _ => 3,
    };
    let w = width as usize;
    let h = height as usize;
    let stride = w.checked_mul(channels).unwrap_or(0);
    let scanline_len = stride.saturating_add(1);
    let total_cap = h.checked_mul(scanline_len).unwrap_or(0);
    let mut scanlines = Vec::with_capacity(total_cap);
    if w > 0 && h > 0 && stride > 0 {
        for row in 0..h {
            scanlines.push(0u8); // PNG filter type 0 (None)
            let start = row.saturating_mul(stride);
            if start < raw_pixels.len() {
                let end = start.saturating_add(stride).min(raw_pixels.len());
                scanlines.extend_from_slice(&raw_pixels[start..end]);
                let copied = end - start;
                if copied < stride {
                    scanlines.resize(scanlines.len() + (stride - copied), 0);
                }
            } else {
                scanlines.resize(scanlines.len() + stride, 0);
            }
        }
    }

    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    let _ = enc.write_all(&scanlines);
    let compressed = enc.finish().unwrap_or_default();

    let mut out = Vec::with_capacity(compressed.len() + 64);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(color_type);
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &compressed);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(chunk_type);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
}

fn inflate_pdf_stream(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut z = ZlibDecoder::new(raw).take(64 * 1024 * 1024);
    if z.read_to_end(&mut out).is_ok() && !out.is_empty() {
        return Some(out);
    }
    let mut out2 = Vec::new();
    let mut d = DeflateDecoder::new(raw).take(64 * 1024 * 1024);
    if d.read_to_end(&mut out2).is_ok() && !out2.is_empty() {
        return Some(out2);
    }
    None
}

fn scan_pdf_objects(bytes: &[u8]) -> BTreeMap<u32, RawPdfObject> {
    let mut map = BTreeMap::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos].is_ascii_digit() {
            let line_start = pos == 0 || matches!(bytes[pos - 1], b'\n' | b'\r' | b' ' | b'\t');
            if line_start {
                if let Some((obj_num, after_obj)) = parse_obj_header(bytes, pos) {
                    if let Some(rel_end) = find_subslice(&bytes[after_obj..], b"endobj") {
                        let body = &bytes[after_obj..after_obj + rel_end];
                        let obj = parse_raw_object(body);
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
    if i == start {
        return None;
    }
    let obj_num: u32 = std::str::from_utf8(&bytes[start..i]).ok()?.parse().ok()?;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let gen_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == gen_start {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i..i + 3) == Some(b"obj")
        && bytes
            .get(i + 3)
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b'<' || *b == b'[')
    {
        Some((obj_num, i + 3))
    } else {
        None
    }
}

fn parse_raw_object(body: &[u8]) -> RawPdfObject {
    if let Some(stream_pos) = find_subslice(body, b"stream") {
        let dict_str = String::from_utf8_lossy(&body[..stream_pos]).into_owned();
        let mut data_start = stream_pos + 6;
        if body.get(data_start) == Some(&b'\r') && body.get(data_start + 1) == Some(&b'\n') {
            data_start += 2;
        } else if matches!(body.get(data_start), Some(b'\n' | b'\r')) {
            data_start += 1;
        }
        let data_end = find_subslice(&body[data_start..], b"endstream")
            .map(|rel| data_start + rel)
            .unwrap_or(body.len());
        let mut raw = &body[data_start..data_end];
        while raw.ends_with(b"\n") || raw.ends_with(b"\r") {
            raw = &raw[..raw.len() - 1];
        }
        RawPdfObject {
            dict_str,
            raw_stream: Some(raw.to_vec()),
        }
    } else {
        RawPdfObject {
            dict_str: String::from_utf8_lossy(body).into_owned(),
            raw_stream: None,
        }
    }
}

fn is_pdf_page_dict(dict: &str) -> bool {
    let has_page = dict.contains("/Type /Page") || dict.contains("/Type/Page");
    if !has_page {
        return false;
    }
    // Exclude `/Type /Pages` (parent page-tree node)
    !dict.contains("/Type /Pages") && !dict.contains("/Type/Pages")
}

fn extract_indirect_refs(dict: &str) -> Vec<u32> {
    let tokens: Vec<&str> = dict
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, '<' | '>' | '[' | ']' | '/'))
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = Vec::new();
    for w in tokens.windows(3) {
        if w[2] == "R" && w[1].chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = w[0].parse::<u32>() {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
    }
    out
}

fn parse_pdf_int_field(dict: &str, key: &str) -> Option<u32> {
    let idx = dict.find(key)?;
    let rest = &dict[idx + key.len()..];
    let trimmed = rest.trim_start();
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Strictly detects image MIME type from magic bytes (`image/png`, `image/jpeg`, `image/webp`,
/// `image/gif`, `image/avif`, `image/jxl`, `image/svg+xml`). Returns `None` for non-image files.
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis")
    {
        Some("image/avif")
    } else if bytes.starts_with(&[0xFF, 0x0A])
        || bytes.starts_with(&[
            0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
        ])
    {
        Some("image/jxl")
    } else if std::str::from_utf8(&bytes[..bytes.len().min(256)])
        .ok()
        .is_some_and(|head| head.to_ascii_lowercase().contains("<svg"))
    {
        Some("image/svg+xml")
    } else {
        None
    }
}

/// Infers image MIME type from magic bytes, defaulting to `image/png`.
pub fn infer_image_mime(bytes: &[u8]) -> &'static str {
    detect_image_mime(bytes).unwrap_or("image/png")
}

/// Probes pixel `(width, height)` from PNG IHDR or JPEG SOF markers.
pub fn probe_image_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (Some(w), Some(h));
    }
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            if matches!(marker, 0xC0..=0xC2) {
                let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
                return (Some(w), Some(h));
            }
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if seg_len < 2 {
                break;
            }
            i += 2 + seg_len;
        }
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::{encode_png, probe_image_dimensions, safe_cli_input_path};
    use std::path::Path;

    #[test]
    fn safe_cli_input_path_prefixes_relative_paths() {
        assert_eq!(safe_cli_input_path(Path::new("-evil.pdf")), Path::new("./-evil.pdf"));
        assert_eq!(safe_cli_input_path(Path::new("@list.pdf")), Path::new("./@list.pdf"));
        assert_eq!(safe_cli_input_path(Path::new("normal.pdf")), Path::new("./normal.pdf"));
        assert_eq!(safe_cli_input_path(Path::new("./safe.pdf")), Path::new("./safe.pdf"));
        assert_eq!(safe_cli_input_path(Path::new("/abs/-ok.pdf")), Path::new("/abs/-ok.pdf"));
    }

    #[test]
    fn encode_png_handles_empty_and_truncated_buffers_without_panic() {
        let empty = encode_png(4, 4, 2, &[]);
        assert_eq!(probe_image_dimensions(&empty), (Some(4), Some(4)));

        let short = encode_png(4, 4, 2, &[1, 2, 3]);
        assert_eq!(probe_image_dimensions(&short), (Some(4), Some(4)));

        let zero = encode_png(0, 0, 2, &[]);
        assert_eq!(probe_image_dimensions(&zero), (Some(0), Some(0)));
    }
}
