//! End-to-end integration tests for `raivo-ocr-worker`:
//! 1. Parallel CPU `scan` triage separating born-digital PDFs from scanned PDFs into `ocr_queue.jsonl`
//!    (+ immediate born-digital `.rbk` emission).
//! 2. Live loopback OpenAI Vision (`vLLM` / `olmOCR`) batch worker with token `logprobs` calibration,
//!    low-OCR Tier 3 scan archival (`tier3_facsimiles/<ab>/<scan_sha>.png`), BEP 52 BitTorrent v2
//!    archival torrent creation (`tier3_facsimile_infohash`), crash-safe checkpoint resume (0 repeat
//!    HTTP calls), AND live 1-click Tier 3 facsimile verification in `ReaderEngine`!
//! 3. Hybrid PDF handling: preserves born-digital pages untouched and sends ONLY scanned pages to VLM.
//! 4. Live loopback `mineru-api` + `docling-api` backends extracting cropped Tier 2 figures into
//!    `GlobalAssetPool`, packing emitted `.rbk` books into `.rpk` solid packs, AND verifying 1-click
//!    Tier 2 figure hydration in `ReaderEngine`!
//! 5. Offline `import-ocr` batch conversion of multi-doc olmOCR Dolma `.jsonl` + MinerU `content_list.json`
//!    (with local cropped figures + matched source PDF Tier 3 scan linking).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use canonical_ir::{decode_rbook, ingest_book_file, Block};
use corpus_pack::{build_rpk_file, GlobalAssetPool, RpkBuildOptions, RpkReader};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use ocr_worker::{
    encode_png, run_import_ocr, run_ocr_batch, run_scan, ImportOcrOptions, OcrBackend, PdfRenderer,
    PromptPreset, RunOptions, ScanOptions, ScanQueueEntry, VlmClientConfig,
};
use reader_core::ReaderEngine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

// ============================================================================
// Synthetic PDF Builders (Genuine Born-Digital, Raster-Scanned, and Hybrid)
// ============================================================================

fn build_born_digital_pdf(title: &str, author: &str, page_texts: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");

    let mut page_ids = Vec::new();
    let mut obj_id = 3u32;
    let mut page_entries: Vec<(u32, u32, String)> = Vec::new();
    for text in page_texts {
        let page_id = obj_id;
        let content_id = obj_id + 1;
        obj_id += 2;
        page_ids.push(page_id);
        page_entries.push((page_id, content_id, (*text).to_owned()));
    }
    let font_id = obj_id;
    let info_id = obj_id + 1;

    let kids = page_ids
        .iter()
        .map(|id| format!("{id} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");

    out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    out.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {} >>\nendobj\n",
            page_ids.len()
        )
        .as_bytes(),
    );

    for (page_id, content_id, text) in page_entries {
        let escaped = text.replace('\\', "\\\\").replace('(', "\\(").replace(')', "\\)");
        let stream = format!("BT /F1 12 Tf 72 720 Td ({escaped}) Tj ET\n");
        out.extend_from_slice(
            format!(
                "{page_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {font_id} 0 R >> >> /Contents {content_id} 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "{content_id} 0 obj\n<< /Length {} >>\nstream\n{stream}endstream\nendobj\n",
                stream.len()
            )
            .as_bytes(),
        );
    }

    out.extend_from_slice(
        format!("{font_id} 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n")
            .as_bytes(),
    );
    out.extend_from_slice(
        format!("{info_id} 0 obj\n<< /Title ({title}) /Author ({author}) >>\nendobj\n").as_bytes(),
    );
    out.extend_from_slice(b"%%EOF\n");
    out
}

