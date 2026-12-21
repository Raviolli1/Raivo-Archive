//! `search-index` — Phase 3 zero-backend static search compiler & query CLI.
//!
//! Subcommands:
//! - `compile`: Compiles `core_manifest.parquet` (+ optional `v2_collections_manifest.parquet`)
//!   into a single-segment `128 KiB` content-addressed Tantivy shard + optional BitTorrent v2/hybrid `.torrent`.
//! - `compile-delta`: Compiles incremental updates + tombstones into a lightweight delta Tantivy shard.
//! - `build-offline-sqlite`: Builds `core_catalog.sqlite` (FTS5) + trained `zstd` dictionary bundle.
//! - `query`: Queries a base shard (+ optional deltas) via local chunks, static HTTP mirror, or
//!   a live `libtorrent-rasterbar` 2.0 P2P swarm, printing ranked JSON hits + VFS byte telemetry.
//! - `query-offline`: Queries a local (or compressed `.zst` + `.zdict`) offline SQLite FTS5 catalog.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use index_compiler::{
    build_offline_sqlite_bundle, compile_tantivy_shard, decompress_offline_sqlite_bundle,
    load_documents_from_parquet, ShardCompileOptions,
};
use libtorrent_bridge::{default_session_config, loopback_session_config, LibtorrentSession};
use tantivy_p2p_vfs::{
    ChunkFetcher, ChunkedVfsDirectory, HttpChunkFetcher, LibtorrentChunkFetcher, LocalChunkFetcher,
    MultiShardSearcher, OfflineSqliteSearcher, SearchQuery, ShardIndexManifest, DEFAULT_CHUNK_SIZE,
};
use tempfile::tempdir;

#[derive(Debug, Parser)]
#[command(
    name = "search-index",
    version,
    about = "Zero-backend static sharded Tantivy & offline SQLite FTS5 compiler/query CLI"
)]
struct Cli {
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Compile Phase 1/2 Parquet manifests into a 128 KiB content-addressed Tantivy base shard.
    Compile {
        /// Path to Phase 1 `core_manifest.parquet`.
        #[arg(long)]
        manifest: PathBuf,

        /// Optional Phase 2 `v2_collections_manifest.parquet` to enrich hits with v2 collection hashes.
        #[arg(long)]
        v2_manifest: Option<PathBuf>,

        /// Output directory for `chunks/`, `index_manifest.json`, and optional `.torrent`.
        #[arg(long)]
        output_dir: PathBuf,

        /// Unique identifier for this shard (e.g. `base-2026-12`).
        #[arg(long, default_value = "base-0001")]
        shard_id: String,

        /// Fixed chunk size in bytes (power of two >= 16384; default 131072 = 128 KiB).
        #[arg(long, default_value_t = DEFAULT_CHUNK_SIZE)]
        chunk_size: u32,

        /// Skip packaging `chunks/` into a hybrid BitTorrent v2 `.torrent`.
        #[arg(long, default_value_t = false)]
        no_torrent: bool,
    },

    /// Compile an incremental delta Tantivy shard (new/updated records + optional tombstones).
    CompileDelta {
        /// Path to Parquet manifest containing only newly added or updated records.
        #[arg(long)]
        manifest: PathBuf,

        /// Optional Phase 2 `v2_collections_manifest.parquet`.
        #[arg(long)]
        v2_manifest: Option<PathBuf>,

        /// Output directory for delta shard chunks & manifest.
        #[arg(long)]
        output_dir: PathBuf,

        /// Unique delta shard ID (e.g. `delta-0001`).
        #[arg(long)]
        shard_id: String,

        /// Base shard ID this delta applies on top of.
        #[arg(long)]
        base_shard_id: String,

        /// `work_cluster_id` or `file_sha256` keys tombstoned by this delta (repeatable).
        #[arg(long = "tombstone")]
        tombstones: Vec<String>,

        /// Fixed chunk size in bytes (default 128 KiB).
        #[arg(long, default_value_t = DEFAULT_CHUNK_SIZE)]
        chunk_size: u32,

        /// Skip packaging `chunks/` into a hybrid BitTorrent v2 `.torrent`.
        #[arg(long, default_value_t = false)]
        no_torrent: bool,
    },

