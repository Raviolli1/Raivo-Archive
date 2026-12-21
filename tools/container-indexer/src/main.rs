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
//! - `harvest`: Connects to existing BitTorrent swarms via a swarm tracker feed
//!   (JSON/NDJSON/CSV/magnets), bare magnet URIs, or raw infohashes, pulls `BEP 9`
//!   (`ut_metadata`) `.torrent` files and (optionally) only the trailing ZIP/ZIP64
//!   Central Directory pieces (`<0.1%` of archive bytes), and emits surgical
//!   `container_offsets.parquet`, JSONL, and/or `library-pin` `PinCatalogFile` JSON.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use bt_slicer::{harvest_magnet_or_torrent, HarvestOptions};
use clap::{Parser, Subcommand};
use container_index::{
    extract_and_verify_from_stream, index_torrent, read_records_parquet, write_records_jsonl,
    ContainerParquetWriter, IndexOptions, TorrentMeta, VirtualTorrentStream,
};
use libtorrent_bridge::{default_session_config, proxy_type, LibtorrentSession};
use manifest::{
    filter_swarm_tracker_entries, load_swarm_tracker_entries, normalize_v1_hex, normalize_v2_hex,
    parse_human_size_bytes, parse_magnet_uri_entry, SwarmTrackerEntry, SwarmTrackerFilter,
};
use pin_daemon::pin_catalog_from_swarm_tracker_entries;
use rayon::prelude::*;
use tracing::{error, info, warn};
use walkdir::WalkDir;

#[derive(Debug, Parser)]
#[command(
    name = "container-indexer",
    version,
    about = "Streaming BitTorrent v1/v2 + TAR/ZIP byte-offset scanner and remote BEP 9 / ZIP-tail harvester for decentralized archival indexing"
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

    /// Remotely harvest `BEP 9` metadata + ZIP/ZIP64 Central-Directory tails from swarm trackers or magnets without downloading full payloads.
    Harvest(Box<HarvestArgs>),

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

#[derive(Debug, clap::Args)]
struct HarvestArgs {
    /// Repeatable swarm tracker feed URL (`http(s)://...` or `.onion`) or local file (JSON, NDJSON, CSV/TSV, magnets/infohashes).
    #[arg(long = "tracker")]
    trackers: Vec<String>,

    /// Repeatable bare magnet URI (`magnet:?xt=urn:btih:...`).
    #[arg(long = "magnet")]
    magnets: Vec<String>,

    /// Repeatable bare 40-char v1 (hex/base32) or 64-char v2 infohash.
    #[arg(long = "infohash")]
    infohashes: Vec<String>,

    /// Optional local `.torrent` file or directory to harvest remote ZIP tails for without BEP 9 lookup.
    #[arg(long)]
    torrents: Option<PathBuf>,

    /// Output path for the ZSTD-compressed `container_offsets.parquet` index.
    #[arg(long)]
    output: Option<PathBuf>,

    /// Optional secondary JSONL output path.
    #[arg(long)]
    jsonl_output: Option<PathBuf>,

    /// Optional `library-pin --catalog` `PinCatalogFile` JSON output path.
    #[arg(long)]
    pin_catalog_output: Option<PathBuf>,

    /// Optional directory to cache and export harvested `<infohash>.torrent` files.
    #[arg(long)]
    save_torrents_dir: Option<PathBuf>,

    /// Disable remote ZIP/ZIP64 Central Directory tail fetching (only pull BEP 9 metadata + loose files).
    #[arg(long, default_value_t = false)]
    no_zip_tail: bool,

    /// Convert filtered tracker entries directly to `--pin-catalog-output` JSON without contacting BitTorrent peers.
    #[arg(long, default_value_t = false)]
    catalog_only: bool,

    /// Minimum tracker-reported seeder count.
    #[arg(long)]
    min_seeders: Option<u32>,

    /// Maximum tracker-reported seeder count (e.g. `--max-seeders 3` to prioritize endangered swarms).
    #[arg(long)]
    max_seeders: Option<u32>,

    /// Minimum declared torrent size (e.g. `10MB`, `1GB`).
    #[arg(long)]
    min_size: Option<String>,

    /// Maximum declared torrent size (e.g. `50GB`, `2TB`).
    #[arg(long)]
    max_size: Option<String>,