/// Builds a genuine raster-scanned PDF where each page draws a `/FlateDecode` RGB `/Subtype /Image`
/// XObject and has ZERO extractable `BT..ET` text (so `ingest_pdf_bytes` sets `needs_vlm_ocr: true`
/// AND `PdfRenderer::Embedded` extracts real, distinct per-page PNG scans).
fn build_scanned_pdf(title: &str, author: &str, page_colors: &[[u8; 3]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");

    let mut obj_id = 3u32;
    let mut page_specs = Vec::new();
    for (idx, rgb) in page_colors.iter().enumerate() {
        let page_id = obj_id;
        let content_id = obj_id + 1;
        let img_id = obj_id + 2;
        obj_id += 3;
        page_specs.push((page_id, content_id, img_id, idx, *rgb));
    }
    let info_id = obj_id;
    let kids = page_specs
        .iter()
        .map(|(pid, _, _, _, _)| format!("{pid} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");

    out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    out.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {} >>\nendobj\n",
            page_specs.len()
        )
        .as_bytes(),
    );

    let (w, h) = (16u32, 16u32);
    for (page_id, content_id, img_id, idx, rgb) in page_specs {
        let mut raw_rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                raw_rgb.push(rgb[0].wrapping_add((x as u8).wrapping_mul(3)));
                raw_rgb.push(rgb[1].wrapping_add((y as u8).wrapping_mul(5)));
                raw_rgb.push(rgb[2].wrapping_add(idx as u8));
            }
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw_rgb).unwrap();
        let compressed = enc.finish().unwrap();

        let draw_stream = b"q 612 0 0 792 0 0 cm /Im0 Do Q\n";
        out.extend_from_slice(
            format!(
                "{page_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im0 {img_id} 0 R >> >> /Contents {content_id} 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "{content_id} 0 obj\n<< /Length {} >>\nstream\n",
                draw_stream.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(draw_stream);
        out.extend_from_slice(b"endstream\nendobj\n");

        out.extend_from_slice(
            format!(
                "{img_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
                compressed.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&compressed);
        out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    out.extend_from_slice(
        format!("{info_id} 0 obj\n<< /Title ({title}) /Author ({author}) >>\nendobj\n").as_bytes(),
    );
    out.extend_from_slice(b"%%EOF\n");
    out
}

/// Builds a 2-page hybrid PDF: Page 1 is born-digital text; Page 2 is an image-only scan.
fn build_hybrid_pdf(title: &str, page1_text: &str, page2_rgb: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");
    out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>\nendobj\n");

    let escaped = page1_text
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)");
    let stream1 = format!("BT /F1 12 Tf 72 720 Td ({escaped}) Tj ET\n");
    out.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 8 0 R >> >> /Contents 4 0 R >>\nendobj\n",
    );
    out.extend_from_slice(
        format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{stream1}endstream\nendobj\n",
            stream1.len()
        )
        .as_bytes(),
    );

    let (w, h) = (12u32, 12u32);
    let mut raw_rgb = Vec::with_capacity((w * h * 3) as usize);
    for _ in 0..(w * h) {
        raw_rgb.extend_from_slice(&page2_rgb);
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&raw_rgb).unwrap();
    let compressed = enc.finish().unwrap();

    let draw_stream = b"q 612 0 0 792 0 0 cm /Im0 Do Q\n";
    out.extend_from_slice(
        b"5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im0 7 0 R >> >> /Contents 6 0 R >>\nendobj\n",
    );
    out.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} >>\nstream\n",
            draw_stream.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(draw_stream);
    out.extend_from_slice(b"endstream\nendobj\n");
    out.extend_from_slice(
        format!(
            "7 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            compressed.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(&compressed);
    out.extend_from_slice(b"\nendstream\nendobj\n");
    out.extend_from_slice(
        b"8 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
    );
    out.extend_from_slice(format!("9 0 obj\n<< /Title ({title}) >>\nendobj\n").as_bytes());
    out.extend_from_slice(b"%%EOF\n");
    out
}

// ============================================================================
// Loopback HTTP Servers (Mock VLM Endpoint + Static Output Mirror)
// ============================================================================

struct MockJsonHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockJsonHttpServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &Value, usize) -> (u16, Value) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let stop_clone = Arc::clone(&stop);
        let calls_clone = Arc::clone(&calls);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        if let Some((path, body_bytes)) = read_http_request(&mut stream) {
                            let call_num = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
                            let req_json: Value =
                                serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                            let (status, resp_json) = handler(&path, &req_json, call_num);
                            let payload = serde_json::to_vec(&resp_json).unwrap();
                            let reason = if status == 200 { "OK" } else { "Error" };
                            let hdr = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(&payload);
                            let _ = stream.flush();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            calls,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Drop for MockJsonHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 8 * 1024 * 1024 {
            return None;
        }
    };

    let headers_str = String::from_utf8_lossy(&buf[..header_end]);
    let path = headers_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_owned();

    let mut content_len = 0usize;
    for line in headers_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }

    while buf.len() < header_end + content_len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_end = (header_end + content_len).min(buf.len());
    Some((path, buf[header_end..body_end].to_vec()))
}

