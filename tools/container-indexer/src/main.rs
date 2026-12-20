//! `container-indexer` — streaming BitTorrent + TAR/ZIP byte-offset scanner.
//!
//! Subcommands:
//! - `index`: Walks a `.torrent` file or directory of `.torrent` files in parallel,
//!   scans `.tar` and `.zip`/ZIP64 containers without unpacking payloads, and writes
//!   a ZSTD-compressed `container_offsets.parquet` (and optional JSONL) index.
//! - `inspect-torrent`: Prints structured metadata (v1/v2 infohashes, piece layout,
//!   BEP 47 pad files, real file counts) for a `.torrent` file.
//! - `verify-slice`: Reads an indexed record from `container_offsets.parquet`,
//!   fetches *only* `[start_piece..=end_piece]` from the torrent payload stream,
//!   verifies piece SHA-1 + CRC-32 + SHA-256 + BEP 52 Merkle root, and optionally
//!   writes the extracted file to disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use container_index::{
    extract_and_verify_from_stream, index_torrent, read_records_parquet, write_records_jsonl,
    ContainerParquetWriter, IndexOptions, TorrentMeta, VirtualTorrentStream,
};
use rayon::prelude::*;
use tracing::{error, info};
use walkdir::WalkDir;

#[derive(Debug, Parser)]
#[command(
    name = "container-indexer",
    version,
    about = "Streaming BitTorrent v1/v2 + TAR/ZIP byte-offset scanner for decentralized archival indexing"
)]
struct Cli {
    /// Increase logging verbosity (-v = debug, -vv = trace).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Index a single `.torrent` file or directory of `.torrent` files into Parquet.
    Index {
        /// Path to a `.torrent` file or directory containing `.torrent` files (searched recursively).
        #[arg(long)]
        torrents: PathBuf,

        /// Optional root directory containing downloaded torrent payload files (`.tar`, `.zip`, loose files).
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Output path for the ZSTD-compressed Parquet offset index.
        #[arg(long)]
        output: PathBuf,

        /// Optional secondary JSONL output path (useful for debugging or small batches).
        #[arg(long)]
        jsonl_output: Option<PathBuf>,

        /// Compute SHA-256, MD5, and BEP 52 Merkle roots over every logical file payload.
        #[arg(long, default_value_t = false)]
        hash_payloads: bool,

        /// Skip inspecting `.tar`/`.zip` internals and index only top-level torrent files.
        #[arg(long, default_value_t = false)]
        no_inspect_containers: bool,

        /// Fail if any `.tar`/`.zip` referenced by a torrent is missing under `--data-dir`.
        #[arg(long, default_value_t = false)]
        require_containers: bool,

        /// Parquet row group / flush batch size.
        #[arg(long, default_value_t = 65_536)]
        batch_size: usize,

        /// Number of parallel worker threads (defaults to logical CPU count).
        #[arg(long)]
        threads: Option<usize>,

        /// Continue indexing remaining torrents if an individual torrent fails to parse/scan.
        #[arg(long, default_value_t = false)]
        skip_errors: bool,
    },

