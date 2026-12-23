//! Resumable parallel batch pipeline for `raivo-ocr-worker`.
//!
//! Provides three core workflows:
//! 1. [`run_scan`]: Fast parallel CPU triage over a corpus of PDFs using
//!    `canonical_ir::ingest_pdf_bytes` to separate born-digital PDFs from scanned/hybrid
//!    PDFs into a prioritized `ocr_queue.jsonl` (optionally emitting born-digital `.rbk`
//!    immediately so GPU nodes never waste cycles on clean text PDFs).
//! 2. [`run_ocr_batch`]: Crash-safe, resumable (`ocr_checkpoint.jsonl`) GPU batch worker
//!    feeding scanned/hybrid PDFs to `openai-vision` (vLLM/olmOCR/SGLang/Qwen2.5-VL/Ollama),
//!    `mineru-api`, or `docling-api`, emitting:
//!    - `<output_dir>/books/<source_sha256>.rbk`
//!    - `<output_dir>/tier2_assets/` (`GlobalAssetPool`: `assets/<ab>/<cd>/<sha>.<ext>` + `asset_index.sqlite`)
//!    - `<output_dir>/tier3_facsimiles/<ab>/<scan_sha256>.<ext>` (+ optional `.v2.torrent`)
//!    - `<output_dir>/ocr_checkpoint.jsonl` & `<output_dir>/ocr_batch_report.json`
//! 3. [`run_import_ocr`]: Offline batch converter turning pre-existing olmOCR `.jsonl`,
//!    MinerU `content_list.json`, Docling JSON, or page-delimited Markdown into the exact
//!    same `.rbk` + Tier 2 + Tier 3 output layout.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use canonical_ir::{
    encode_rbook, ingest_pdf_bytes, ingest_vlm_ocr_bytes, AssetKind, AssetRef, Block,
    CanonicalBook, ExtractedAsset, Inline,
};
use corpus_pack::GlobalAssetPool;
use libtorrent_bridge::create_torrent;
use md5::Md5;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};
use walkdir::WalkDir;

use crate::render::{
    detect_image_mime, probe_image_dimensions, render_pdf_pages, PdfRenderer, RenderedPage,
};
use crate::vlm::{OcrBackend, OcrExtractedFigure, VlmClient, VlmClientConfig, VlmPageResult};

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_MINERU_LOCAL_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

// ============================================================================
// Public Options & Telemetry Models
// ============================================================================

/// Options for `raivo-ocr-worker scan`.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub input_dir: PathBuf,
    pub output_dir: PathBuf,
    pub emit_born_digital: bool,
    pub include_hybrid: bool,
    pub workers: usize,
}

/// One prioritized PDF entry written to `ocr_queue.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanQueueEntry {
    pub pdf_path: PathBuf,
    pub source_sha256: String,
    pub source_md5: String,
    pub byte_len: u64,
    pub total_pages: u32,
    pub scanned_pages: u32,
    pub born_digital_pages: u32,
    pub overall_confidence: u8,
    pub needs_vlm_ocr: bool,
    pub title_hint: String,
}

/// Summary report written to `<output_dir>/ocr_scan_report.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub input_dir: PathBuf,
    pub output_dir: PathBuf,
    pub queue_path: PathBuf,
    pub total_pdfs_scanned: usize,
    pub born_digital_pdfs: usize,
    pub scanned_or_hybrid_pdfs: usize,
    pub queued_pdfs: usize,
    pub queued_scanned_pages: u64,
    pub born_digital_rbk_emitted: usize,
    pub failed_pdfs: usize,
    pub total_pdf_bytes: u64,
    pub queued_pdf_bytes: u64,
    pub elapsed_ms: u64,
}

/// Options for `raivo-ocr-worker run`.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub input_dir: Option<PathBuf>,
    pub queue_path: Option<PathBuf>,
    pub output_dir: PathBuf,
    pub vlm: VlmClientConfig,
    pub renderer: PdfRenderer,
    pub dpi: u32,
    pub min_confidence: u8,
    pub ocr_all_pages: bool,
    pub include_born_digital: bool,
    pub max_pages_per_pdf: Option<u32>,
    pub doc_workers: usize,
    pub page_concurrency: usize,
    pub build_tier3_torrents: bool,
    pub force: bool,
    pub skip_errors: bool,
}

/// One line appended to `<output_dir>/ocr_checkpoint.jsonl` after each document finishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub source_sha256: String,
    pub pdf_path: String,
    pub rbk_path: Option<String>,
    pub edition_id: Option<String>,
    /// `"ok"`, `"skipped_born_digital"`, or `"failed"`.
    pub status: String,
    pub ocr_engine: String,
    pub total_pages: u32,
    pub ocr_pages: u32,
    pub low_ocr_pages: u32,
    pub tier2_assets_stored: u64,
    pub source_bytes: u64,
    pub rbk_bytes: u64,
    pub overall_confidence: u8,
    pub tier3_facsimile_infohash: Option<String>,
    pub error: Option<String>,
    pub elapsed_ms: u64,
}

/// Aggregate batch report written to `<output_dir>/ocr_batch_report.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchReport {
    pub output_dir: PathBuf,
    pub books_dir: PathBuf,
    pub tier2_assets_dir: PathBuf,
    pub tier3_facsimiles_dir: PathBuf,
    pub checkpoint_path: PathBuf,
    pub backend: String,
    pub renderer: String,
    pub total_targets: usize,
    pub books_completed: usize,
    pub books_born_digital_direct: usize,
    pub books_skipped_born_digital: usize,
    pub books_resumed_from_checkpoint: usize,
    pub books_failed: usize,
    pub total_pages_processed: u64,
    pub total_pages_ocr: u64,
    pub low_ocr_facsimiles_saved: u64,
    pub tier3_torrents_built: u64,
    pub tier2_unique_assets: u64,
    pub tier2_duplicate_hits: u64,
    pub tier2_unique_bytes: u64,
    pub total_source_pdf_bytes: u64,
    pub total_rbk_bytes: u64,
    pub compression_ratio: f64,
    pub elapsed_ms: u64,
}

/// Options for `raivo-ocr-worker import-ocr`.
#[derive(Debug, Clone)]
pub struct ImportOcrOptions {
    pub input_dir: PathBuf,
    pub pdf_dir: Option<PathBuf>,
    pub output_dir: PathBuf,
    pub renderer: PdfRenderer,
    pub dpi: u32,
    pub min_confidence: u8,
    pub build_tier3_torrents: bool,
    pub force: bool,
    pub skip_errors: bool,
}

// ============================================================================
// 1. CPU Pre-Scan Triage (`raivo-ocr-worker scan`)
// ============================================================================

