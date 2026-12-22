//! `core-distiller emit-rbk-corpus` — Fast streaming CLI converting NDJSON records and/or
//! real books (`.epub`, `.fb2`, `.fb2.zip`, `.pdf`, `.txt`, `.md`, `.rbk`) through
//! [`canonical_ir`] into a length-prefixed binary `RBKC` v1 corpus stream of
//! `(metadata_prompt, rbk_bytes)` pairs for `tools/train-neural-codec/prepare_corpus.py`.
//!
//! `RBKC` v1 wire format:
//! ```text
//! [0..4)     Magic: "RBKC"
//! [4..8)     Version: u32 LE = 1
//! Repeated per emitted record:
//!   prompt_len:   u32 LE
//!   prompt_bytes: [u8; prompt_len]  (ConditioningMetadata::format_prompt())
//!   rbk_len:      u32 LE
//!   rbk_bytes:    [u8; rbk_len]     (canonical RBK1 bytes)
//! ```

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use canonical_ir::{decode_rbook, encode_rbook, ingest_book_bytes, ingest_book_file, CanonicalBook};
use neural_codec::ConditioningMetadata;
use serde::Deserialize;
use tracing::warn;
use walkdir::WalkDir;

use crate::rpk_distill::is_supported_canonical_input;

/// 4-byte binary magic for `RBKC` corpus streams.
pub const RBKC_MAGIC: &[u8; 4] = b"RBKC";
/// Binary schema version for `RBKC` corpus streams.
pub const RBKC_VERSION: u32 = 1;

const STREAM_BUF_BYTES: usize = 256 * 1024;

/// Configuration parameters for `core-distiller emit-rbk-corpus`.
pub struct EmitRbkCorpusArgs {
    /// Optional NDJSON file path (`"-"` reads stdin; if both `input` and `books_dir` are `None`, reads stdin).
    pub input: Option<PathBuf>,
    /// Optional directory of real `.epub`, `.fb2`, `.fb2.zip`, `.pdf`, `.txt`, `.md`, `.rbk` books.
    pub books_dir: Option<PathBuf>,
    /// Optional output `.rbkc` file path (`None` or `"-"` writes binary stream to stdout).
    pub output: Option<PathBuf>,
    /// Optional directory to also emit standalone `<seq:06>_<edition_prefix>.rbk` files.
    pub emit_rbk_dir: Option<PathBuf>,
    /// Maximum records emitted across all sources (`0` = unlimited).
    pub max_records: usize,
    /// Minimum NDJSON `text` byte length required to emit a record.
    pub min_text_bytes: usize,
    /// Fallback ISO 639-1 language tag applied when a record lacks `language`.
    pub default_language: Option<String>,
    /// Fallback domain tag applied when a record lacks `domain`.
    pub default_domain: Option<String>,
    /// Skip unreadable or malformed records instead of aborting.
    pub skip_invalid: bool,
}

#[derive(Debug, Deserialize)]
struct NdjsonCorpusRecord {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    is_stem: Option<bool>,
    #[serde(default)]
    format: Option<String>,
    text: String,
}

struct EmitStats {
    records_emitted: u64,
    records_skipped: u64,
    total_prompt_bytes: u64,
    total_rbk_bytes: u64,
    total_stream_bytes: u64,
}