struct StaticFileServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StaticFileServer {
    fn start(root: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let rel = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .split('?')
                                .next()
                                .unwrap_or("/")
                                .trim_start_matches('/');
                            let target = root.join(rel);
                            if target.is_file() {
                                let body = fs::read(&target).unwrap_or_default();
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(&body);
                            } else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for StaticFileServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn scan_triages_born_digital_vs_scanned_pdfs_and_emits_queue() {
    let tmp = tempdir().unwrap();
    let in_dir = tmp.path().join("pdfs");
    let out_dir = tmp.path().join("scan_out");
    fs::create_dir_all(&in_dir).unwrap();

    let born_pdf = build_born_digital_pdf(
        "Digital Treatise on Information Theory",
        "Claude Shannon",
        &[
            "Chapter One introduces entropy as the fundamental lower bound on lossless source coding for discrete memoryless sources.",
            "Chapter Two analyzes noisy channel capacity and demonstrates reliable transmission below capacity.",
        ],
    );
    let scanned_pdf = build_scanned_pdf(
        "Archival Facsimile of 1924 Optics Monograph",
        "A. Sommerfeld",
        &[[200, 40, 40], [40, 200, 40], [40, 40, 200]],
    );

    let born_sha = hex::encode(Sha256::digest(&born_pdf));
    let scanned_sha = hex::encode(Sha256::digest(&scanned_pdf));

    fs::write(in_dir.join("digital_treatise.pdf"), &born_pdf).unwrap();
    fs::write(in_dir.join("scanned_optics_1924.pdf"), &scanned_pdf).unwrap();

    let report = run_scan(&ScanOptions {
        input_dir: in_dir,
        output_dir: out_dir.clone(),
        emit_born_digital: true,
        include_hybrid: true,
        workers: 2,
    })
    .unwrap();

    assert_eq!(report.total_pdfs_scanned, 2);
    assert_eq!(report.born_digital_pdfs, 1);
    assert_eq!(report.scanned_or_hybrid_pdfs, 1);
    assert_eq!(report.queued_pdfs, 1);
    assert_eq!(report.queued_scanned_pages, 3);
    assert_eq!(report.born_digital_rbk_emitted, 1);
    assert_eq!(report.failed_pdfs, 0);

    // Born-digital PDF was emitted straight to `books/<sha>.rbk` without needing a GPU!
    let born_rbk_path = out_dir.join("books").join(format!("{born_sha}.rbk"));
    assert!(born_rbk_path.is_file());
    let decoded_born = decode_rbook(&fs::read(&born_rbk_path).unwrap()).unwrap();
    assert!(!decoded_born.provenance.needs_vlm_ocr);
    assert_eq!(decoded_born.metadata.title, "Digital Treatise on Information Theory");

    // `ocr_queue.jsonl` contains ONLY the scanned PDF with accurate page counts.
    let queue_text = fs::read_to_string(&report.queue_path).unwrap();
    let entries: Vec<ScanQueueEntry> = queue_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].source_sha256, scanned_sha);
    assert_eq!(entries[0].total_pages, 3);
    assert_eq!(entries[0].scanned_pages, 3);
    assert!(entries[0].needs_vlm_ocr);
}