    /// Case-insensitive keyword filter matched against name, group, and infohash.
    #[arg(long = "match")]
    match_query: Option<String>,

    /// Repeatable collection/group filter (e.g. `--group libgen_rs`).
    #[arg(long = "group")]
    groups: Vec<String>,

    /// Maximum number of filtered torrents to harvest.
    #[arg(long)]
    limit: Option<usize>,

    /// Sort filtered entries ascending by tracker-reported seeders (rarest first).
    #[arg(long, default_value_t = false)]
    rarest_first: bool,

    /// Optional SOCKS5h proxy (`host:port`, e.g. Tor `127.0.0.1:9050`) for both tracker URL fetches and BitTorrent connections.
    #[arg(long)]
    socks5_proxy: Option<String>,

    /// Repeatable direct peer endpoint (`ip:port`) to connect immediately.
    #[arg(long = "peer")]
    peers: Vec<String>,

    /// Per-torrent timeout in seconds for BEP 9 metadata and ZIP-tail piece fetches.
    #[arg(long, default_value_t = 45)]
    timeout_secs: u64,

    /// Parquet row group / flush batch size.
    #[arg(long, default_value_t = 65_536)]
    batch_size: usize,

    /// Continue harvesting remaining torrents if an individual swarm fails or times out.
    #[arg(long, default_value_t = false)]
    skip_errors: bool,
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