    /// Build the offline air-gapped SQLite FTS5 catalog + trained Zstandard dictionary bundle.
    BuildOfflineSqlite {
        /// Path to Phase 1 `core_manifest.parquet`.
        #[arg(long)]
        manifest: PathBuf,

        /// Optional Phase 2 `v2_collections_manifest.parquet`.
        #[arg(long)]
        v2_manifest: Option<PathBuf>,

        /// Output directory for `core_catalog.sqlite`, `.sqlite.zst`, `catalog.zdict`, and manifest.
        #[arg(long)]
        output_dir: PathBuf,

        /// Zstandard compression level (1..=19, default 9).
        #[arg(long, default_value_t = 9)]
        zstd_level: i32,
    },

    /// Query a static chunked Tantivy base shard (+ optional deltas) over local disk, HTTP, or live P2P.
    Query {
        /// Path to base shard's `index_manifest.json`.
        #[arg(long)]
        shard_manifest: PathBuf,

        /// Optional local directory containing `chunks/` (defaults to parent of `--shard-manifest`).
        #[arg(long)]
        chunks_dir: Option<PathBuf>,

        /// Optional dumb static HTTP mirror base URL (e.g. `http://127.0.0.1:8080`).
        #[arg(long)]
        http_base: Option<String>,

        /// Optional live P2P shard `.torrent` file (fetches chunks on demand via `libtorrent-rasterbar`).
        #[arg(long)]
        p2p_torrent: Option<PathBuf>,

        /// Optional P2P peer endpoint (`ip:port`, repeatable) for `--p2p-torrent`.
        #[arg(long = "p2p-peer")]
        p2p_peers: Vec<SocketAddr>,

        /// Optional local delta shard directories containing `index_manifest.json` + `chunks/` (repeatable, oldest->newest).
        #[arg(long = "delta-dir")]
        delta_dirs: Vec<PathBuf>,

        /// Optional persistent disk cache directory for verified chunks.
        #[arg(long)]
        cache_dir: Option<PathBuf>,

        /// Free-text search query.
        #[arg(long, default_value = "")]
        text: String,

        #[arg(long)]
        isbn13: Option<String>,

        #[arg(long)]
        doi: Option<String>,

        #[arg(long)]
        format: Option<String>,

        #[arg(long)]
        language: Option<String>,

        #[arg(long)]
        year_min: Option<i64>,

        #[arg(long)]
        year_max: Option<i64>,

        #[arg(long)]
        is_stem: Option<bool>,

        #[arg(long, default_value_t = 20)]
        limit: usize,

        #[arg(long, default_value_t = 0)]
        offset: usize,

        /// Use isolated loopback libtorrent session (when using `--p2p-torrent` locally).
        #[arg(long, default_value_t = false)]
        loopback: bool,
    },