/// Executes `core-distiller emit-rbk-corpus`.
pub fn run_emit_rbk_corpus(args: &EmitRbkCorpusArgs) -> Result<()> {
    if let Some(ref dir) = args.emit_rbk_dir {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed creating --emit-rbk-dir '{}'", dir.display()))?;
    }

    let write_to_stdout = match args.output.as_deref() {
        None => true,
        Some(p) => p.as_os_str() == "-",
    };

    let mut stats = EmitStats {
        records_emitted: 0,
        records_skipped: 0,
        total_prompt_bytes: 0,
        total_rbk_bytes: 0,
        total_stream_bytes: 0,
    };

    if write_to_stdout {
        let stdout = io::stdout();
        let locked = stdout.lock();
        let mut writer = BufWriter::with_capacity(STREAM_BUF_BYTES, locked);
        emit_all_sources(args, &mut writer, &mut stats)?;
        writer.flush()?;
    } else {
        let out_path = args.output.as_deref().unwrap();
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp_path = out_path.with_extension("rbkc.tmp");
        {
            let file = File::create(&tmp_path).with_context(|| {
                format!("failed creating temporary output '{}'", tmp_path.display())
            })?;
            let mut writer = BufWriter::with_capacity(STREAM_BUF_BYTES, file);
            emit_all_sources(args, &mut writer, &mut stats)?;
            writer.flush()?;
        }
        fs::rename(&tmp_path, out_path).with_context(|| {
            format!(
                "failed moving '{}' -> '{}'",
                tmp_path.display(),
                out_path.display()
            )
        })?;
    }

    let summary = serde_json::json!({
        "format": "RBKC",
        "version": RBKC_VERSION,
        "records_emitted": stats.records_emitted,
        "records_skipped": stats.records_skipped,
        "total_prompt_bytes": stats.total_prompt_bytes,
        "total_rbk_bytes": stats.total_rbk_bytes,
        "total_stream_bytes": stats.total_stream_bytes,
        "output_path": if write_to_stdout {
            serde_json::Value::String("-".into())
        } else {
            serde_json::Value::String(args.output.as_deref().unwrap().to_string_lossy().into_owned())
        },
        "emit_rbk_dir": args
            .emit_rbk_dir
            .as_deref()
            .map(|p| p.to_string_lossy().into_owned()),
    });

    let summary_text = serde_json::to_string_pretty(&summary)?;
    if write_to_stdout {
        // Never pollute the binary RBKC stream on stdout.
        eprintln!("{summary_text}");
    } else {
        println!("{summary_text}");
    }
    Ok(())
}

fn emit_all_sources<W: Write>(
    args: &EmitRbkCorpusArgs,
    writer: &mut W,
    stats: &mut EmitStats,
) -> Result<()> {
    // Write fixed 8-byte RBKC v1 header.
    writer.write_all(RBKC_MAGIC)?;
    writer.write_all(&RBKC_VERSION.to_le_bytes())?;
    stats.total_stream_bytes += 8;

    // Read stdin ONLY when --input is "-" OR when both --input and --books-dir are omitted.
    let read_ndjson_from_stdin = match (&args.input, &args.books_dir) {
        (Some(p), _) if p.as_os_str() == "-" => true,
        (None, None) => true,
        _ => false,
    };

    if read_ndjson_from_stdin {
        let stdin = io::stdin();
        let reader = BufReader::with_capacity(STREAM_BUF_BYTES, stdin.lock());
        process_ndjson_reader(reader, "<stdin>", args, writer, stats)?;
    } else if let Some(ref input_path) = args.input {
        let file = File::open(input_path)
            .with_context(|| format!("failed opening --input '{}'", input_path.display()))?;
        let reader = BufReader::with_capacity(STREAM_BUF_BYTES, file);
        process_ndjson_reader(reader, &input_path.display().to_string(), args, writer, stats)?;
    }

    if let Some(ref books_dir) = args.books_dir {
        process_books_dir(books_dir, args, writer, stats)?;
    }

    Ok(())
}

fn reached_limit(args: &EmitRbkCorpusArgs, stats: &EmitStats) -> bool {
    args.max_records > 0 && stats.records_emitted as usize >= args.max_records
}