        Commands::Harvest(args) => {
            let HarvestArgs {
                trackers,
                magnets,
                infohashes,
                torrents,
                output,
                jsonl_output,
                pin_catalog_output,
                save_torrents_dir,
                no_zip_tail,
                catalog_only,
                min_seeders,
                max_seeders,
                min_size,
                max_size,
                match_query,
                groups,
                limit,
                rarest_first,
                socks5_proxy,
                peers,
                timeout_secs,
                batch_size,
                skip_errors,
            } = *args;
            if trackers.is_empty()
                && magnets.is_empty()
                && infohashes.is_empty()
                && torrents.is_none()
            {
                bail!(
                    "provide at least one of --tracker, --magnet, --infohash, or --torrents"
                );
            }
            if !catalog_only
                && output.is_none()
                && jsonl_output.is_none()
                && pin_catalog_output.is_none()
                && save_torrents_dir.is_none()
            {
                bail!(
                    "provide at least one output: --output, --jsonl-output, --pin-catalog-output, or --save-torrents-dir"
                );
            }

            let timeout = Duration::from_secs(timeout_secs.max(1));
            let min_size_bytes = match min_size.as_deref() {
                Some(raw) => Some(
                    parse_human_size_bytes(raw)
                        .ok_or_else(|| anyhow!("invalid --min-size '{raw}'"))?,
                ),
                None => None,
            };
            let max_size_bytes = match max_size.as_deref() {
                Some(raw) => Some(
                    parse_human_size_bytes(raw)
                        .ok_or_else(|| anyhow!("invalid --max-size '{raw}'"))?,
                ),
                None => None,
            };

            let mut entries: Vec<SwarmTrackerEntry> = Vec::new();
            for src in &trackers {
                let loaded = load_swarm_tracker_entries(src, socks5_proxy.as_deref(), timeout)
                    .with_context(|| format!("failed loading swarm tracker '{src}'"))?;
                info!(source = %src, count = loaded.len(), "loaded swarm tracker entries");
                entries.extend(loaded);
            }
            for raw_magnet in &magnets {
                let e = parse_magnet_uri_entry(raw_magnet)
                    .ok_or_else(|| anyhow!("invalid --magnet URI: '{raw_magnet}'"))?;
                entries.push(e);
            }
            for raw_ih in &infohashes {
                if let Some(h2) = normalize_v2_hex(raw_ih) {
                    let mut e = SwarmTrackerEntry {
                        infohash_v1: None,
                        infohash_v2: Some(h2.clone()),
                        magnet_uri: None,
                        name: format!("torrent_{}", &h2[..12]),
                        size_bytes: 0,
                        seeders: None,
                        leechers: None,
                        group: None,
                        trackers: Vec::new(),
                        web_seeds: Vec::new(),
                        torrent_url: None,
                    };
                    e.magnet_uri = e.build_magnet_uri();
                    entries.push(e);
                } else if let Some(h1) = normalize_v1_hex(raw_ih) {
                    let mut e = SwarmTrackerEntry {
                        infohash_v1: Some(h1.clone()),
                        infohash_v2: None,
                        magnet_uri: None,
                        name: format!("torrent_{}", &h1[..12]),
                        size_bytes: 0,
                        seeders: None,
                        leechers: None,
                        group: None,
                        trackers: Vec::new(),
                        web_seeds: Vec::new(),
                        torrent_url: None,
                    };
                    e.magnet_uri = e.build_magnet_uri();
                    entries.push(e);
                } else {
                    bail!("invalid --infohash '{raw_ih}' (expected 40-char hex / 32-char base32 v1 or 64-char hex v2)");
                }
            }

            let filter = SwarmTrackerFilter {
                min_seeders,
                max_seeders,
                min_size_bytes,
                max_size_bytes,
                match_query,
                groups,
                limit,
                sort_rarest_first: rarest_first,
            };
            let mut filtered = filter_swarm_tracker_entries(&entries, &filter);

            // Also include any explicit local `.torrent` files
            let mut local_torrent_blobs: Vec<(SwarmTrackerEntry, Vec<u8>)> = Vec::new();
            if let Some(ref tpath) = torrents {
                for p in discover_torrents(tpath)? {
                    let bytes = fs::read(&p)
                        .with_context(|| format!("failed reading '{}'", p.display()))?;
                    let meta = TorrentMeta::from_bytes(&bytes)
                        .with_context(|| format!("failed parsing '{}'", p.display()))?;
                    let mut e = SwarmTrackerEntry {
                        infohash_v1: meta.v1_infohash_hex(),
                        infohash_v2: meta.v2_infohash_hex(),
                        magnet_uri: None,
                        name: meta.name.clone(),
                        size_bytes: meta.total_v1_stream_length,
                        seeders: None,
                        leechers: None,
                        group: None,
                        trackers: Vec::new(),
                        web_seeds: Vec::new(),
                        torrent_url: None,
                    };
                    e.magnet_uri = e.build_magnet_uri();
                    local_torrent_blobs.push((e, bytes));
                }
            }

            if filtered.is_empty() && local_torrent_blobs.is_empty() {
                bail!("zero torrents remained after applying filters");
            }

            if catalog_only {
                let mut all_entries = filtered.clone();
                for (e, _) in &local_torrent_blobs {
                    all_entries.push(e.clone());
                }
                let catalog = pin_catalog_from_swarm_tracker_entries(&all_entries);
                let json_out = serde_json::to_string_pretty(&catalog)?;
                if let Some(ref p) = pin_catalog_output {
                    if let Some(parent) = p.parent() {
                        if !parent.as_os_str().is_empty() {
                            fs::create_dir_all(parent)?;
                        }
                    }
                    fs::write(p, &json_out)?;
                    info!(
                        candidates = catalog.candidates.len(),
                        path = %p.display(),
                        "wrote library-pin catalog JSON"
                    );
                } else {
                    println!("{json_out}");
                }
                return Ok(());
            }

            let direct_peers: Vec<SocketAddr> = peers
                .iter()
                .map(|p| {
                    p.parse::<SocketAddr>()
                        .with_context(|| format!("invalid --peer socket address '{p}'"))
                })
                .collect::<Result<Vec<_>>>()?;

            let mut session_cfg = default_session_config();
            session_cfg.allow_multiple_connections_per_ip = !direct_peers.is_empty();
            if let Some(ref proxy_spec) = socks5_proxy {
                let (host, port_str) = proxy_spec.rsplit_once(':').ok_or_else(|| {
                    anyhow!("invalid --socks5-proxy '{proxy_spec}' (expected host:port)")
                })?;
                let port: u16 = port_str
                    .parse()
                    .with_context(|| format!("invalid port in --socks5-proxy '{proxy_spec}'"))?;
                session_cfg.proxy_type = proxy_type::SOCKS5;
                session_cfg.proxy_hostname = host.to_owned();
                session_cfg.proxy_port = port;
                session_cfg.proxy_hostnames = true;
                session_cfg.proxy_peer_connections = true;
                session_cfg.proxy_tracker_connections = true;
                session_cfg.anonymous_mode = true;
                session_cfg.enable_dht = false;
            }
            let session = LibtorrentSession::new(&session_cfg)
                .context("failed to initialize libtorrent-rasterbar harvester session")?;

            let work_tmp = tempfile::tempdir().context("failed creating harvest temp dir")?;
            let mut harvest_opts = HarvestOptions::with_work_dir(work_tmp.path());
            harvest_opts.zip_tail = !no_zip_tail;
            harvest_opts.save_torrents_dir = save_torrents_dir.clone();
            harvest_opts.direct_peers = direct_peers;
            harvest_opts.metadata_timeout = timeout;
            harvest_opts.piece_timeout = timeout;

            let mut parquet_writer = match output.as_ref() {
                Some(path) => Some(ContainerParquetWriter::create(path, batch_size).with_context(
                    || format!("failed to create Parquet output '{}'", path.display()),
                )?),
                None => None,
            };
            let mut all_jsonl_records = Vec::new();
            let mut reports = Vec::new();
            let mut ok_count = 0usize;
            let mut err_count = 0usize;
            let mut total_zip_tail_bytes = 0u64;
            let mut total_records = 0usize;

            // Combine magnet-based targets + local torrent targets
            let mut work_items: Vec<(SwarmTrackerEntry, Option<Vec<u8>>)> = filtered
                .drain(..)
                .map(|e| (e, None))
                .collect();
            for (e, bytes) in local_torrent_blobs {
                work_items.push((e, Some(bytes)));
            }

            let mut enriched_entries_for_catalog: Vec<SwarmTrackerEntry> = Vec::new();

            for (mut entry, initial_bytes) in work_items {
                let magnet = entry.build_magnet_uri();
                let hint = entry.primary_infohash().map(ToOwned::to_owned);
                match harvest_magnet_or_torrent(
                    &session,
                    magnet.as_deref(),
                    initial_bytes.as_deref(),
                    hint.as_deref(),
                    &harvest_opts,
                ) {
                    Ok((records, report)) => {
                        if report.torrent_total_length > 0 {
                            entry.size_bytes = report.torrent_total_length;
                        }
                        if entry.infohash_v1.is_none() {
                            entry.infohash_v1 = report.v1_infohash.clone();
                        }
                        if entry.infohash_v2.is_none() {
                            entry.infohash_v2 = report.v2_infohash.clone();
                        }
                        entry.name = report.name.clone();
                        enriched_entries_for_catalog.push(entry);

                        total_zip_tail_bytes =
                            total_zip_tail_bytes.saturating_add(report.zip_tail_bytes_downloaded);
                        total_records += records.len();
                        if jsonl_output.is_some() {
                            all_jsonl_records.extend(records.iter().cloned());
                        }
                        if let Some(ref mut pw) = parquet_writer {
                            pw.write_records(records)?;
                        }
                        ok_count += 1;
                        reports.push(report);
                    }
                    Err(err) => {
                        err_count += 1;
                        if skip_errors {
                            warn!(torrent = %entry.name, error = %err, "harvest failed; skipping");
                            enriched_entries_for_catalog.push(entry);
                        } else {
                            return Err(err)
                                .with_context(|| format!("failed harvesting '{}'", entry.name));
                        }
                    }
                }
            }

            let rows_written = match parquet_writer {
                Some(pw) => pw.finish()?,
                None => total_records as u64,
            };
            if let Some(ref jpath) = jsonl_output {
                write_records_jsonl(jpath, &all_jsonl_records)?;
            }
            if let Some(ref cat_path) = pin_catalog_output {
                let mut catalog =
                    pin_catalog_from_swarm_tracker_entries(&enriched_entries_for_catalog);
                // Attach any locally saved `.torrent` paths to matching candidates
                for cand in &mut catalog.candidates {
                    if let Some(rep) = reports.iter().find(|r| {
                        r.v2_infohash.as_deref() == Some(cand.infohash.as_str())
                            || r.v1_infohash.as_deref() == Some(cand.infohash.as_str())
                    }) {
                        cand.torrent_path = rep.saved_torrent_path.clone();
                    }
                }
                if let Some(parent) = cat_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)?;
                    }
                }
                fs::write(cat_path, serde_json::to_string_pretty(&catalog)?)?;
            }

            let summary = serde_json::json!({
                "torrents_harvested": ok_count,
                "torrents_failed": err_count,
                "records_emitted": rows_written,
                "zip_tail_bytes_downloaded": total_zip_tail_bytes,
                "reports": reports,
            });
            println!("{}", serde_json::to_string_pretty(&summary)?);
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