#[test]
fn openai_vision_vllm_batch_with_logprobs_low_ocr_tier3_resume_and_reader_engine_peek() {
    let tmp = tempdir().unwrap();
    let pdf_dir = tmp.path().join("scanned_pdfs");
    let out_dir = tmp.path().join("ocr_out");
    fs::create_dir_all(&pdf_dir).unwrap();

    let scanned_pdf = build_scanned_pdf(
        "Relativistic Electrodynamics 1919",
        "H. Weyl",
        &[[180, 60, 60], [60, 120, 210]],
    );
    let pdf_sha = hex::encode(Sha256::digest(&scanned_pdf));
    let pdf_path = pdf_dir.join("weyl_1919.pdf");
    fs::write(&pdf_path, &scanned_pdf).unwrap();

    // Live mock vLLM / OpenAI Vision server returning:
    // - Page 1: crisp high-confidence prose + display LaTeX math + GFM table + high logprobs
    // - Page 2: low-confidence dense manuscript page (confidence 54 + low logprobs -> Tier 3 scan!)
    let vlm_server = MockJsonHttpServer::start(|path, req, _call_num| {
        assert_eq!(path, "/v1/chat/completions");
        let content_arr = req["messages"][0]["content"].as_array().unwrap();
        let prompt_txt = content_arr[0]["text"].as_str().unwrap();
        let img_url = content_arr[1]["image_url"]["url"].as_str().unwrap();
        assert!(
            img_url.starts_with("data:image/png;base64,"),
            "expected base64 PNG page image in OpenAI Vision request"
        );

        if prompt_txt.contains("page 1") {
            let structured = json!({
                "primary_language": "en",
                "print_page_label": "1",
                "is_rotation_valid": true,
                "is_diagram": false,
                "ocr_confidence": 97,
                "natural_text": "# Relativistic Field Equations\n\nEnergy and mass are equivalent under Lorentz invariance.\n\n$$\nE = mc^2\n$$\n\n| Symbol | Meaning |\n| --- | --- |\n| E | Rest energy |\n| c | Speed of light |"
            });
            (
                200,
                json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": structured.to_string() },
                        "logprobs": { "content": [ { "logprob": -0.02 }, { "logprob": -0.03 } ] }
                    }]
                }),
            )
        } else {
            let structured = json!({
                "primary_language": "en",
                "print_page_label": "2",
                "is_rotation_valid": true,
                "is_diagram": false,
                "ocr_confidence": 54,
                "reason": "dense_math_table",
                "natural_text": "Faded handwritten marginal tensor contraction notes from the 1919 archival plate."
            });
            (
                200,
                json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": structured.to_string() },
                        "logprobs": { "content": [ { "logprob": -0.60 }, { "logprob": -0.55 } ] }
                    }]
                }),
            )
        }
    });

    let opts = RunOptions {
        input_dir: Some(pdf_dir.clone()),
        queue_path: None,
        output_dir: out_dir.clone(),
        vlm: VlmClientConfig {
            backend: OcrBackend::OpenaiVision,
            endpoint: format!("{}/v1", vlm_server.base_url()),
            model: "allenai/olmOCR-7B-0225-preview".to_owned(),
            api_key: None,
            prompt_preset: PromptPreset::RaivoStructured,
            temperature: 0.0,
            max_tokens: 2048,
            request_logprobs: true,
            timeout_secs: 30,
            max_retries: 1,
        },
        renderer: PdfRenderer::Embedded,
        dpi: 150,
        min_confidence: 85,
        ocr_all_pages: false,
        include_born_digital: true,
        max_pages_per_pdf: None,
        doc_workers: 1,
        page_concurrency: 2,
        build_tier3_torrents: true,
        force: false,
        skip_errors: false,
    };

    let report1 = run_ocr_batch(&opts).unwrap();
    assert_eq!(report1.books_completed, 1);
    assert_eq!(report1.books_resumed_from_checkpoint, 0);
    assert_eq!(report1.total_pages_ocr, 2);
    assert_eq!(report1.low_ocr_facsimiles_saved, 1);
    assert_eq!(report1.tier3_torrents_built, 1);
    assert_eq!(vlm_server.call_count(), 2);

    // Verify emitted `.rbk` contents, provenance, Tier 3 v2 infohash, and low-OCR page pointer.
    let rbk_path = out_dir.join("books").join(format!("{pdf_sha}.rbk"));
    assert!(rbk_path.is_file());
    let book = decode_rbook(&fs::read(&rbk_path).unwrap()).unwrap();
    assert!(!book.provenance.needs_vlm_ocr);
    assert_eq!(book.provenance.source_sha256.as_deref(), Some(pdf_sha.as_str()));
    assert_eq!(book.provenance.source_byte_len, scanned_pdf.len() as u64);
    assert!(book
        .provenance
        .tier3_facsimile_infohash
        .as_deref()
        .is_some_and(|ih| ih.starts_with("btmh:1220") && ih.len() == 73));
    assert!(out_dir
        .join("tier3_facsimiles/torrents")
        .join(format!("{pdf_sha}.v2.torrent"))
        .is_file());

    // Math block + table preserved in Tier 1 AST.
    let has_math = book
        .chapters
        .iter()
        .flat_map(|c| &c.blocks)
        .any(|b| matches!(b, Block::MathBlock { source, .. } if source.contains("E = mc^2")));
    let has_table = book
        .chapters
        .iter()
        .flat_map(|c| &c.blocks)
        .any(|b| matches!(b, Block::Table { .. }));
    assert!(has_math, "expected LaTeX MathBlock in canonical AST");
    assert!(has_table, "expected GFM Table in canonical AST");

    // Low-OCR Page 2 linked to exact Tier 3 content-addressed PNG on disk!
    assert_eq!(book.facsimile_fallbacks.len(), 1);
    let fb = &book.facsimile_fallbacks[0];
    assert_eq!(fb.page_number, 2);
    assert_eq!(fb.confidence, 54);
    assert_eq!(fb.reason, "dense_math_table");
    let scan_sha = fb.facsimile_asset_sha256.as_ref().expect("expected Tier 3 scan sha256");
    let scan_path = out_dir
        .join("tier3_facsimiles")
        .join(&scan_sha[..2])
        .join(format!("{scan_sha}.png"));
    assert!(scan_path.is_file(), "expected Tier 3 scan at {}", scan_path.display());
    let scan_bytes = fs::read(&scan_path).unwrap();
    assert_eq!(hex::encode(Sha256::digest(&scan_bytes)), *scan_sha);

    // Crash-recovery resume test: running `run_ocr_batch` again makes ZERO HTTP calls!
    let report2 = run_ocr_batch(&opts).unwrap();
    assert_eq!(report2.books_completed, 1);
    assert_eq!(report2.books_resumed_from_checkpoint, 1);
    assert_eq!(
        vlm_server.call_count(),
        2,
        "resumed run must not re-call VLM endpoint"
    );

    // End-to-end ReaderEngine interoperability: serve `ocr_out` over HTTP and fetch Page 2 scan!
    let mirror = StaticFileServer::start(out_dir.clone());
    let reader_dir = tmp.path().join("reader_app");
    let engine = ReaderEngine::open(&reader_dir, true).unwrap();
    let imported = engine
        .import_local_book(&rbk_path, None, None, None, None)
        .unwrap();
    let fetched = engine
        .fetch_tier3_facsimile_page(
            Some(&imported.file_sha256),
            None,
            None,
            2,
            &[],
            &[mirror.base_url()],
        )
        .unwrap();
    assert_eq!(fetched.page_number, 2);
    assert_eq!(fetched.kind, "image");
    assert_eq!(fetched.mime_type, "image/png");
    assert_eq!(fetched.source_tier, "tier3-http-mirror");
    let decoded_scan = base64::engine::general_purpose::STANDARD
        .decode(&fetched.data_base64)
        .unwrap();
    assert_eq!(decoded_scan, scan_bytes);
}