fn process_ndjson_reader<R: BufRead, W: Write>(
    reader: R,
    source_label: &str,
    args: &EmitRbkCorpusArgs,
    writer: &mut W,
    stats: &mut EmitStats,
) -> Result<()> {
    for (line_idx, line_res) in reader.lines().enumerate() {
        if reached_limit(args, stats) {
            break;
        }
        let line = match line_res {
            Ok(l) => l,
            Err(err) if args.skip_invalid => {
                warn!(source = source_label, line = line_idx + 1, error = %err, "skipping unreadable NDJSON line");
                stats.records_skipped += 1;
                continue;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed reading line {} from '{source_label}'", line_idx + 1)
                });
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let rec: NdjsonCorpusRecord = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) if args.skip_invalid => {
                warn!(source = source_label, line = line_idx + 1, error = %err, "skipping malformed NDJSON record");
                stats.records_skipped += 1;
                continue;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed parsing NDJSON line {} from '{source_label}'", line_idx + 1)
                });
            }
        };

        if rec.text.trim().len() < args.min_text_bytes {
            stats.records_skipped += 1;
            continue;
        }

        let fmt = rec
            .format
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("txt");
        let title_hint = rec
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Untitled Work");

        let mut ingested = match ingest_book_bytes(rec.text.as_bytes(), fmt, title_hint) {
            Ok(i) => i,
            Err(err) if args.skip_invalid => {
                warn!(source = source_label, line = line_idx + 1, error = %err, "skipping NDJSON record failing canonical-ir ingest");
                stats.records_skipped += 1;
                continue;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed ingesting NDJSON line {} from '{source_label}'",
                        line_idx + 1
                    )
                });
            }
        };

        apply_ndjson_metadata_overrides(&mut ingested.book, &rec, args);
        if let Err(err) = ingested.book.finalize_edition_id() {
            if args.skip_invalid {
                warn!(source = source_label, line = line_idx + 1, error = %err, "skipping record failing finalize_edition_id");
                stats.records_skipped += 1;
                continue;
            }
            return Err(err.into());
        }
        let rbk_bytes = match encode_rbook(&ingested.book) {
            Ok(b) => b,
            Err(err) if args.skip_invalid => {
                warn!(source = source_label, line = line_idx + 1, error = %err, "skipping record failing encode_rbook");
                stats.records_skipped += 1;
                continue;
            }
            Err(err) => return Err(err.into()),
        };

        emit_record(&ingested.book, &rbk_bytes, args.emit_rbk_dir.as_deref(), writer, stats)?;
    }
    Ok(())
}

fn apply_ndjson_metadata_overrides(
    book: &mut CanonicalBook,
    rec: &NdjsonCorpusRecord,
    args: &EmitRbkCorpusArgs,
) {
    if let Some(title) = rec.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        book.metadata.title = title.to_owned();
    }

    let mut merged_authors: Vec<String> = Vec::new();
    if let Some(author) = rec
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        merged_authors.push(author.to_owned());
    }
    for a in &rec.authors {
        let trimmed = a.trim();
        if !trimmed.is_empty()
            && !merged_authors
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            merged_authors.push(trimmed.to_owned());
        }
    }
    if !merged_authors.is_empty() {
        book.metadata.authors = merged_authors;
    }

    let lang = rec
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            args.default_language
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let Some(l) = lang {
        book.metadata.language = Some(l.to_ascii_lowercase());
    }

    if let Some(y) = rec.year {
        book.metadata.year = Some(y);
    }

    let domain = rec
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            args.default_domain
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let Some(d) = domain {
        book.metadata.domain = Some(d.to_ascii_lowercase());
    }

    if let Some(is_stem) = rec.is_stem {
        book.metadata.is_stem = is_stem;
    } else if let Some(ref d) = book.metadata.domain {
        if infer_is_stem_from_domain(d) {
            book.metadata.is_stem = true;
        }
    }
}

fn infer_is_stem_from_domain(domain: &str) -> bool {
    let lower = domain.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "stem",
        "science",
        "physics",
        "math",
        "chemistry",
        "biology",
        "computer",
        "cs",
        "engineering",
        "medicine",
        "arxiv",
        "astronomy",
        "statistics",
        "economics",
    ];
    KEYWORDS.iter().any(|kw| {
        if *kw == "cs" {
            lower == "cs"
                || lower
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|tok| tok == "cs")
        } else {
            lower.contains(kw)
        }
    })
}