/// Scans a directory of PDFs in parallel on CPU to separate born-digital PDFs from
/// scanned/hybrid PDFs needing GPU VLM-OCR.
pub fn run_scan(opts: &ScanOptions) -> Result<ScanReport> {
    let started = Instant::now();
    if !opts.input_dir.exists() {
        bail!("input directory does not exist: {}", opts.input_dir.display());
    }
    fs::create_dir_all(&opts.output_dir)?;
    let books_dir = opts.output_dir.join("books");
    if opts.emit_born_digital {
        fs::create_dir_all(&books_dir)?;
    }

    let pdf_paths = collect_files_with_exts(&opts.input_dir, &["pdf"]);
    let total_pdfs = pdf_paths.len();
    info!(
        input_dir = %opts.input_dir.display(),
        pdfs = total_pdfs,
        workers = opts.workers,
        "starting CPU PDF triage scan"
    );

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.workers.max(1))
        .build()
        .context("build rayon scan thread pool")?;

    enum ScanOutcome {
        Queued(ScanQueueEntry),
        BornDigital { byte_len: u64, emitted: bool },
        Failed { path: PathBuf, err: String },
    }

    let outcomes: Vec<ScanOutcome> = pool.install(|| {
        pdf_paths
            .par_iter()
            .map(|path| match scan_one_pdf(path, opts, &books_dir) {
                Ok(outcome) => outcome,
                Err(err) => ScanOutcome::Failed {
                    path: path.clone(),
                    err: err.to_string(),
                },
            })
            .collect()
    });

    let mut queue_entries: Vec<ScanQueueEntry> = Vec::new();
    let mut born_digital_pdfs = 0usize;
    let mut scanned_or_hybrid_pdfs = 0usize;
    let mut born_digital_rbk_emitted = 0usize;
    let mut failed_pdfs = 0usize;
    let mut total_pdf_bytes = 0u64;
    let mut queued_pdf_bytes = 0u64;
    let mut queued_scanned_pages = 0u64;

    for outcome in outcomes {
        match outcome {
            ScanOutcome::Queued(entry) => {
                total_pdf_bytes += entry.byte_len;
                queued_pdf_bytes += entry.byte_len;
                queued_scanned_pages += u64::from(entry.scanned_pages);
                scanned_or_hybrid_pdfs += 1;
                queue_entries.push(entry);
            }
            ScanOutcome::BornDigital { byte_len, emitted } => {
                total_pdf_bytes += byte_len;
                born_digital_pdfs += 1;
                if emitted {
                    born_digital_rbk_emitted += 1;
                }
            }
            ScanOutcome::Failed { path, err } => {
                warn!(pdf = %path.display(), error = %err, "failed to triage PDF");
                failed_pdfs += 1;
            }
        }
    }

    // Prioritize heaviest scanned PDFs first (biggest storage reduction first).
    queue_entries.sort_by(|a, b| {
        b.scanned_pages
            .cmp(&a.scanned_pages)
            .then_with(|| b.byte_len.cmp(&a.byte_len))
            .then_with(|| a.source_sha256.cmp(&b.source_sha256))
    });

    let queue_path = opts.output_dir.join("ocr_queue.jsonl");
    {
        let mut buf = Vec::new();
        for entry in &queue_entries {
            serde_json::to_writer(&mut buf, entry)?;
            buf.push(b'\n');
        }
        write_file_atomic(&queue_path, &buf)?;
    }

    let report = ScanReport {
        input_dir: opts.input_dir.clone(),
        output_dir: opts.output_dir.clone(),
        queue_path: queue_path.clone(),
        total_pdfs_scanned: total_pdfs,
        born_digital_pdfs,
        scanned_or_hybrid_pdfs,
        queued_pdfs: queue_entries.len(),
        queued_scanned_pages,
        born_digital_rbk_emitted,
        failed_pdfs,
        total_pdf_bytes,
        queued_pdf_bytes,
        elapsed_ms: started.elapsed().as_millis() as u64,
    };

    let report_path = opts.output_dir.join("ocr_scan_report.json");
    write_file_atomic(&report_path, &serde_json::to_vec_pretty(&report)?)?;

    return Ok(report);

    fn scan_one_pdf(path: &Path, opts: &ScanOptions, books_dir: &Path) -> Result<ScanOutcome> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let byte_len = bytes.len() as u64;
        let (source_sha256, source_md5) = hash_bytes_sha256_md5(&bytes);
        let title_hint = title_hint_from_path(path);

        let ingested = ingest_pdf_bytes(&bytes, &title_hint)
            .with_context(|| format!("triage PDF {}", path.display()))?;
        let total_pages = count_page_breaks(&ingested.book).max(1);
        let scanned_pages = ingested.book.facsimile_fallbacks.len() as u32;
        let born_digital_pages = total_pages.saturating_sub(scanned_pages);
        let needs_ocr = ingested.book.provenance.needs_vlm_ocr
            || (opts.include_hybrid && scanned_pages > 0);

        if needs_ocr {
            Ok(ScanOutcome::Queued(ScanQueueEntry {
                pdf_path: path.to_path_buf(),
                source_sha256,
                source_md5,
                byte_len,
                total_pages,
                scanned_pages,
                born_digital_pages,
                overall_confidence: ingested.book.provenance.overall_confidence,
                needs_vlm_ocr: ingested.book.provenance.needs_vlm_ocr,
                title_hint: ingested.book.metadata.title.clone(),
            }))
        } else {
            let mut emitted = false;
            if opts.emit_born_digital {
                let rbk_path = books_dir.join(format!("{source_sha256}.rbk"));
                let encoded = encode_rbook(&ingested.book)?;
                write_file_atomic(&rbk_path, &encoded)?;
                emitted = true;
            }
            Ok(ScanOutcome::BornDigital { byte_len, emitted })
        }
    }
}

// ============================================================================
// 2. Resumable Parallel GPU Batch Worker (`raivo-ocr-worker run`)
// ============================================================================