#[test]
fn hybrid_pdf_preserves_born_digital_pages_and_only_ocrs_scanned_pages() {
    let tmp = tempdir().unwrap();
    let pdf_dir = tmp.path().join("hybrid");
    let out_dir = tmp.path().join("hybrid_out");
    fs::create_dir_all(&pdf_dir).unwrap();

    let hybrid_pdf = build_hybrid_pdf(
        "Hybrid Monograph With Scanned Plate",
        "Page One is completely crisp born-digital text that must never waste GPU tokens on VLM OCR.",
        [90, 140, 220],
    );
    let pdf_sha = hex::encode(Sha256::digest(&hybrid_pdf));
    fs::write(pdf_dir.join("hybrid.pdf"), &hybrid_pdf).unwrap();

    let vlm_server = MockJsonHttpServer::start(|_path, req, _call| {
        let content_arr = req["messages"][0]["content"].as_array().unwrap();
        let prompt = content_arr[0]["text"].as_str().unwrap();
        let img_url = content_arr[1]["image_url"]["url"].as_str().unwrap();
        assert!(
            prompt.contains("natural_text"),
            "expected olmOCR prompt preset, got: {prompt}"
        );
        assert!(
            img_url.starts_with("data:image/png;base64,"),
            "expected rendered scanned page 2 PNG data URI"
        );
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "---\nprimary_language: en\nis_rotation_valid: true\nocr_confidence: 93\n---\n\nScanned Appendix Plate transcribed cleanly via olmOCR."
                    }
                }]
            }),
        )
    });

    let report = run_ocr_batch(&RunOptions {
        input_dir: Some(pdf_dir),
        queue_path: None,
        output_dir: out_dir.clone(),
        vlm: VlmClientConfig {
            backend: OcrBackend::OpenaiVision,
            endpoint: vlm_server.base_url(),
            model: "olmocr-2".to_owned(),
            api_key: None,
            prompt_preset: PromptPreset::Olmocr,
            temperature: 0.0,
            max_tokens: 1024,
            request_logprobs: false,
            timeout_secs: 30,
            max_retries: 0,
        },
        renderer: PdfRenderer::Embedded,
        dpi: 150,
        min_confidence: 85,
        ocr_all_pages: false,
        include_born_digital: true,
        max_pages_per_pdf: None,
        doc_workers: 1,
        page_concurrency: 2,
        build_tier3_torrents: false,
        force: false,
        skip_errors: false,
    })
    .unwrap();

    assert_eq!(vlm_server.call_count(), 1, "only the 1 scanned page should hit GPU");
    assert_eq!(report.total_pages_ocr, 1);
    assert_eq!(report.total_pages_processed, 2);

    let rbk = decode_rbook(&fs::read(out_dir.join("books").join(format!("{pdf_sha}.rbk"))).unwrap())
        .unwrap();
    let full_text = format!("{:?}", rbk.chapters);
    assert!(full_text.contains("completely crisp born-digital text"));
    assert!(full_text.contains("Scanned Appendix Plate transcribed cleanly"));
}