    /// Inspect a `.torrent` file and print v1/v2 infohashes, piece geometry, and file table.
    InspectTorrent {
        /// Path to the `.torrent` file.
        torrent: PathBuf,

        /// Print output as JSON.
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Surgically extract & verify one indexed file from a torrent using ONLY its indexed piece span.
    VerifySlice {
        /// Path to `container_offsets.parquet`.
        #[arg(long)]
        index: PathBuf,

        /// Path to the `.torrent` file matching the record.
        #[arg(long)]
        torrent: PathBuf,

        /// Root directory containing the torrent's on-disk files.
        #[arg(long)]
        data_dir: PathBuf,

        /// Match record by `inner_path` or `torrent_file_path` substring, or by `--row-index`.
        #[arg(long)]
        match_path: Option<String>,

        /// Match record by 0-based row index inside the Parquet file.
        #[arg(long)]
        row_index: Option<usize>,

        /// Optional path to write the verified extracted file bytes.
        #[arg(long)]
        extract_to: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    match cli.command {
        Commands::Index {
            torrents,
            data_dir,
            output,
            jsonl_output,
            hash_payloads,
            no_inspect_containers,
            require_containers,
            batch_size,
            threads,
            skip_errors,
        } => {
            if let Some(n) = threads {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(n)
                    .build_global()
                    .context("failed to configure rayon thread pool")?;
            }

            let torrent_paths = discover_torrents(&torrents)?;
            if torrent_paths.is_empty() {
                bail!("no .torrent files found at '{}'", torrents.display());
            }
            info!(
                count = torrent_paths.len(),
                hash_payloads,
                inspect_containers = !no_inspect_containers,
                "starting container indexing run"
            );

            let options = IndexOptions {
                inspect_containers: !no_inspect_containers,
                hash_payloads,
                require_containers,
                infer_md5_from_filename: true,
            };

            let writer = Mutex::new(
                ContainerParquetWriter::create(&output, batch_size)
                    .with_context(|| format!("failed to create Parquet output '{}'", output.display()))?,
            );
            let jsonl_acc = jsonl_output.as_ref().map(|_| Mutex::new(Vec::new()));
            let ok_count = AtomicUsize::new(0);
            let err_count = AtomicUsize::new(0);
            let total_tar = AtomicUsize::new(0);
            let total_zip = AtomicUsize::new(0);
            let total_loose = AtomicUsize::new(0);

            let results: Vec<Result<()>> = torrent_paths
                .par_iter()
                .map(|tpath| -> Result<()> {
                    let meta = TorrentMeta::from_file(tpath)
                        .with_context(|| format!("failed parsing '{}'", tpath.display()))?;
                    let (records, summary) =
                        index_torrent(&meta, data_dir.as_deref(), &options)
                            .with_context(|| format!("failed indexing '{}'", tpath.display()))?;

                    total_tar.fetch_add(summary.tar_records, Ordering::Relaxed);
                    total_zip.fetch_add(summary.zip_records, Ordering::Relaxed);
                    total_loose.fetch_add(summary.loose_records, Ordering::Relaxed);

                    if let Some(ref acc) = jsonl_acc {
                        acc.lock().unwrap().extend(records.iter().cloned());
                    }
                    {
                        let mut guard = writer.lock().unwrap();
                        guard.write_records(records)?;
                    }
                    ok_count.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })
                .collect();

            for res in results {
                if let Err(err) = res {
                    err_count.fetch_add(1, Ordering::Relaxed);
                    if skip_errors {
                        error!("{err:#}");
                    } else {
                        return Err(err);
                    }
                }
            }

            let rows_written = writer.into_inner().unwrap().finish()?;
            if let (Some(jpath), Some(acc)) = (jsonl_output, jsonl_acc) {
                let all = acc.into_inner().unwrap();
                write_records_jsonl(&jpath, &all)?;
            }

            info!(
                torrents_ok = ok_count.load(Ordering::Relaxed),
                torrents_failed = err_count.load(Ordering::Relaxed),
                rows_written,
                tar_records = total_tar.load(Ordering::Relaxed),
                zip_records = total_zip.load(Ordering::Relaxed),
                loose_records = total_loose.load(Ordering::Relaxed),
                output = %output.display(),
                "container indexing complete"
            );
            Ok(())
        }

        Commands::InspectTorrent { torrent, json } => {
            let meta = TorrentMeta::from_file(&torrent)
                .with_context(|| format!("failed parsing '{}'", torrent.display()))?;
            let pad_files = meta.files.iter().filter(|f| f.is_pad).count();
            let real_files = meta.files.len() - pad_files;

            if json {
                let payload = serde_json::json!({
                    "name": meta.name,
                    "version": format!("{:?}", meta.version),
                    "v1_infohash": meta.v1_infohash_hex(),
                    "v2_infohash": meta.v2_infohash_hex(),
                    "piece_length": meta.piece_length,
                    "v1_piece_count": meta.v1_pieces.len(),
                    "total_v1_stream_length": meta.total_v1_stream_length,
                    "is_multi_file": meta.is_multi_file,
                    "real_file_count": real_files,
                    "pad_file_count": pad_files,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("Torrent:      {}", meta.name);
                println!("Version:      {:?}", meta.version);
                println!(
                    "v1 infohash:  {}",
                    meta.v1_infohash_hex().as_deref().unwrap_or("<none>")
                );
                println!(
                    "v2 infohash:  {}",
                    meta.v2_infohash_hex().as_deref().unwrap_or("<none>")
                );
                println!(
                    "Pieces:       {} x {} bytes (total v1 stream: {} bytes)",
                    meta.v1_pieces.len(),
                    meta.piece_length,
                    meta.total_v1_stream_length
                );
                println!("Files:        {real_files} real, {pad_files} BEP-47 pad");
            }
            Ok(())
        }

        Commands::VerifySlice {
            index,
            torrent,
            data_dir,
            match_path,
            row_index,
            extract_to,
        } => {
            let records = read_records_parquet(&index)
                .with_context(|| format!("failed reading '{}'", index.display()))?;
            let meta = TorrentMeta::from_file(&torrent)
                .with_context(|| format!("failed parsing '{}'", torrent.display()))?;

            let record = if let Some(idx) = row_index {
                records
                    .get(idx)
                    .with_context(|| format!("row_index {idx} out of range (rows={})", records.len()))?
            } else if let Some(ref needle) = match_path {
                records
                    .iter()
                    .find(|r| {
                        r.inner_path
                            .as_deref()
                            .map(|p| p.contains(needle))
                            .unwrap_or(false)
                            || r.torrent_file_path.contains(needle)
                    })
                    .with_context(|| format!("no record matched '{needle}'"))?
            } else {
                bail!("provide either --row-index or --match-path");
            };

            let mut vstream = VirtualTorrentStream::open(&meta, &data_dir)?;
            let total_len = vstream.total_len();
            let verified = extract_and_verify_from_stream(&mut vstream, total_len, record)?;

            if let Some(out_path) = extract_to {
                if let Some(parent) = out_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)?;
                    }
                }
                fs::write(&out_path, &verified.bytes)?;
            }

            let report = serde_json::json!({
                "status": "verified",
                "torrent_file_path": record.torrent_file_path,
                "inner_path": record.inner_path,
                "container_type": record.container_type.as_str(),
                "pieces_range": [record.start_piece, record.end_piece],
                "pieces_verified": verified.pieces_verified,
                "raw_piece_bytes_read": verified.raw_piece_bytes_read,
                "total_torrent_stream_bytes": total_len,
                "extracted_bytes": verified.bytes.len(),
                "sha256": verified.sha256_hex,
                "md5": verified.md5_hex,
                "bt2_merkle_root": verified.bt2_merkle_root_hex,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
    }
}

fn discover_torrents(path: &Path) -> Result<Vec<PathBuf>> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        bail!("path '{}' does not exist", path.display());
    }
    let mut found = Vec::new();
    for entry in WalkDir::new(path).follow_links(true) {
        let entry = entry?;
        if entry.file_type().is_file() {
            if let Some(ext) = entry.path().extension().and_then(|s| s.to_str()) {
                if ext.eq_ignore_ascii_case("torrent") {
                    found.push(entry.into_path());
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

fn init_tracing(verbosity: u8) {
    let default_level = match verbosity {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}