/// Runs the crash-safe, resumable VLM-OCR batch pipeline over a queue JSONL or input PDF folder.
pub fn run_ocr_batch(opts: &RunOptions) -> Result<BatchReport> {
    let started = Instant::now();
    if opts.input_dir.is_none() && opts.queue_path.is_none() {
        bail!("run requires either --input-dir <dir> or --queue <ocr_queue.jsonl>");
    }

    let books_dir = opts.output_dir.join("books");
    let tier2_dir = opts.output_dir.join("tier2_assets");
    let tier3_dir = opts.output_dir.join("tier3_facsimiles");
    let tier3_torrents_dir = tier3_dir.join("torrents");
    fs::create_dir_all(&books_dir)?;
    fs::create_dir_all(&tier2_dir)?;
    fs::create_dir_all(&tier3_dir)?;
    if opts.build_tier3_torrents {
        fs::create_dir_all(&tier3_torrents_dir)?;
    }

    let checkpoint_path = opts.output_dir.join("ocr_checkpoint.jsonl");
    let completed_map = if opts.force {
        HashMap::new()
    } else {
        load_checkpoint_completed(&checkpoint_path)?
    };

    let targets = load_batch_targets(opts)?;
    let total_targets = targets.len();
    let effective_renderer = crate::render::resolve_renderer(opts.renderer);
    let client = Arc::new(VlmClient::new(opts.vlm.clone())?);

    info!(
        targets = total_targets,
        already_completed = completed_map.len(),
        backend = ?opts.vlm.backend,
        renderer = ?effective_renderer,
        doc_workers = opts.doc_workers,
        page_concurrency = opts.page_concurrency,
        "starting Raivo VLM-OCR batch worker"
    );

    let asset_pool = Arc::new(Mutex::new(
        GlobalAssetPool::open(&tier2_dir).context("open Tier 2 GlobalAssetPool")?,
    ));
    let checkpoint_file = Arc::new(Mutex::new(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&checkpoint_path)
            .with_context(|| format!("open checkpoint {}", checkpoint_path.display()))?,
    ));

    let doc_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.doc_workers.max(1))
        .build()
        .context("build document worker pool")?;

    let completed_counter = AtomicUsize::new(0);
    let resumed_counter = AtomicUsize::new(0);

    let results: Vec<Result<CheckpointRecord>> = doc_pool.install(|| {
        targets
            .par_iter()
            .map(|target| {
                let res = process_single_pdf(
                    target,
                    opts,
                    &client,
                    &completed_map,
                    &books_dir,
                    &tier3_dir,
                    &tier3_torrents_dir,
                    &asset_pool,
                    &checkpoint_file,
                    &resumed_counter,
                );
                let done = completed_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if done.is_multiple_of(25) || done == total_targets {
                    info!(processed = done, total = total_targets, "OCR batch progress");
                }
                res
            })
            .collect()
    });

    // Flush Tier 2 asset index atomically.
    let pool_stats = {
        let pool_guard = asset_pool.lock().unwrap();
        pool_guard.flush().context("flush Tier 2 GlobalAssetPool")?;
        pool_guard.stats().clone()
    };

    let mut books_completed = 0usize;
    let mut books_born_digital_direct = 0usize;
    let mut books_skipped_born_digital = 0usize;
    let mut books_failed = 0usize;
    let mut total_pages_processed = 0u64;
    let mut total_pages_ocr = 0u64;
    let mut low_ocr_facsimiles_saved = 0u64;
    let mut tier3_torrents_built = 0u64;
    let mut total_source_pdf_bytes = 0u64;
    let mut total_rbk_bytes = 0u64;

    let mut first_fatal_err: Option<anyhow::Error> = None;

    for r in results {
        match r {
            Ok(rec) => match rec.status.as_str() {
                "ok" => {
                    books_completed += 1;
                    if rec.ocr_engine == "born-digital-pdf" {
                        books_born_digital_direct += 1;
                    }
                    total_pages_processed += u64::from(rec.total_pages);
                    total_pages_ocr += u64::from(rec.ocr_pages);
                    low_ocr_facsimiles_saved += u64::from(rec.low_ocr_pages);
                    if rec.tier3_facsimile_infohash.is_some() {
                        tier3_torrents_built += 1;
                    }
                    total_source_pdf_bytes += rec.source_bytes;
                    total_rbk_bytes += rec.rbk_bytes;
                }
                "skipped_born_digital" => {
                    books_skipped_born_digital += 1;
                }
                _ => {
                    books_failed += 1;
                }
            },
            Err(err) => {
                books_failed += 1;
                if first_fatal_err.is_none() {
                    first_fatal_err = Some(err);
                }
            }
        }
    }

    let compression_ratio = if total_rbk_bytes > 0 {
        (total_source_pdf_bytes as f64 / total_rbk_bytes as f64 * 100.0).round() / 100.0
    } else {
        0.0
    };

    let report = BatchReport {
        output_dir: opts.output_dir.clone(),
        books_dir,
        tier2_assets_dir: tier2_dir,
        tier3_facsimiles_dir: tier3_dir,
        checkpoint_path,
        backend: format!("{:?}", opts.vlm.backend).to_ascii_lowercase(),
        renderer: format!("{effective_renderer:?}").to_ascii_lowercase(),
        total_targets,
        books_completed,
        books_born_digital_direct,
        books_skipped_born_digital,
        books_resumed_from_checkpoint: resumed_counter.load(Ordering::Relaxed),
        books_failed,
        total_pages_processed,
        total_pages_ocr,
        low_ocr_facsimiles_saved,
        tier3_torrents_built,
        tier2_unique_assets: pool_stats.unique_assets,
        tier2_duplicate_hits: pool_stats.duplicate_hits,
        tier2_unique_bytes: pool_stats.unique_bytes,
        total_source_pdf_bytes,
        total_rbk_bytes,
        compression_ratio,
        elapsed_ms: started.elapsed().as_millis() as u64,
    };

    let report_path = opts.output_dir.join("ocr_batch_report.json");
    write_file_atomic(&report_path, &serde_json::to_vec_pretty(&report)?)?;

    if !opts.skip_errors {
        if let Some(err) = first_fatal_err {
            return Err(err);
        }
    }

    Ok(report)
}

#[derive(Debug, Clone)]
struct BatchTarget {
    pdf_path: PathBuf,
    known_sha256: Option<String>,
    title_hint: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn process_single_pdf(
    target: &BatchTarget,
    opts: &RunOptions,
    client: &Arc<VlmClient>,
    completed_map: &HashMap<String, CheckpointRecord>,
    books_dir: &Path,
    tier3_dir: &Path,
    tier3_torrents_dir: &Path,
    asset_pool: &Arc<Mutex<GlobalAssetPool>>,
    checkpoint_file: &Arc<Mutex<File>>,
    resumed_counter: &AtomicUsize,
) -> Result<CheckpointRecord> {
    let started = Instant::now();

    // Fast resume check when SHA-256 is already known from `ocr_queue.jsonl`.
    if let Some(ref known_sha) = target.known_sha256 {
        if let Some(prev) = completed_map.get(known_sha) {
            let rbk_exists = prev
                .rbk_path
                .as_ref()
                .map(|p| Path::new(p).is_file())
                .unwrap_or(true);
            if rbk_exists {
                resumed_counter.fetch_add(1, Ordering::Relaxed);
                return Ok(prev.clone());
            }
        }
    }

    let pdf_bytes = match fs::read(&target.pdf_path) {
        Ok(b) => b,
        Err(err) => {
            let rec = failed_checkpoint(
                target.known_sha256.clone().unwrap_or_default(),
                &target.pdf_path,
                &client.engine_tag(),
                format!("read PDF failed: {err}"),
                started,
            );
            append_checkpoint(checkpoint_file, &rec)?;
            if opts.skip_errors {
                return Ok(rec);
            }
            return Err(err).with_context(|| format!("read PDF {}", target.pdf_path.display()));
        }
    };

    let (source_sha256, source_md5) = hash_bytes_sha256_md5(&pdf_bytes);

    // Content-hash resume check (works even without `ocr_queue.jsonl`!).
    if !opts.force {
        if let Some(prev) = completed_map.get(&source_sha256) {
            let rbk_exists = prev
                .rbk_path
                .as_ref()
                .map(|p| Path::new(p).is_file())
                .unwrap_or(true);
            if rbk_exists {
                resumed_counter.fetch_add(1, Ordering::Relaxed);
                return Ok(prev.clone());
            }
        }
    }

    let title_hint = target
        .title_hint
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| title_hint_from_path(&target.pdf_path));

    let work_res = run_pdf_ocr_core(
        &target.pdf_path,
        &pdf_bytes,
        &source_sha256,
        &source_md5,
        &title_hint,
        opts,
        client,
        books_dir,
        tier3_dir,
        tier3_torrents_dir,
        asset_pool,
        started,
    );