fn process_books_dir<W: Write>(
    books_dir: &Path,
    args: &EmitRbkCorpusArgs,
    writer: &mut W,
    stats: &mut EmitStats,
) -> Result<()> {
    if !books_dir.is_dir() {
        bail!("--books-dir '{}' is not a directory", books_dir.display());
    }

    let mut files: Vec<PathBuf> = WalkDir::new(books_dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .filter(|p| is_supported_canonical_input(p))
        .collect();
    files.sort();

    for path in files {
        if reached_limit(args, stats) {
            break;
        }
        let res: Result<(CanonicalBook, Vec<u8>)> = if is_rbk_path(&path) {
            let raw = fs::read(&path)
                .with_context(|| format!("failed reading '{}'", path.display()))?;
            let mut book = decode_rbook(&raw)
                .with_context(|| format!("failed decoding .rbk '{}'", path.display()))?;
            if apply_default_meta(&mut book, args) {
                book.finalize_edition_id()?;
                let reencoded = encode_rbook(&book)?;
                Ok((book, reencoded))
            } else {
                Ok((book, raw))
            }
        } else {
            let mut ingested = ingest_book_file(&path, None, None)
                .with_context(|| format!("failed ingesting '{}'", path.display()))?;
            apply_default_meta(&mut ingested.book, args);
            ingested.book.finalize_edition_id()?;
            let rbk_bytes = encode_rbook(&ingested.book)?;
            Ok((ingested.book, rbk_bytes))
        };

        match res {
            Ok((book, rbk_bytes)) => {
                emit_record(&book, &rbk_bytes, args.emit_rbk_dir.as_deref(), writer, stats)?;
            }
            Err(err) if args.skip_invalid => {
                warn!(path = %path.display(), error = %err, "skipping unreadable book in --books-dir");
                stats.records_skipped += 1;
            }
            Err(err) => return Err(err),
        }
    }

    Ok(())
}

fn apply_default_meta(book: &mut CanonicalBook, args: &EmitRbkCorpusArgs) -> bool {
    let mut changed = false;
    if book
        .metadata
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        if let Some(l) = args
            .default_language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            book.metadata.language = Some(l.to_ascii_lowercase());
            changed = true;
        }
    }
    if book
        .metadata
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        if let Some(d) = args
            .default_domain
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let lower = d.to_ascii_lowercase();
            if !book.metadata.is_stem && infer_is_stem_from_domain(&lower) {
                book.metadata.is_stem = true;
            }
            book.metadata.domain = Some(lower);
            changed = true;
        }
    }
    changed
}

fn emit_record<W: Write>(
    book: &CanonicalBook,
    rbk_bytes: &[u8],
    emit_rbk_dir: Option<&Path>,
    writer: &mut W,
    stats: &mut EmitStats,
) -> Result<()> {
    let prompt_bytes = ConditioningMetadata::from_canonical_book(book).format_prompt();
    let prompt_len =
        u32::try_from(prompt_bytes.len()).context("conditioning prompt exceeds u32::MAX bytes")?;
    let rbk_len =
        u32::try_from(rbk_bytes.len()).context("encoded .rbk exceeds u32::MAX bytes")?;

    writer.write_all(&prompt_len.to_le_bytes())?;
    writer.write_all(&prompt_bytes)?;
    writer.write_all(&rbk_len.to_le_bytes())?;
    writer.write_all(rbk_bytes)?;

    if let Some(dir) = emit_rbk_dir {
        let prefix = if book.edition_id.len() >= 16 {
            &book.edition_id[..16]
        } else {
            book.edition_id.as_str()
        };
        let filename = format!("{:06}_{prefix}.rbk", stats.records_emitted);
        let path = dir.join(filename);
        fs::write(&path, rbk_bytes)
            .with_context(|| format!("failed writing standalone .rbk '{}'", path.display()))?;
    }

    stats.records_emitted += 1;
    stats.total_prompt_bytes += prompt_bytes.len() as u64;
    stats.total_rbk_bytes += rbk_bytes.len() as u64;
    stats.total_stream_bytes += 4 + prompt_bytes.len() as u64 + 4 + rbk_bytes.len() as u64;
    Ok(())
}

fn is_rbk_path(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("rbk") || s.eq_ignore_ascii_case("rbook"))
        .unwrap_or(false)
}