#[test]
fn mineru_and_docling_backends_extract_tier2_figures_pack_rpk_and_hydrate_in_reader() {
    let tmp = tempdir().unwrap();
    let mineru_in = tmp.path().join("mineru_in");
    let docling_in = tmp.path().join("docling_in");
    let out_dir = tmp.path().join("shared_out");
    fs::create_dir_all(&mineru_in).unwrap();
    fs::create_dir_all(&docling_in).unwrap();

    // Empty `/Info /Title` on `pdf_a` simulates a raw archival scan -> MinerU's title is adopted.
    // Populated `/Info /Title` on `pdf_b` verifies PDF catalog metadata is preserved.
    let pdf_a = build_scanned_pdf("", "P. Dirac", &[[220, 80, 40]]);
    let pdf_b = build_scanned_pdf("Docling Fluid Dynamics", "L. Landau", &[[40, 180, 140]]);
    let sha_a = hex::encode(Sha256::digest(&pdf_a));
    let sha_b = hex::encode(Sha256::digest(&pdf_b));
    fs::write(mineru_in.join("dirac.pdf"), &pdf_a).unwrap();
    fs::write(docling_in.join("landau.pdf"), &pdf_b).unwrap();

    // Generate two distinct genuine PNG figures returned by MinerU & Docling.
    let fig_a_png = encode_png(4, 4, 2, &[255, 0, 0].repeat(16));
    let fig_b_png = encode_png(4, 4, 2, &[0, 0, 255].repeat(16));
    let fig_a_sha = hex::encode(Sha256::digest(&fig_a_png));
    let fig_b_sha = hex::encode(Sha256::digest(&fig_b_png));
    let fig_a_b64 = base64::engine::general_purpose::STANDARD.encode(&fig_a_png);
    let fig_b_b64 = base64::engine::general_purpose::STANDARD.encode(&fig_b_png);

    let mineru_server = MockJsonHttpServer::start(move |path, req, _| {
        assert_eq!(path, "/pdf_parse");
        assert!(req["pdf_base64"].as_str().is_some_and(|s| !s.is_empty()));
        (
            200,
            json!({
                "title": "Principles of Quantum Mechanics",
                "language": "en",
                "content_list": [
                    { "type": "text", "text_level": 1, "text": "The Superposition Principle", "page_idx": 0, "score": 0.98 },
                    { "type": "text", "text": "Quantum states form a complex Hilbert space.", "page_idx": 0, "score": 0.96 },
                    { "type": "equation", "text": "\\hat{H}|\\psi\\rangle = E|\\psi\\rangle", "page_idx": 0, "score": 0.95 },
                    { "type": "image", "img_path": "images/fig1.png", "img_caption": ["Figure 1: Interferometer diagram"], "page_idx": 0, "score": 0.97 }
                ],
                "images": {
                    "images/fig1.png": fig_a_b64
                }
            }),
        )
    });

    let docling_server = MockJsonHttpServer::start(move |path, req, _| {
        assert_eq!(path, "/v1/convert/source");
        assert_eq!(req["sources"][0]["kind"], "file");
        (
            200,
            json!({
                "document": {
                    "title": "Fluid Mechanics",
                    "language": "en",
                    "pages": [{
                        "page_number": 1,
                        "confidence": 95,
                        "markdown": "# Ideal Fluids\n\nEuler's equation governs inviscid momentum conservation.",
                        "figures": [{
                            "alt": "Vortex sheet",
                            "caption": "Figure 2: Kelvin-Helmholtz instability",
                            "image_base64": fig_b_b64,
                            "original_name": "vortex.png"
                        }]
                    }]
                }
            }),
        )
    });

    let rep_a = run_ocr_batch(&RunOptions {
        input_dir: Some(mineru_in),
        queue_path: None,
        output_dir: out_dir.clone(),
        vlm: VlmClientConfig {
            backend: OcrBackend::MineruApi,
            endpoint: mineru_server.base_url(),
            model: String::new(),
            api_key: None,
            prompt_preset: PromptPreset::RaivoStructured,
            temperature: 0.0,
            max_tokens: 1024,
            request_logprobs: false,
            timeout_secs: 30,
            max_retries: 0,
        },
        renderer: PdfRenderer::Embedded,
        dpi: 150,
        min_confidence: 85,
        ocr_all_pages: false,
        include_born_digital: true,
        max_pages_per_pdf: None,
        doc_workers: 1,
        page_concurrency: 1,
        build_tier3_torrents: false,
        force: false,
        skip_errors: false,
    })
    .unwrap();
    assert_eq!(rep_a.books_completed, 1);
    assert_eq!(rep_a.tier2_unique_assets, 1);

    let rep_b = run_ocr_batch(&RunOptions {
        input_dir: Some(docling_in),
        queue_path: None,
        output_dir: out_dir.clone(),
        vlm: VlmClientConfig {
            backend: OcrBackend::DoclingApi,
            endpoint: docling_server.base_url(),
            model: String::new(),
            api_key: None,
            prompt_preset: PromptPreset::RaivoStructured,
            temperature: 0.0,
            max_tokens: 1024,
            request_logprobs: false,
            timeout_secs: 30,
            max_retries: 0,
        },
        renderer: PdfRenderer::Embedded,
        dpi: 150,
        min_confidence: 85,
        ocr_all_pages: false,
        include_born_digital: true,
        max_pages_per_pdf: None,
        doc_workers: 1,
        page_concurrency: 1,
        build_tier3_torrents: false,
        force: false,
        skip_errors: false,
    })
    .unwrap();
    assert_eq!(rep_b.books_completed, 1);
    assert_eq!(rep_b.tier2_unique_assets, 2);

    // Verify both Tier 2 figures exist in GlobalAssetPool.
    let pool = GlobalAssetPool::open(out_dir.join("tier2_assets")).unwrap();
    assert_eq!(pool.get_asset(&fig_a_sha).unwrap().unwrap().bytes, fig_a_png);
    assert_eq!(pool.get_asset(&fig_b_sha).unwrap().unwrap().bytes, fig_b_png);

    // Verify `ingest_book_file` cleanly passes `.rbk` files straight into `.rpk` solid packing!
    let rbk_a_path = out_dir.join("books").join(format!("{sha_a}.rbk"));
    let rbk_b_path = out_dir.join("books").join(format!("{sha_b}.rbk"));
    let book_a = ingest_book_file(&rbk_a_path, None, None).unwrap().book;
    let book_b = ingest_book_file(&rbk_b_path, None, None).unwrap().book;
    assert_eq!(book_a.assets.len(), 1);
    assert_eq!(book_a.assets[0].sha256, fig_a_sha);
    assert_eq!(book_b.assets.len(), 1);
    assert_eq!(book_b.assets[0].sha256, fig_b_sha);

    let rpk_path = tmp.path().join("physics.rpk");
    let rpk_stats = build_rpk_file(
        &rpk_path,
        vec![book_a.clone(), book_b.clone()],
        &RpkBuildOptions {
            piece_length: 65_536,
            max_books_per_frame: 8,
            zstd_level: 3,
            use_zstd_dict: false,
            enable_edition_deltas: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rpk_stats.index.stats.book_count, 2);
    let mut reader = RpkReader::open(&rpk_path).unwrap();
    assert_eq!(
        reader.read_book_by_edition_id(&book_a.edition_id).unwrap().metadata.title,
        "Principles of Quantum Mechanics"
    );
    assert_eq!(
        reader.read_book_by_edition_id(&book_b.edition_id).unwrap().metadata.title,
        "Docling Fluid Dynamics"
    );

    // Verify 1-click Tier 2 figure hydration in ReaderEngine against `ocr_out` mirror!
    let mirror = StaticFileServer::start(out_dir.clone());
    let reader_dir = tmp.path().join("reader_t2");
    let engine = ReaderEngine::open(&reader_dir, true).unwrap();
    let imported = engine
        .import_local_book(&rbk_a_path, None, None, None, None)
        .unwrap();
    let fetched = engine
        .fetch_tier2_asset(
            &fig_a_sha,
            Some(&imported.file_sha256),
            None,
            None,
            &[],
            &[mirror.base_url()],
        )
        .unwrap();
    assert_eq!(fetched.source_tier, "tier2-http-mirror");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&fetched.data_base64)
            .unwrap(),
        fig_a_png
    );
}