    match work_res {
        Ok(rec) => {
            append_checkpoint(checkpoint_file, &rec)?;
            Ok(rec)
        }
        Err(err) => {
            warn!(
                pdf = %target.pdf_path.display(),
                sha256 = %source_sha256,
                error = %err,
                "PDF VLM-OCR failed"
            );
            let rec = failed_checkpoint(
                source_sha256,
                &target.pdf_path,
                &client.engine_tag(),
                format!("{err:#}"),
                started,
            );
            let _ = append_checkpoint(checkpoint_file, &rec);
            if opts.skip_errors {
                Ok(rec)
            } else {
                Err(err)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pdf_ocr_core(
    pdf_path: &Path,
    pdf_bytes: &[u8],
    source_sha256: &str,
    source_md5: &str,
    title_hint: &str,
    opts: &RunOptions,
    client: &Arc<VlmClient>,
    books_dir: &Path,
    tier3_dir: &Path,
    tier3_torrents_dir: &Path,
    asset_pool: &Arc<Mutex<GlobalAssetPool>>,
    started: Instant,
) -> Result<CheckpointRecord> {
    let source_bytes = pdf_bytes.len() as u64;
    let initial = ingest_pdf_bytes(pdf_bytes, title_hint)
        .with_context(|| format!("initial PDF triage for {}", pdf_path.display()))?;

    let total_pages = count_page_breaks(&initial.book).max(1);
    let scanned_page_set: HashSet<u32> = initial
        .book
        .facsimile_fallbacks
        .iter()
        .map(|f| f.page_number)
        .collect();

    // Fast path: 100% born-digital PDF -> skip GPU entirely!
    if !opts.ocr_all_pages && scanned_page_set.is_empty() {
        if !opts.include_born_digital {
            return Ok(CheckpointRecord {
                source_sha256: source_sha256.to_owned(),
                pdf_path: pdf_path.to_string_lossy().into_owned(),
                rbk_path: None,
                edition_id: Some(initial.book.edition_id.clone()),
                status: "skipped_born_digital".to_owned(),
                ocr_engine: "born-digital-pdf".to_owned(),
                total_pages,
                ocr_pages: 0,
                low_ocr_pages: 0,
                tier2_assets_stored: 0,
                source_bytes,
                rbk_bytes: 0,
                overall_confidence: initial.book.provenance.overall_confidence,
                tier3_facsimile_infohash: None,
                error: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }

        let rbk_path = books_dir.join(format!("{source_sha256}.rbk"));
        let rbk_bytes = encode_rbook(&initial.book)?;
        write_file_atomic(&rbk_path, &rbk_bytes)?;
        return Ok(CheckpointRecord {
            source_sha256: source_sha256.to_owned(),
            pdf_path: pdf_path.to_string_lossy().into_owned(),
            rbk_path: Some(rbk_path.to_string_lossy().into_owned()),
            edition_id: Some(initial.book.edition_id.clone()),
            status: "ok".to_owned(),
            ocr_engine: "born-digital-pdf".to_owned(),
            total_pages,
            ocr_pages: 0,
            low_ocr_pages: 0,
            tier2_assets_stored: 0,
            source_bytes,
            rbk_bytes: rbk_bytes.len() as u64,
            overall_confidence: initial.book.provenance.overall_confidence,
            tier3_facsimile_infohash: None,
            error: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
    }

    // Collect born-digital pages from `initial.book` so hybrid PDFs never lose crisp text.
    let born_digital_text_by_page = extract_born_digital_page_markdown(&initial.book);
    let mut rendered_by_page: HashMap<u32, RenderedPage> = HashMap::new();
    let mut page_results: BTreeMap<u32, VlmPageResult> = BTreeMap::new();
    let mut detected_title = initial
        .book
        .metadata
        .title
        .clone()
        .trim()
        .to_owned();
    if detected_title == title_hint {
        detected_title.clear();
    }
    let mut detected_lang = initial.book.metadata.language.clone();
    let engine_tag: String;
    let ocr_pages: u32;

    match opts.vlm.backend {
        OcrBackend::OpenaiVision => {
            engine_tag = client.engine_tag();
            let pages_to_ocr: Option<HashSet<u32>> = if opts.ocr_all_pages {
                None
            } else {
                Some(scanned_page_set.clone())
            };

            let (rendered_pages, used_renderer) = render_pdf_pages(
                pdf_path,
                pdf_bytes,
                opts.renderer,
                opts.dpi,
                pages_to_ocr.as_ref(),
                opts.max_pages_per_pdf,
            )
            .with_context(|| format!("render PDF pages for {}", pdf_path.display()))?;

            if rendered_pages.is_empty() {
                bail!("renderer ({used_renderer:?}) produced zero pages for {}", pdf_path.display());
            }

            debug!(
                pdf = %pdf_path.display(),
                pages = rendered_pages.len(),
                renderer = ?used_renderer,
                "sending rendered pages to OpenAI Vision VLM endpoint"
            );

            let page_pool = rayon::ThreadPoolBuilder::new()
                .num_threads(opts.page_concurrency.max(1).min(rendered_pages.len().max(1)))
                .build()
                .context("build per-document page concurrency pool")?;

            let vlm_outcomes: Vec<Result<VlmPageResult>> = page_pool.install(|| {
                rendered_pages
                    .par_iter()
                    .map(|pg| client.ocr_page_openai_vision(pg))
                    .collect()
            });

            ocr_pages = rendered_pages.len() as u32;
            for pg in rendered_pages {
                rendered_by_page.insert(pg.page_number, pg);
            }

            for outcome in vlm_outcomes {
                let res = outcome?;
                if detected_lang.is_none() {
                    detected_lang = res.language.clone();
                }
                page_results.insert(res.page_number, res);
            }

            // Re-attach preserved born-digital pages on hybrid PDFs.
            if !opts.ocr_all_pages {
                for (&pnum, md) in &born_digital_text_by_page {
                    if let Some(cap) = opts.max_pages_per_pdf {
                        if pnum > cap {
                            continue;
                        }
                    }
                    page_results.entry(pnum).or_insert_with(|| VlmPageResult {
                        page_number: pnum,
                        print_label: pnum.to_string(),
                        markdown: md.clone(),
                        language: detected_lang.clone(),
                        confidence: 98,
                        reason: None,
                        is_diagram: false,
                        figures: Vec::new(),
                    });
                }
            }
        }
        OcrBackend::MineruApi | OcrBackend::DoclingApi => {
            let filename = pdf_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("document.pdf");
            let doc_res = match opts.vlm.backend {
                OcrBackend::MineruApi => client.ocr_document_mineru(pdf_bytes, filename)?,
                OcrBackend::DoclingApi => client.ocr_document_docling(pdf_bytes, filename)?,
                OcrBackend::OpenaiVision => unreachable!(),
            };
            engine_tag = doc_res.engine_tag;
            if detected_title.is_empty() {
                if let Some(t) = doc_res.title {
                    detected_title = t;
                }
            }
            if detected_lang.is_none() {
                detected_lang = doc_res.language;
            }
            ocr_pages = doc_res.pages.len() as u32;
            for pg in doc_res.pages {
                if let Some(cap) = opts.max_pages_per_pdf {
                    if pg.page_number > cap {
                        continue;
                    }
                }
                page_results.insert(pg.page_number, pg);
            }

            // Lazily render ONLY low-confidence pages so Tier 3 facsimiles are archived cleanly.
            let low_pages: HashSet<u32> = page_results
                .values()
                .filter(|p| p.confidence < opts.min_confidence)
                .map(|p| p.page_number)
                .collect();
            if !low_pages.is_empty() {
                match render_pdf_pages(
                    pdf_path,
                    pdf_bytes,
                    opts.renderer,
                    opts.dpi,
                    Some(&low_pages),
                    opts.max_pages_per_pdf,
                ) {
                    Ok((rendered, _)) => {
                        for pg in rendered {
                            rendered_by_page.insert(pg.page_number, pg);
                        }
                    }
                    Err(err) => {
                        warn!(
                            pdf = %pdf_path.display(),
                            error = %err,
                            "could not render low-OCR pages for Tier 3 archival; continuing with pointers only"
                        );
                    }
                }
            }
        }
    }

    if page_results.is_empty() {
        bail!("VLM-OCR returned zero pages for {}", pdf_path.display());
    }

    // Store Tier 2 extracted figures & Tier 3 low-OCR page scans.
    let mut tier2_assets_stored = 0u64;
    let mut low_ocr_pages = 0u32;
    let mut json_pages: Vec<Value> = Vec::with_capacity(page_results.len());
    let mut all_asset_refs: Vec<AssetRef> = Vec::new();

    for (page_num, pg) in &page_results {
        // Persist extracted figures into Tier 2 GlobalAssetPool.
        let mut fig_json_entries: Vec<Value> = Vec::new();
        for fig in &pg.figures {
            if let Some(asset_ref) = store_figure_in_tier2(fig, asset_pool)? {
                tier2_assets_stored += 1;
                fig_json_entries.push(json!({
                    "asset_sha256": asset_ref.sha256,
                    "alt": fig.alt,
                    "caption": fig.caption,
                    "mime_type": asset_ref.mime_type,
                    "byte_len": asset_ref.byte_len,
                    "width": asset_ref.width,
                    "height": asset_ref.height,
                    "original_name": asset_ref.original_name,
                }));
                if !all_asset_refs
                    .iter()
                    .any(|a| a.sha256.eq_ignore_ascii_case(&asset_ref.sha256))
                {
                    all_asset_refs.push(asset_ref);
                }
            }
        }

        // Persist low-OCR page scan to Tier 3 content-addressed path (`tier3_facsimiles/<ab>/<sha>.<ext>`).
        let mut facsimile_asset_sha256: Option<String> = None;
        if pg.confidence < opts.min_confidence {
            low_ocr_pages += 1;
            if let Some(rendered) = rendered_by_page.get(page_num) {
                let scan_sha = save_tier3_facsimile_scan(tier3_dir, rendered)?;
                facsimile_asset_sha256 = Some(scan_sha);
            }
        }

        let mut page_obj = json!({
            "page_number": pg.page_number,
            "print_label": pg.print_label,
            "ocr_confidence": pg.confidence,
            "markdown": pg.markdown,
        });
        if let Some(ref reason) = pg.reason {
            page_obj["reason"] = Value::String(reason.clone());
        }
        if let Some(ref scan_sha) = facsimile_asset_sha256 {
            page_obj["facsimile_asset_sha256"] = Value::String(scan_sha.clone());
        }
        if !fig_json_entries.is_empty() {
            page_obj["figures"] = Value::Array(fig_json_entries);
        }
        json_pages.push(page_obj);
    }

    // Optional BEP 52 BitTorrent v2 torrent for the original scanned PDF (Tier 3 archival fallback).
    let tier3_facsimile_infohash = if opts.build_tier3_torrents {
        Some(build_tier3_v2_torrent(
            pdf_path,
            source_sha256,
            tier3_torrents_dir,
        )?)
    } else {
        None
    };

    let final_title = if !detected_title.trim().is_empty() {
        detected_title
    } else {
        title_hint.to_owned()
    };

    let mut ocr_doc = json!({
        "ocr_engine": engine_tag,
        "title": final_title,
        "authors": initial.book.metadata.authors,
        "language": detected_lang,
        "year": initial.book.metadata.year,
        "source_sha256": source_sha256,
        "source_md5": source_md5,
        "source_byte_len": source_bytes,
        "pages": json_pages,
    });
    if let Some(ref ih) = tier3_facsimile_infohash {
        ocr_doc["tier3_facsimile_infohash"] = Value::String(ih.clone());
    }
    if !all_asset_refs.is_empty() {
        ocr_doc["assets"] = serde_json::to_value(&all_asset_refs)?;
    }

    let json_bytes = serde_json::to_vec(&ocr_doc)?;
    let ingested = ingest_vlm_ocr_bytes(&json_bytes, title_hint, opts.min_confidence)
        .with_context(|| format!("build CanonicalBook from VLM-OCR output for {}", pdf_path.display()))?;

    let rbk_path = books_dir.join(format!("{source_sha256}.rbk"));
    let rbk_bytes = encode_rbook(&ingested.book)?;
    write_file_atomic(&rbk_path, &rbk_bytes)?;

    Ok(CheckpointRecord {
        source_sha256: source_sha256.to_owned(),
        pdf_path: pdf_path.to_string_lossy().into_owned(),
        rbk_path: Some(rbk_path.to_string_lossy().into_owned()),
        edition_id: Some(ingested.book.edition_id.clone()),
        status: "ok".to_owned(),
        ocr_engine: engine_tag,
        total_pages: page_results.len() as u32,
        ocr_pages,
        low_ocr_pages,
        tier2_assets_stored,
        source_bytes,
        rbk_bytes: rbk_bytes.len() as u64,
        overall_confidence: ingested.book.provenance.overall_confidence,
        tier3_facsimile_infohash,
        error: None,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

// ============================================================================
// 3. Offline Batch OCR Importer (`raivo-ocr-worker import-ocr`)
// ============================================================================

/// Converts a directory of existing olmOCR `.jsonl`, MinerU `content_list.json`, Docling JSON,
/// or page-delimited Markdown outputs into verified `.rbk` books + Tier 2 assets + Tier 3 scans.
pub fn run_import_ocr(opts: &ImportOcrOptions) -> Result<BatchReport> {
    let started = Instant::now();
    if !opts.input_dir.exists() {
        bail!("input directory does not exist: {}", opts.input_dir.display());
    }

    let books_dir = opts.output_dir.join("books");
    let tier2_dir = opts.output_dir.join("tier2_assets");
    let tier3_dir = opts.output_dir.join("tier3_facsimiles");
    let tier3_torrents_dir = tier3_dir.join("torrents");
    fs::create_dir_all(&books_dir)?;
    fs::create_dir_all(&tier2_dir)?;
    fs::create_dir_all(&tier3_dir)?;
    if opts.build_tier3_torrents {
        fs::create_dir_all(&tier3_torrents_dir)?;
    }

    let checkpoint_path = opts.output_dir.join("ocr_checkpoint.jsonl");
    let completed_map = if opts.force {
        HashMap::new()
    } else {
        load_checkpoint_completed(&checkpoint_path)?
    };
    let mut asset_pool = GlobalAssetPool::open(&tier2_dir)?;
    let checkpoint_file = Arc::new(Mutex::new(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&checkpoint_path)?,
    ));

    // Index optional `--pdf-dir` by lowercase stem AND SHA-256 for fast matching.
    let pdf_index = if let Some(ref pdir) = opts.pdf_dir {
        index_pdfs_in_dir(pdir)?
    } else {
        PdfLookupIndex::default()
    };

    let ocr_files = collect_files_with_exts(&opts.input_dir, &["json", "jsonl", "md", "markdown"]);
    let mut units: Vec<ImportUnit> = Vec::new();
    for path in ocr_files {
        let raw = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let is_jsonl = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));

        if is_jsonl {
            let text = String::from_utf8_lossy(&raw);
            let lines: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if lines.len() > 1 && looks_like_multi_doc_olmocr_jsonl(&lines) {
                for (line_idx, line) in lines.into_iter().enumerate() {
                    let hint = extract_source_file_stem_from_json(line)
                        .unwrap_or_else(|| format!("{}-{}", title_hint_from_path(&path), line_idx + 1));
                    units.push(ImportUnit {
                        source_path: path.clone(),
                        title_hint: hint,
                        bytes: line.as_bytes().to_vec(),
                    });
                }
                continue;
            }
        }

        units.push(ImportUnit {
            source_path: path.clone(),
            title_hint: title_hint_from_path(&path),
            bytes: raw,
        });
    }

    let total_targets = units.len();
    let mut books_completed = 0usize;
    let mut books_resumed_from_checkpoint = 0usize;
    let mut books_failed = 0usize;
    let mut total_pages_processed = 0u64;
    let mut low_ocr_facsimiles_saved = 0u64;
    let mut tier3_torrents_built = 0u64;
    let mut total_source_pdf_bytes = 0u64;
    let mut total_rbk_bytes = 0u64;
    let mut first_fatal_err: Option<anyhow::Error> = None;

    for unit in units {
        let unit_start = Instant::now();
        let res = import_single_ocr_unit(
            &unit,
            opts,
            &pdf_index,
            &completed_map,
            &books_dir,
            &tier3_dir,
            &tier3_torrents_dir,
            &mut asset_pool,
            &mut books_resumed_from_checkpoint,
            unit_start,
        );
        match res {
            Ok(rec) => {
                append_checkpoint(&checkpoint_file, &rec)?;
                books_completed += 1;
                total_pages_processed += u64::from(rec.total_pages);
                low_ocr_facsimiles_saved += u64::from(rec.low_ocr_pages);
                if rec.tier3_facsimile_infohash.is_some() {
                    tier3_torrents_built += 1;
                }
                total_source_pdf_bytes += rec.source_bytes;
                total_rbk_bytes += rec.rbk_bytes;
            }
            Err(err) => {
                books_failed += 1;
                warn!(
                    source = %unit.source_path.display(),
                    error = %err,
                    "import-ocr failed for document"
                );
                if first_fatal_err.is_none() {
                    first_fatal_err = Some(err);
                }
            }
        }
    }

    asset_pool.flush()?;
    let pool_stats = asset_pool.stats().clone();
    let compression_ratio = if total_rbk_bytes > 0 {
        (total_source_pdf_bytes as f64 / total_rbk_bytes as f64 * 100.0).round() / 100.0
    } else {
        0.0
    };

    let effective_renderer = crate::render::resolve_renderer(opts.renderer);
    let report = BatchReport {
        output_dir: opts.output_dir.clone(),
        books_dir,
        tier2_assets_dir: tier2_dir,
        tier3_facsimiles_dir: tier3_dir,
        checkpoint_path,
        backend: "import-ocr".to_owned(),
        renderer: format!("{effective_renderer:?}").to_ascii_lowercase(),
        total_targets,
        books_completed,
        books_born_digital_direct: 0,
        books_skipped_born_digital: 0,
        books_resumed_from_checkpoint,
        books_failed,
        total_pages_processed,
        total_pages_ocr: total_pages_processed,
        low_ocr_facsimiles_saved,
        tier3_torrents_built,
        tier2_unique_assets: pool_stats.unique_assets,
        tier2_duplicate_hits: pool_stats.duplicate_hits,
        tier2_unique_bytes: pool_stats.unique_bytes,
        total_source_pdf_bytes,
        total_rbk_bytes,
        compression_ratio,
        elapsed_ms: started.elapsed().as_millis() as u64,
    };
    write_file_atomic(
        &opts.output_dir.join("ocr_batch_report.json"),
        &serde_json::to_vec_pretty(&report)?,
    )?;

    if !opts.skip_errors {
        if let Some(err) = first_fatal_err {
            return Err(err);
        }
    }

    Ok(report)
}

struct ImportUnit {
    source_path: PathBuf,
    title_hint: String,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct PdfLookupIndex {
    by_stem: HashMap<String, PathBuf>,
    by_sha256: HashMap<String, PathBuf>,
}

#[allow(clippy::too_many_arguments)]
fn import_single_ocr_unit(
    unit: &ImportUnit,
    opts: &ImportOcrOptions,
    pdf_index: &PdfLookupIndex,
    completed_map: &HashMap<String, CheckpointRecord>,
    books_dir: &Path,
    tier3_dir: &Path,
    tier3_torrents_dir: &Path,
    asset_pool: &mut GlobalAssetPool,
    resumed_counter: &mut usize,
    started: Instant,
) -> Result<CheckpointRecord> {
    let mut tier2_stored = 0u64;
    // If input is a MinerU array with local `img_path` entries next to the JSON file, hydrate them into Tier 2!
    let prepared_bytes = maybe_hydrate_local_mineru_images(
        &unit.source_path,
        &unit.bytes,
        asset_pool,
        &mut tier2_stored,
    );

    let mut ingested = ingest_vlm_ocr_bytes(&prepared_bytes, &unit.title_hint, opts.min_confidence)
        .with_context(|| format!("parse VLM-OCR output {}", unit.source_path.display()))?;

    // Attempt to match the original source PDF in `--pdf-dir` for provenance + Tier 3 scans/torrents.
    let matched_pdf = find_matching_pdf(unit, &ingested.book, pdf_index);
    let mut low_ocr_saved = 0u32;

    if let Some(pdf_path) = matched_pdf {
        let pdf_bytes = fs::read(&pdf_path)?;
        let (pdf_sha, pdf_md5) = hash_bytes_sha256_md5(&pdf_bytes);

        if !opts.force {
            if let Some(prev) = completed_map.get(&pdf_sha) {
                if prev.rbk_path.as_ref().is_none_or(|p| Path::new(p).is_file()) {
                    *resumed_counter += 1;
                    return Ok(prev.clone());
                }
            }
        }

        ingested.book.provenance.source_sha256 = Some(pdf_sha.clone());
        ingested.book.provenance.source_md5 = Some(pdf_md5);
        ingested.book.provenance.source_byte_len = pdf_bytes.len() as u64;
        ingested.book.work_cluster_id = format!("sha256:{pdf_sha}");

        let missing_scan_pages: HashSet<u32> = ingested
            .book
            .facsimile_fallbacks
            .iter()
            .filter(|f| f.facsimile_asset_sha256.is_none())
            .map(|f| f.page_number)
            .collect();
        if !missing_scan_pages.is_empty() {
            if let Ok((rendered, _)) = render_pdf_pages(
                &pdf_path,
                &pdf_bytes,
                opts.renderer,
                opts.dpi,
                Some(&missing_scan_pages),
                None,
            ) {
                let by_page: HashMap<u32, RenderedPage> =
                    rendered.into_iter().map(|p| (p.page_number, p)).collect();
                for fb in &mut ingested.book.facsimile_fallbacks {
                    if fb.facsimile_asset_sha256.is_none() {
                        if let Some(pg) = by_page.get(&fb.page_number) {
                            let scan_sha = save_tier3_facsimile_scan(tier3_dir, pg)?;
                            fb.facsimile_asset_sha256 = Some(scan_sha);
                            low_ocr_saved += 1;
                        }
                    }
                }
            }
        }

        if opts.build_tier3_torrents && ingested.book.provenance.tier3_facsimile_infohash.is_none()
        {
            let ih = build_tier3_v2_torrent(&pdf_path, &pdf_sha, tier3_torrents_dir)?;
            ingested.book.provenance.tier3_facsimile_infohash = Some(ih);
        }

        ingested.book.finalize_edition_id()?;
    }

    let file_id = match ingested
        .book
        .provenance
        .source_sha256
        .as_deref()
        .map(str::trim)
    {
        Some(raw) if is_valid_sha256_hex(raw) => raw.to_ascii_lowercase(),
        Some(invalid) => {
            let fallback = hex::encode(Sha256::digest(&unit.bytes));
            warn!(
                source = %unit.source_path.display(),
                bad_sha256 = %invalid,
                fallback_sha256 = %fallback,
                "invalid source_sha256 in OCR input; falling back to input content SHA-256"
            );
            ingested.book.provenance.source_sha256 = Some(fallback.clone());
            ingested.book.finalize_edition_id()?;
            fallback
        }
        None => hex::encode(Sha256::digest(&unit.bytes)),
    };

    if !opts.force {
        if let Some(prev) = completed_map.get(&file_id) {
            if prev.rbk_path.as_ref().is_none_or(|p| Path::new(p).is_file()) {
                *resumed_counter += 1;
                return Ok(prev.clone());
            }
        }
    }

    let rbk_path = books_dir.join(format!("{file_id}.rbk"));
    if rbk_path.parent() != Some(books_dir) {
        bail!("refusing .rbk output path outside books directory: {}", rbk_path.display());
    }
    if fs::symlink_metadata(&rbk_path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("refusing to overwrite symlink .rbk path: {}", rbk_path.display());
    }
    let rbk_bytes = encode_rbook(&ingested.book)?;
    write_file_atomic(&rbk_path, &rbk_bytes)?;

    let total_pages = count_page_breaks(&ingested.book);
    Ok(CheckpointRecord {
        source_sha256: file_id,
        pdf_path: unit.source_path.to_string_lossy().into_owned(),
        rbk_path: Some(rbk_path.to_string_lossy().into_owned()),
        edition_id: Some(ingested.book.edition_id.clone()),
        status: "ok".to_owned(),
        ocr_engine: ingested
            .book
            .provenance
            .ocr_engine
            .clone()
            .unwrap_or_else(|| "vlm-ocr-import".to_owned()),
        total_pages,
        ocr_pages: total_pages,
        low_ocr_pages: low_ocr_saved.max(ingested.book.facsimile_fallbacks.len() as u32),
        tier2_assets_stored: tier2_stored,
        source_bytes: ingested.book.provenance.source_byte_len,
        rbk_bytes: rbk_bytes.len() as u64,
        overall_confidence: ingested.book.provenance.overall_confidence,
        tier3_facsimile_infohash: ingested.book.provenance.tier3_facsimile_infohash.clone(),
        error: None,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

// ============================================================================
// Internal Helpers
// ============================================================================

fn load_batch_targets(opts: &RunOptions) -> Result<Vec<BatchTarget>> {
    let mut targets = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();

    if let Some(ref queue_path) = opts.queue_path {
        let f = File::open(queue_path)
            .with_context(|| format!("open queue {}", queue_path.display()))?;
        for (idx, line) in BufReader::new(f).lines().enumerate() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: ScanQueueEntry = serde_json::from_str(trimmed).with_context(|| {
                format!(
                    "parse queue entry {} in {}",
                    idx + 1,
                    queue_path.display()
                )
            })?;
            if seen_paths.insert(entry.pdf_path.clone()) {
                targets.push(BatchTarget {
                    pdf_path: entry.pdf_path,
                    known_sha256: Some(entry.source_sha256),
                    title_hint: Some(entry.title_hint),
                });
            }
        }
    }

    if let Some(ref input_dir) = opts.input_dir {
        for pdf_path in collect_files_with_exts(input_dir, &["pdf"]) {
            if seen_paths.insert(pdf_path.clone()) {
                targets.push(BatchTarget {
                    pdf_path,
                    known_sha256: None,
                    title_hint: None,
                });
            }
        }
    }

    Ok(targets)
}

fn load_checkpoint_completed(path: &Path) -> Result<HashMap<String, CheckpointRecord>> {
    let mut map = HashMap::new();
    if !path.is_file() {
        return Ok(map);
    }
    let f = File::open(path)?;
    for line in BufReader::new(f).lines() {
        let Ok(line) = line else { continue };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<CheckpointRecord>(trimmed) {
            if matches!(rec.status.as_str(), "ok" | "skipped_born_digital")
                && !rec.source_sha256.is_empty()
            {
                map.insert(rec.source_sha256.clone(), rec);
            }
        }
    }
    Ok(map)
}

fn append_checkpoint(file_mutex: &Arc<Mutex<File>>, rec: &CheckpointRecord) -> Result<()> {
    let mut line = serde_json::to_vec(rec)?;
    line.push(b'\n');
    let mut guard = file_mutex.lock().unwrap();
    guard.write_all(&line)?;
    guard.flush()?;
    Ok(())
}

fn failed_checkpoint(
    source_sha256: String,
    pdf_path: &Path,
    engine: &str,
    error: String,
    started: Instant,
) -> CheckpointRecord {
    CheckpointRecord {
        source_sha256,
        pdf_path: pdf_path.to_string_lossy().into_owned(),
        rbk_path: None,
        edition_id: None,
        status: "failed".to_owned(),
        ocr_engine: engine.to_owned(),
        total_pages: 0,
        ocr_pages: 0,
        low_ocr_pages: 0,
        tier2_assets_stored: 0,
        source_bytes: 0,
        rbk_bytes: 0,
        overall_confidence: 0,
        tier3_facsimile_infohash: None,
        error: Some(error),
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

fn store_figure_in_tier2(
    fig: &OcrExtractedFigure,
    pool_mutex: &Arc<Mutex<GlobalAssetPool>>,
) -> Result<Option<AssetRef>> {
    if fig.bytes.is_empty() {
        return Ok(None);
    }
    let sha256 = hex::encode(Sha256::digest(&fig.bytes));
    let kind = if fig.mime_type.eq_ignore_ascii_case("image/svg+xml") {
        AssetKind::VectorDiagram
    } else {
        AssetKind::FigureImage
    };
    let meta = AssetRef {
        sha256,
        kind,
        mime_type: fig.mime_type.clone(),
        byte_len: fig.bytes.len() as u64,
        width: fig.width,
        height: fig.height,
        original_name: fig.original_name.clone(),
        font_family_token: None,
    };
    let extracted = ExtractedAsset {
        meta: meta.clone(),
        bytes: fig.bytes.clone(),
    };
    let mut guard = pool_mutex.lock().unwrap();
    guard.put_asset(&extracted)?;
    Ok(Some(meta))
}

/// Saves a low-OCR page scan to `<tier3_dir>/<ab>/<scan_sha256>.<ext>` — the exact path probed
/// by `ReaderEngine::fetch_tier3_facsimile_page` — and returns its lowercase SHA-256 hex digest.
fn save_tier3_facsimile_scan(tier3_dir: &Path, page: &RenderedPage) -> Result<String> {
    let sha = hex::encode(Sha256::digest(&page.bytes));
    let shard = &sha[0..2];
    let ext = ext_for_image_mime(&page.mime_type);
    let dest = tier3_dir.join(shard).join(format!("{sha}.{ext}"));
    if !dest.is_file() {
        write_file_atomic(&dest, &page.bytes)?;
    }
    Ok(sha)
}

fn build_tier3_v2_torrent(
    pdf_path: &Path,
    source_sha256: &str,
    torrents_dir: &Path,
) -> Result<String> {
    if !is_valid_sha256_hex(source_sha256) {
        bail!("invalid source_sha256 for Tier 3 torrent: '{source_sha256}'");
    }
    let created = create_torrent(
        pdf_path,
        0,
        true,
        Vec::new(),
        format!("raivo-tier3-facsimile sha256:{source_sha256}"),
    )
    .with_context(|| format!("build BEP 52 v2 torrent for {}", pdf_path.display()))?;
    let torrent_path = torrents_dir.join(format!("{source_sha256}.v2.torrent"));
    if !torrent_path.is_file() {
        write_file_atomic(&torrent_path, &created.torrent_bytes)?;
    }
    Ok(format!("btmh:1220{}", created.v2_infohash))
}

fn extract_born_digital_page_markdown(book: &CanonicalBook) -> BTreeMap<u32, String> {
    let mut pages: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut current_page: Option<u32> = None;

    for ch in &book.chapters {
        for block in &ch.blocks {
            match block {
                Block::PageBreak {
                    facsimile_page: Some(p),
                    ocr_confidence,
                    ..
                } => {
                    if ocr_confidence.unwrap_or(0) > 0 {
                        current_page = Some(*p);
                    } else {
                        current_page = None;
                    }
                }
                Block::Paragraph { c, .. } => {
                    if let Some(p) = current_page {
                        let txt = flatten_inlines(c);
                        if !txt.trim().is_empty() {
                            pages.entry(p).or_default().push(txt);
                        }
                    }
                }
                Block::Heading { level, c, .. } => {
                    if let Some(p) = current_page {
                        let txt = flatten_inlines(c);
                        if !txt.trim().is_empty() {
                            let hashes = "#".repeat((*level as usize).clamp(1, 6));
                            pages.entry(p).or_default().push(format!("{hashes} {txt}"));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pages
        .into_iter()
        .map(|(p, chunks)| (p, chunks.join("\n\n")))
        .collect()
}

fn flatten_inlines(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for item in inlines {
        match item {
            Inline::Text { v } => out.push_str(v),
            Inline::Emphasis { c }
            | Inline::Strong { c }
            | Inline::Superscript { c }
            | Inline::Subscript { c }
            | Inline::Link { c, .. } => out.push_str(&flatten_inlines(c)),
            Inline::Code { v } => {
                out.push('`');
                out.push_str(v);
                out.push('`');
            }
            Inline::MathInline { source, .. } => {
                out.push('$');
                out.push_str(source);
                out.push('$');
            }
            Inline::SoftBreak => out.push('\n'),
            Inline::FootnoteRef { id } => {
                out.push_str(&format!("[^{id}]"));
            }
            Inline::InlineImage { alt, .. } => out.push_str(alt),
        }
    }
    out
}

fn count_page_breaks(book: &CanonicalBook) -> u32 {
    let mut count = 0u32;
    for ch in &book.chapters {
        for b in &ch.blocks {
            if matches!(b, Block::PageBreak { .. }) {
                count += 1;
            }
        }
    }
    count
}

fn collect_files_with_exts(root: &Path, exts: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter().flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(ext) = p.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if exts.iter().any(|wanted| ext.eq_ignore_ascii_case(wanted)) {
            out.push(p.to_path_buf());
        }
    }
    out.sort();
    out
}

fn index_pdfs_in_dir(dir: &Path) -> Result<PdfLookupIndex> {
    let mut idx = PdfLookupIndex::default();
    if !dir.exists() {
        return Ok(idx);
    }
    for path in collect_files_with_exts(dir, &["pdf"]) {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            idx.by_stem
                .insert(stem.to_ascii_lowercase(), path.clone());
        }
        if let Ok(bytes) = fs::read(&path) {
            let sha = hex::encode(Sha256::digest(&bytes));
            idx.by_sha256.insert(sha, path);
        }
    }
    Ok(idx)
}

fn find_matching_pdf(
    unit: &ImportUnit,
    book: &CanonicalBook,
    pdf_index: &PdfLookupIndex,
) -> Option<PathBuf> {
    if let Some(ref sha) = book.provenance.source_sha256 {
        if let Some(p) = pdf_index.by_sha256.get(&sha.to_ascii_lowercase()) {
            return Some(p.clone());
        }
    }
    let stem_key = unit.title_hint.to_ascii_lowercase();
    if let Some(p) = pdf_index.by_stem.get(&stem_key) {
        return Some(p.clone());
    }
    if let Some(file_stem) = unit.source_path.file_stem().and_then(|s| s.to_str()) {
        let stripped = file_stem
            .trim_end_matches("_content_list")
            .trim_end_matches(".ocr")
            .to_ascii_lowercase();
        if let Some(p) = pdf_index.by_stem.get(&stripped) {
            return Some(p.clone());
        }
    }
    None
}

fn looks_like_multi_doc_olmocr_jsonl(lines: &[&str]) -> bool {
    let mut doc_like = 0usize;
    for line in lines.iter().take(4) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) {
            if obj.contains_key("text")
                && (obj.contains_key("attributes")
                    || obj.contains_key("metadata")
                    || obj.contains_key("id")
                    || obj.contains_key("source_sha256"))
            {
                doc_like += 1;
            }
        }
    }
    doc_like >= 2
}

fn extract_source_file_stem_from_json(line: &str) -> Option<String> {
    let val: Value = serde_json::from_str(line).ok()?;
    let meta = val.get("metadata").and_then(Value::as_object);
    let src = meta
        .and_then(|m| {
            m.get("Source-File")
                .or_else(|| m.get("source_file"))
                .or_else(|| m.get("filename"))
        })
        .or_else(|| val.get("source_file"))
        .and_then(Value::as_str)?;
    Path::new(src)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(ToOwned::to_owned)
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_safe_local_mineru_image(canon_base_dir: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty()
        || rel.contains('\0')
        || rel.contains('\\')
        || rel.starts_with('/')
        || rel.as_bytes().get(1) == Some(&b':')
        || Path::new(rel).is_absolute()
    {
        return None;
    }
    let mut candidate = canon_base_dir.to_path_buf();
    let mut saw_normal = false;
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(seg) => {
                saw_normal = true;
                candidate.push(seg);
            }
            _ => return None,
        }
    }
    if !saw_normal {
        return None;
    }
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() == 0
        || meta.len() > MAX_MINERU_LOCAL_IMAGE_BYTES
    {
        return None;
    }
    let canon_cand = fs::canonicalize(&candidate).ok()?;
    if !canon_cand.starts_with(canon_base_dir) || canon_cand == canon_base_dir {
        return None;
    }
    Some(canon_cand)
}

/// If `bytes` is a MinerU JSON array referencing local cropped images (`img_path`), stores them
/// into `asset_pool` and injects `asset_sha256` / `mime_type` / `byte_len` / `width` / `height`
/// so `canonical_ir::ingest_vlm_ocr_bytes` preserves them as Tier 2 `Block::Figure` nodes.
fn maybe_hydrate_local_mineru_images(
    source_path: &Path,
    bytes: &[u8],
    asset_pool: &mut GlobalAssetPool,
    tier2_stored: &mut u64,
) -> Vec<u8> {
    let Some(base_dir) = source_path.parent() else {
        return bytes.to_vec();
    };
    let Ok(canon_base_dir) = fs::canonicalize(base_dir) else {
        return bytes.to_vec();
    };
    let Ok(mut val) = serde_json::from_slice::<Value>(bytes) else {
        return bytes.to_vec();
    };
    let Some(arr) = val.as_array_mut() else {
        return bytes.to_vec();
    };
    let mut modified = false;
    for item in arr.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let is_img = obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("image") || t.eq_ignore_ascii_case("figure"));
        if !is_img || obj.contains_key("asset_sha256") {
            continue;
        }
        let Some(rel) = obj.get("img_path").and_then(Value::as_str) else {
            continue;
        };
        let Some(candidate) = resolve_safe_local_mineru_image(&canon_base_dir, rel) else {
            warn!(
                source = %source_path.display(),
                img_path = %rel,
                "skipping unsafe, symlinked, or missing MinerU img_path"
            );
            continue;
        };
        let Ok(img_bytes) = fs::read(&candidate) else {
            continue;
        };
        if img_bytes.is_empty() || img_bytes.len() as u64 > MAX_MINERU_LOCAL_IMAGE_BYTES {
            continue;
        }
        let Some(mime_static) = detect_image_mime(&img_bytes) else {
            warn!(
                source = %source_path.display(),
                img_path = %rel,
                "skipping MinerU img_path whose bytes are not a supported image format"
            );
            continue;
        };
        let sha = hex::encode(Sha256::digest(&img_bytes));
        let mime = mime_static.to_owned();
        let kind = if mime_static == "image/svg+xml" {
            AssetKind::VectorDiagram
        } else {
            AssetKind::FigureImage
        };
        let (w, h) = probe_image_dimensions(&img_bytes);
        let meta = AssetRef {
            sha256: sha.clone(),
            kind,
            mime_type: mime.clone(),
            byte_len: img_bytes.len() as u64,
            width: w,
            height: h,
            original_name: Some(rel.to_owned()),
            font_family_token: None,
        };
        if asset_pool
            .put_asset(&ExtractedAsset {
                meta,
                bytes: img_bytes.clone(),
            })
            .is_ok()
        {
            *tier2_stored += 1;
            obj.insert("asset_sha256".to_owned(), Value::String(sha));
            obj.insert("mime_type".to_owned(), Value::String(mime));
            obj.insert("byte_len".to_owned(), json!(img_bytes.len()));
            if let Some(width) = w {
                obj.insert("width".to_owned(), json!(width));
            }
            if let Some(height) = h {
                obj.insert("height".to_owned(), json!(height));
            }
            modified = true;
        }
    }
    if modified {
        serde_json::to_vec(&val).unwrap_or_else(|_| bytes.to_vec())
    } else {
        bytes.to_vec()
    }
}

fn hash_bytes_sha256_md5(bytes: &[u8]) -> (String, String) {
    let sha = hex::encode(Sha256::digest(bytes));
    let md5 = hex::encode(Md5::digest(bytes));
    (sha, md5)
}

fn title_hint_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.replace(['_', '-'], " ").trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Untitled Document".to_owned())
}

fn ext_for_image_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        _ => "png",
    }
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp_path = path.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));
    fs::write(&tmp_path, bytes)
        .with_context(|| format!("write temp file {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;
    Ok(())
}