    /// Query an offline SQLite FTS5 catalog (either raw `.sqlite` or compressed `.sqlite.zst` + `.zdict`).
    QueryOffline {
        /// Path to uncompressed `core_catalog.sqlite`.
        #[arg(long)]
        db: Option<PathBuf>,

        /// Path to compressed `core_catalog.sqlite.zst` (decompressed automatically to temp dir).
        #[arg(long)]
        compressed: Option<PathBuf>,

        /// Optional Zstandard dictionary (`catalog.zdict`) paired with `--compressed`.
        #[arg(long)]
        dict: Option<PathBuf>,

        #[arg(long, default_value = "")]
        text: String,

        #[arg(long)]
        isbn13: Option<String>,

        #[arg(long)]
        doi: Option<String>,

        #[arg(long)]
        format: Option<String>,

        #[arg(long)]
        language: Option<String>,

        #[arg(long)]
        year_min: Option<i64>,

        #[arg(long)]
        year_max: Option<i64>,

        #[arg(long)]
        is_stem: Option<bool>,

        #[arg(long, default_value_t = 20)]
        limit: usize,

        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    match cli.command {
        Commands::Compile {
            manifest,
            v2_manifest,
            output_dir,
            shard_id,
            chunk_size,
            no_torrent,
        } => {
            let docs = load_documents_from_parquet(&manifest, v2_manifest.as_deref())?;
            let compiled = compile_tantivy_shard(
                &docs,
                &output_dir,
                &ShardCompileOptions {
                    shard_id,
                    is_delta: false,
                    base_shard_id: None,
                    chunk_size,
                    build_torrent: !no_torrent,
                    ..Default::default()
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&compiled.manifest)?);
            Ok(())
        }

        Commands::CompileDelta {
            manifest,
            v2_manifest,
            output_dir,
            shard_id,
            base_shard_id,
            tombstones,
            chunk_size,
            no_torrent,
        } => {
            let docs = load_documents_from_parquet(&manifest, v2_manifest.as_deref())?;
            let compiled = compile_tantivy_shard(
                &docs,
                &output_dir,
                &ShardCompileOptions {
                    shard_id,
                    is_delta: true,
                    base_shard_id: Some(base_shard_id),
                    chunk_size,
                    tombstones,
                    build_torrent: !no_torrent,
                    ..Default::default()
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&compiled.manifest)?);
            Ok(())
        }

        Commands::BuildOfflineSqlite {
            manifest,
            v2_manifest,
            output_dir,
            zstd_level,
        } => {
            let docs = load_documents_from_parquet(&manifest, v2_manifest.as_deref())?;
            let compiled = build_offline_sqlite_bundle(&docs, &output_dir, zstd_level)?;
            println!("{}", serde_json::to_string_pretty(&compiled.manifest)?);
            Ok(())
        }

        Commands::Query {
            shard_manifest,
            chunks_dir,
            http_base,
            p2p_torrent,
            p2p_peers,
            delta_dirs,
            cache_dir,
            text,
            isbn13,
            doi,
            format,
            language,
            year_min,
            year_max,
            is_stem,
            limit,
            offset,
            loopback,
        } => {
            let base_manifest = ShardIndexManifest::from_file(&shard_manifest)?;
            let _temp_stage = tempdir()?;

            let fetcher: Arc<dyn ChunkFetcher> = if let Some(tpath) = p2p_torrent {
                let tbytes = fs::read(&tpath)?;
                let cfg = if loopback {
                    loopback_session_config()
                } else {
                    default_session_config()
                };
                let session = Arc::new(LibtorrentSession::new(&cfg)?);
                Arc::new(LibtorrentChunkFetcher::open(
                    session,
                    &tbytes,
                    _temp_stage.path(),
                    p2p_peers,
                    Duration::from_secs(20),
                )?)
            } else if let Some(url) = http_base {
                Arc::new(HttpChunkFetcher::new(&url, Duration::from_secs(10))?)
            } else {
                let root = chunks_dir.unwrap_or_else(|| {
                    shard_manifest
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new("."))
                        .to_path_buf()
                });
                Arc::new(LocalChunkFetcher::new(root))
            };

            let base_vfs = ChunkedVfsDirectory::new(base_manifest, fetcher, 256, cache_dir);
            let mut delta_vfs_list = Vec::with_capacity(delta_dirs.len());
            for ddir in delta_dirs {
                let dm = ShardIndexManifest::from_file(&ddir.join("index_manifest.json"))?;
                let df: Arc<dyn ChunkFetcher> = Arc::new(LocalChunkFetcher::new(&ddir));
                delta_vfs_list.push(ChunkedVfsDirectory::new(dm, df, 64, None));
            }

            let searcher = MultiShardSearcher::open(base_vfs, delta_vfs_list)?;
            let q = SearchQuery {
                text,
                isbn13,
                doi,
                format,
                language,
                year_min,
                year_max,
                is_stem,
                limit,
                offset,
                ..Default::default()
            };
            let response = searcher.search(&q)?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }

        Commands::QueryOffline {
            db,
            compressed,
            dict,
            text,
            isbn13,
            doi,
            format,
            language,
            year_min,
            year_max,
            is_stem,
            limit,
            offset,
        } => {
            let _tmp = tempdir()?;
            let db_path = if let Some(p) = db {
                p
            } else if let Some(comp) = compressed {
                let effective_dict = dict.or_else(|| {
                    let sibling = comp.parent()?.join("catalog.zdict");
                    sibling.is_file().then_some(sibling)
                });
                let dest = _tmp.path().join("decompressed.sqlite");
                decompress_offline_sqlite_bundle(&comp, effective_dict.as_deref(), &dest, None)?;
                dest
            } else {
                anyhow::bail!("provide either --db or --compressed");
            };

            let searcher = OfflineSqliteSearcher::open(&db_path)
                .with_context(|| format!("failed opening '{}'", db_path.display()))?;
            let q = SearchQuery {
                text,
                isbn13,
                doi,
                format,
                language,
                year_min,
                year_max,
                is_stem,
                limit,
                offset,
                ..Default::default()
            };
            let response = searcher.search(&q)?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
    }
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