#[test]
fn import_ocr_batch_converts_olmocr_jsonl_and_mineru_with_local_figures_and_pdf_tier3() {
    let tmp = tempdir().unwrap();
    let ocr_dir = tmp.path().join("existing_ocr");
    let pdf_dir = tmp.path().join("source_pdfs");
    let out_dir = tmp.path().join("imported_out");
    fs::create_dir_all(ocr_dir.join("images")).unwrap();
    fs::create_dir_all(&pdf_dir).unwrap();

    // 1. Source PDF matched to MinerU output (has a low-OCR page 1 -> Tier 3 scan auto-extracted!)
    let src_pdf = build_scanned_pdf("Botanical Plates", "C. Linnaeus", &[[50, 190, 90]]);
    let src_pdf_sha = hex::encode(Sha256::digest(&src_pdf));
    fs::write(pdf_dir.join("botany.pdf"), &src_pdf).unwrap();

    let fig_png = encode_png(4, 4, 2, &[20, 180, 60].repeat(16));
    let fig_sha = hex::encode(Sha256::digest(&fig_png));
    fs::write(ocr_dir.join("images/leaf.png"), &fig_png).unwrap();

    let mineru_json = json!([
        { "type": "text", "text_level": 1, "text": "Botanical Plate I", "page_idx": 0, "score": 0.62 },
        { "type": "image", "img_path": "images/leaf.png", "img_caption": ["Leaf venation"], "page_idx": 0, "score": 0.90 }
    ]);
    fs::write(
        ocr_dir.join("botany_content_list.json"),
        serde_json::to_vec_pretty(&mineru_json).unwrap(),
    )
    .unwrap();

    // 2. Multi-document olmOCR Dolma `.jsonl` (2 distinct books in one `.jsonl` stream!)
    let doc1 = json!({
        "id": "olm-001",
        "text": "First Historical Pamphlet\n\nFull text of page one.",
        "metadata": { "Source-File": "pamphlet_a.pdf", "olmocr-version": "0.1.58" },
        "attributes": { "pdf_page_numbers": [[0, 48, 1]] }
    });
    let doc2 = json!({
        "id": "olm-002",
        "text": "Second Archival Memoir\n\nFull text of memoir page one.",
        "metadata": { "Source-File": "memoir_b.pdf", "olmocr-version": "0.1.58" },
        "attributes": { "pdf_page_numbers": [[0, 54, 1]] }
    });
    fs::write(
        ocr_dir.join("olmocr_batch.jsonl"),
        format!("{doc1}\n{doc2}\n"),
    )
    .unwrap();

    let report = run_import_ocr(&ImportOcrOptions {
        input_dir: ocr_dir,
        pdf_dir: Some(pdf_dir),
        output_dir: out_dir.clone(),
        renderer: PdfRenderer::Embedded,
        dpi: 150,
        min_confidence: 85,
        build_tier3_torrents: true,
        force: false,
        skip_errors: false,
    })
    .unwrap();

    // 1 MinerU book + 2 books split out of multi-doc olmOCR JSONL = 3 `.rbk` books!
    assert_eq!(report.total_targets, 3);
    assert_eq!(report.books_completed, 3);
    assert_eq!(report.tier2_unique_assets, 1);
    assert_eq!(report.tier3_torrents_built, 1);

    // Matched MinerU book carries exact PDF SHA-256, Tier 2 local figure, Tier 3 scan, AND v2 torrent!
    let botany_rbk_path = out_dir.join("books").join(format!("{src_pdf_sha}.rbk"));
    assert!(botany_rbk_path.is_file());
    let botany_book = decode_rbook(&fs::read(&botany_rbk_path).unwrap()).unwrap();
    assert_eq!(botany_book.provenance.source_sha256.as_deref(), Some(src_pdf_sha.as_str()));
    assert!(botany_book.provenance.tier3_facsimile_infohash.is_some());
    assert_eq!(botany_book.assets.len(), 1);
    assert_eq!(botany_book.assets[0].sha256, fig_sha);
    assert_eq!(botany_book.facsimile_fallbacks.len(), 1);
    let scan_sha = botany_book.facsimile_fallbacks[0]
        .facsimile_asset_sha256
        .as_ref()
        .expect("low-OCR MinerU page should auto-link Tier 3 scan from --pdf-dir");
    assert!(out_dir
        .join("tier3_facsimiles")
        .join(&scan_sha[..2])
        .join(format!("{scan_sha}.png"))
        .is_file());
}

#[test]
fn import_ocr_blocks_mineru_image_traversal_non_images_and_source_sha256_traversal() {
    let tmp = tempdir().unwrap();
    let ocr_dir = tmp.path().join("ocr_in");
    let images_dir = ocr_dir.join("images");
    let outside_dir = tmp.path().join("outside");
    let out_dir = tmp.path().join("ocr_out");
    fs::create_dir_all(&images_dir).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();

    // Valid PNG inside `images/`
    let valid_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x02\x00\x00\x00\x02\x08\x02\x00\x00\x00\xfd\xd4\x9a\x73".to_vec();
    let valid_sha = hex::encode(Sha256::digest(&valid_png));
    fs::write(images_dir.join("ok.png"), &valid_png).unwrap();

    // Outside PNG (must NOT be read via `../outside/secret.png`, absolute path, or symlink!)
    let outside_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x04\x00\x00\x00\x04\x08\x02\x00\x00\x00SECRET".to_vec();
    let outside_sha = hex::encode(Sha256::digest(&outside_png));
    let outside_png_path = outside_dir.join("secret.png");
    fs::write(&outside_png_path, &outside_png).unwrap();

    // Non-image text secret inside `ocr_dir` (must NOT be ingested as `image/png`!)
    let secret_txt = b"BEGIN PRIVATE KEY fake-secret-payload".to_vec();
    let secret_txt_sha = hex::encode(Sha256::digest(&secret_txt));
    fs::write(ocr_dir.join("secret.txt"), &secret_txt).unwrap();

    let mut mineru_items = vec![
        json!({ "type": "text", "text": "Security Test Document", "text_level": 1, "page_idx": 0 }),
        json!({ "type": "image", "img_path": "images/ok.png", "page_idx": 0 }),
        json!({ "type": "image", "img_path": "../outside/secret.png", "page_idx": 0 }),
        json!({ "type": "image", "img_path": outside_png_path.to_string_lossy(), "page_idx": 0 }),
        json!({ "type": "image", "img_path": "secret.txt", "page_idx": 0 }),
    ];

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_png_path, images_dir.join("sym.png")).unwrap();
        mineru_items.push(json!({ "type": "image", "img_path": "images/sym.png", "page_idx": 0 }));
    }

    fs::write(
        ocr_dir.join("adversarial_content_list.json"),
        serde_json::to_vec(&mineru_items).unwrap(),
    )
    .unwrap();

    // Also include an olmOCR doc with a path-traversal `source_sha256`
    let bad_sha_doc = json!({
        "id": "evil-001",
        "source_sha256": "../../../../tmp/raivo_traversal_pwn",
        "text": "Traversal Test Book\n\nBody text content here.",
        "metadata": { "Source-File": "evil.pdf", "olmocr-version": "0.1.58" },
        "attributes": { "pdf_page_numbers": [[0, 44, 1]] }
    });
    fs::write(
        ocr_dir.join("evil.jsonl"),
        format!("{bad_sha_doc}\n"),
    )
    .unwrap();

    let report = run_import_ocr(&ImportOcrOptions {
        input_dir: ocr_dir,
        pdf_dir: None,
        output_dir: out_dir.clone(),
        renderer: PdfRenderer::Embedded,
        dpi: 150,
        min_confidence: 85,
        build_tier3_torrents: false,
        force: true,
        skip_errors: false,
    })
    .unwrap();

    assert_eq!(report.books_completed, 2);
    assert_eq!(
        report.tier2_unique_assets, 1,
        "only the valid in-tree PNG should be hydrated into Tier 2"
    );

    let pool = corpus_pack::GlobalAssetPool::open(out_dir.join("tier2_assets")).unwrap();
    assert!(pool.get_asset(&valid_sha).unwrap().is_some());
    assert!(pool.get_asset(&outside_sha).unwrap().is_none());
    assert!(pool.get_asset(&secret_txt_sha).unwrap().is_none());

    assert!(
        !std::path::Path::new("/tmp/raivo_traversal_pwn.rbk").exists(),
        "source_sha256 traversal must never escape output_dir/books"
    );
    let books: Vec<_> = fs::read_dir(out_dir.join("books"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(books.len(), 2);
    for entry in books {
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = name.strip_suffix(".rbk").expect("expected .rbk file");
        assert_eq!(stem.len(), 64);
        assert!(stem.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
