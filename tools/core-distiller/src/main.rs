//! `core-distiller` — Phase 2 rolling Core Library extractor, thematic BitTorrent v2
//! packager, and Cold-to-Hot fetch/seed CLI backed by `libtorrent-rasterbar` 2.0.
//!
//! Subcommands:
//! - `distill-v2`: Reads Phase 1's `core_manifest.parquet`, extracts each winning
//!   file (from local legacy containers or live P2P swarms via zero-metadata BEP 3
//!   wire slicing), verifies cryptographic digests, arranges files into thematic
//!   bounded-size collections (`core-stem-<lang>-0001`, `core-prose-<lang>-0001`),
//!   generates BitTorrent v2 / hybrid `.torrent` files via `libtorrent-rasterbar`,
//!   and emits `v2_collections_manifest.parquet`.
//! - `fetch`: Resolves a single book/paper via Local CAS -> Hot Tier BitTorrent v2 ->
//!   Cold Tier BEP 3 wire slicing, and automatically promotes it to the Hot Tier.
//! - `seed`: Seeds a directory of BitTorrent v2/hybrid `.torrent` collections or a
//!   `CasStore` using `libtorrent-rasterbar` 2.0 (with optional I2P SAM routing).

mod emit_corpus;
mod manifest;
mod rpk_distill;
mod train_dict;
mod train_neural;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use archive_schema::MultiHasher;
use bt_slicer::{FetchRequest, HybridArchiveClient};
use clap::{Parser, Subcommand};
use container_index::{
    extract_and_verify_from_stream, TorrentMeta, VirtualTorrentStream,
};
use corpus_pack::{NeuralFallbackPolicy, DEFAULT_IMMUTABLE_DICT_BYTES};
use libtorrent_bridge::{
    create_torrent, default_session_config, loopback_session_config, LibtorrentSession,
};
use neural_codec::DEFAULT_NEURAL_CHUNK_BYTES;
use tracing::{info, warn};

use crate::emit_corpus::{run_emit_rbk_corpus, EmitRbkCorpusArgs};
use crate::manifest::{
    read_core_manifest_parquet, write_v2_manifest_parquet, CoreManifestRow, V2CollectionEntry,
};
use crate::rpk_distill::{run_distill_rpk, DistillRpkArgs};
use crate::train_dict::{run_train_dict, TrainDictArgs};
use crate::train_neural::{
    run_package_neural, run_train_neural, PackageNeuralArgs, TrainNeuralArgs,
};

#[derive(Debug, Parser)]
#[command(
    name = "core-distiller",
    version,
    about = "Phase 2 rolling Core Library BitTorrent v2 & Piece-Aligned Seekable Solid Pack (.rpk) packager"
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
    /// Extract Core Library winners from `core_manifest.parquet` and package into thematic BitTorrent v2/hybrid collections.
    DistillV2 {
        /// Path to Phase 1's `core_manifest.parquet`.
        #[arg(long)]
        manifest: PathBuf,

        /// Output directory for thematic collection folders, `.torrent` files, and `v2_collections_manifest.parquet`.
        #[arg(long)]
        output_dir: PathBuf,

        /// Optional directory of local legacy `.torrent` files (for local container extraction).
        #[arg(long)]
        torrents_dir: Option<PathBuf>,

        /// Optional directory of local legacy payload files (for local container extraction).
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Optional live Cold Tier peer endpoints (`ip:port`, repeatable) for zero-metadata BEP 3 slicing.
        #[arg(long = "cold-peer")]
        cold_peers: Vec<SocketAddr>,

        /// Enable Mainline DHT peer discovery when no `--cold-peer` or local `--data-dir` matches.
        #[arg(long, default_value_t = false)]
        enable_dht: bool,

        /// Maximum bytes per thematic collection before rolling over to shard `-0002`, `-0003`, etc. (default: 50 GB).
        #[arg(long, default_value_t = 50_000_000_000)]
        collection_max_bytes: u64,

        /// Explicit torrent piece length in bytes (0 = libtorrent auto-select).
        #[arg(long, default_value_t = 0)]
        piece_size: i32,

        /// Build pure BitTorrent v2 (`BEP 52`) collections instead of hybrid v1+v2.
        #[arg(long, default_value_t = false)]
        v2_only: bool,

        /// Also emit standalone per-file BitTorrent v2 `.torrent` files (with `BEP 19` OA WebSeeds).
        #[arg(long, default_value_t = false)]
        also_standalone_v2: bool,

        /// Continue processing remaining entries if a single source file is unreachable.
        #[arg(long, default_value_t = false)]
        skip_missing: bool,
    },

    /// Distill legacy books into piece-aligned seekable solid packs (`.rpk`) with locality sorting,
    /// intra-frame edition-delta coding, `ZstdDictV1`, Tier 2 Global Asset Pool, and BitTorrent v2/hybrid indexing.
    DistillRpk {
        /// Optional path to Phase 1's `core_manifest.parquet` (extracts from Cold Tier containers/peers).
        #[arg(long)]
        manifest: Option<PathBuf>,

        /// Optional directory of raw `.epub`, `.fb2`, `.fb2.zip`, `.pdf`, `.txt`, `.md`, or VLM-OCR JSON/JSONL books.
        #[arg(long)]
        input_dir: Option<PathBuf>,

        /// Output directory for `packs/*.rpk`, `torrents/*.torrent`, `tier2_assets/`, and `rpk_container_offsets.parquet`.
        #[arg(long)]
        output_dir: PathBuf,

        /// Optional directory of local legacy `.torrent` files (used with `--manifest`).
        #[arg(long)]
        torrents_dir: Option<PathBuf>,

        /// Optional directory of local legacy payload files (used with `--manifest`).
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Optional live Cold Tier peer endpoints (`ip:port`, repeatable) for zero-metadata BEP 3 slicing.
        #[arg(long = "cold-peer")]
        cold_peers: Vec<SocketAddr>,

        /// Enable Mainline DHT peer discovery when no `--cold-peer` or local `--data-dir` matches.
        #[arg(long, default_value_t = false)]
        enable_dht: bool,

        /// Maximum uncompressed bytes per thematic `.rpk` shard before rolling over to `-0002` (default: 4 GB).
        #[arg(long, default_value_t = 4_000_000_000)]
        collection_max_bytes: u64,

        /// BitTorrent piece length & `.rpk` solid-frame alignment boundary in bytes (power of two, default: 512 KiB).
        #[arg(long, default_value_t = 524_288)]
        piece_size: u32,

        /// Maximum books grouped into one piece-aligned solid frame (default: 16).
        #[arg(long, default_value_t = 16)]
        max_books_per_frame: usize,

        /// Zstd compression level (`1..=19`, default: 6).
        #[arg(long, default_value_t = 6)]
        zstd_level: i32,

        /// Disable per-shard `ZstdDictV1` dictionary training (uses self-contained solid Zstd frames).
        #[arg(long, default_value_t = false)]
        no_zstd_dict: bool,

        /// Optional directory of Stage A/B pinned codecs (`*.pin.json` + `<codec_id>.zdict` / `<codec_id>.rnlm`),
        /// auto-matched per `(language, domain)` shard with zero Piece 0 duplication.
        #[arg(long)]
        dict_dir: Option<PathBuf>,

        /// Optional explicit Stage A external `.zdict` dictionary file applied across all shards.
        #[arg(long)]
        dict_file: Option<PathBuf>,

        /// Optional explicit Stage B external frozen integer `.rnlm` model applied across all shards.
        #[arg(long)]
        neural_model: Option<PathBuf>,

        /// Use Stage B `NeuralAns` models loaded from `--dict-dir` (instead of Stage A `ZstdDict`).
        #[arg(long, default_value_t = false)]
        neural_ans: bool,

        /// Independent chapter-chunk size in bytes for Stage B `NeuralAns` (`1024..=131072`, default: 16 KiB).
        #[arg(long, default_value_t = DEFAULT_NEURAL_CHUNK_BYTES)]
        neural_chunk_size: usize,

        /// Per-frame safety fallback policy when using Stage B `NeuralAns`: `auto` (fallback for RNLM2, disabled for RNLM1), `always`, or `never`.
        #[arg(long, default_value = "auto")]
        neural_fallback: String,

        /// Optional immutable codec ID paired with `--dict-file` or `--neural-model`.
        #[arg(long)]
        codec_id: Option<String>,

        /// Disable intra-frame structural `EditionDelta` coding for sibling editions.
        #[arg(long, default_value_t = false)]
        no_edition_deltas: bool,

        /// Build pure BitTorrent v2 (`BEP 52`) torrents instead of hybrid v1+v2.
        #[arg(long, default_value_t = false)]
        v2_only: bool,

        /// Continue processing remaining entries if a source file is unreadable or unsupported.
        #[arg(long, default_value_t = false)]
        skip_missing: bool,
    },

    /// Train an immutable Stage A per-language/per-domain Zstandard dictionary (`raivo-dict-<lang>-<domain>-v<N>`),
    /// package it as a BitTorrent v2 `.torrent`, emit a `CodecArtifactPin` JSON for `curator-cli init-manifest --codec-pin`,
    /// and benchmark compression ratios & sub-millisecond decompression latency.
    TrainDict {
        /// Directory of canonical `.rbk` or raw `.epub`/`.fb2`/`.pdf`/`.txt`/`.md` books to train over.
        #[arg(long)]
        input_dir: PathBuf,

        /// Output directory for `<codec_id>.zdict`, `<codec_id>.zdict.torrent`, `<codec_id>.pin.json`, and benchmark report.
        #[arg(long)]
        output_dir: PathBuf,

        /// ISO 639-1 language tag (e.g. `en`, `ru`, `de`, `zh`, or `*`).
        #[arg(long, default_value = "en")]
        language: String,

        /// Thematic domain tag (e.g. `prose`, `stem`, `physics`, or `*`).
        #[arg(long, default_value = "prose")]
        domain: String,

        /// Immutable dictionary version number (`1` -> `raivo-dict-en-prose-v1`).
        #[arg(long, default_value_t = 1)]
        dict_version: u32,

        /// Optional explicit codec identifier overriding `raivo-dict-<lang>-<domain>-v<N>`.
        #[arg(long)]
        codec_id: Option<String>,

        /// Maximum dictionary size in bytes (`4096..=4194304`, default: 2 MiB).
        #[arg(long, default_value_t = DEFAULT_IMMUTABLE_DICT_BYTES)]
        max_dict_bytes: usize,

        /// Zstd compression level used for the compression benchmark (`1..=19`, default: 6).
        #[arg(long, default_value_t = 6)]
        zstd_level: i32,

        /// Repeatable HTTPS/IPFS/Tor mirror URLs (attached as `BEP 19` WebSeeds & `CodecArtifactPin.mirror_urls`).
        #[arg(long = "mirror-url")]
        mirror_urls: Vec<String>,

        /// Optional human-readable description recorded inside `<codec_id>.pin.json`.
        #[arg(long)]
        description: Option<String>,

        /// Continue processing remaining files if a source file is unreadable.
        #[arg(long, default_value_t = false)]
        skip_missing: bool,
    },

    /// Train a frozen bit-exact integer-quantized Stage B `NeuralAns` Int8 RWKV model (`.rnlm`),
    /// package it as a pure `BEP 52` BitTorrent v2 `.torrent`, emit a `CodecArtifactPin` JSON
    /// (`codec: "neural_ans"`), and benchmark metadata-conditioned bits/byte vs `zstd`.
    TrainNeuralCodec {
        /// Directory of canonical `.rbk` or raw `.epub`/`.fb2`/`.pdf`/`.txt`/`.md` books to train over.
        #[arg(long)]
        input_dir: PathBuf,

        /// Output directory for `<codec_id>.rnlm`, `<codec_id>.rnlm.torrent`, `<codec_id>.pin.json`, and benchmark report.
        #[arg(long)]
        output_dir: PathBuf,

        /// ISO 639-1 language tag (e.g. `en`, `ru`, `zh`, or `*`).
        #[arg(long, default_value = "en")]
        language: String,

        /// Thematic domain tag (e.g. `prose`, `stem`, or `*`).
        #[arg(long, default_value = "prose")]
        domain: String,

        /// Immutable model version number (`1` -> `raivo-rwkv-int8-en-prose-v1`).
        #[arg(long, default_value_t = 1)]
        model_version: u32,

        /// Optional explicit codec identifier overriding `raivo-rwkv-int8-<lang>-<domain>-v<N>`.
        #[arg(long)]
        codec_id: Option<String>,

        /// Int8 RWKV hidden width (`16..=1024`, default: 32; `1024` for 150M-param archival models).
        #[arg(long, default_value_t = 32)]
        d_model: usize,

        /// Int8 RWKV Squared-ReLU FFN width (`32..=4096`, default: 64).
        #[arg(long, default_value_t = 64)]
        d_ffn: usize,

        /// Number of Int8 RWKV layers (`1..=24`, default: 2).
        #[arg(long, default_value_t = 2)]
        n_layers: usize,

        /// Deterministic integer chunk-local cache adapter blend in Q10 (`0..=4096`, default: 1024).
        #[arg(long, default_value_t = 1_024)]
        adaptive_mix_q10: u32,

        /// Maximum byte context order (`0..=8`, default: 6) for the deterministic integer cache adapter.
        #[arg(long, default_value_t = 6)]
        adaptive_ctx_order: u32,

        /// Independent chapter-chunk size in bytes (`1024..=131072`, default: 16 KiB).
        #[arg(long, default_value_t = DEFAULT_NEURAL_CHUNK_BYTES)]
        chunk_size: usize,

        /// Number of offline readout SGD epochs (default: 1).
        #[arg(long, default_value_t = 1)]
        epochs: usize,

        /// Maximum corpus bytes scanned during offline training (default: 1 MiB).
        #[arg(long, default_value_t = 1_048_576)]
        max_train_bytes: usize,

        /// Deterministic PRNG seed for bit-reproducible model training.
        #[arg(long, default_value_t = 0x5241_4956_4f5f_5631)]
        seed: u64,

        /// Repeatable HTTPS/IPFS/Tor mirror URLs (attached as `BEP 19` WebSeeds & `CodecArtifactPin.mirror_urls`).
        #[arg(long = "mirror-url")]
        mirror_urls: Vec<String>,

        /// Optional human-readable description recorded inside `<codec_id>.pin.json`.
        #[arg(long)]
        description: Option<String>,

        /// Continue processing remaining files if a source file is unreadable.
        #[arg(long, default_value_t = false)]
        skip_missing: bool,
    },

    /// Validate an externally trained `.rnlm` (`RNLM2` or `RNLM1`) artifact, package it as a pure
    /// `BEP 52` BitTorrent v2 `.torrent`, emit a validated `CodecArtifactPin` JSON, and optionally
    /// run a strict lossless unseen-corpus benchmark against `zstd -6`, `zstd -19`, and `ZstdDict`.
    PackageNeuralCodec {
        /// Path to the externally trained `.rnlm` model file (`RNLM2` or `RNLM1`).
        #[arg(long)]
        model: PathBuf,

        /// Optional expected 64-hex SHA-256 digest verified before packaging.
        #[arg(long)]
        expected_sha256: Option<String>,

        /// Output directory for `<codec_id>.rnlm`, `<codec_id>.rnlm.torrent`, `<codec_id>.pin.json`, and `<codec_id>.report.json`.
        #[arg(long)]
        output_dir: PathBuf,

        /// ISO 639-1 language tag (e.g. `en`, `multi`, or `*`).
        #[arg(long, default_value = "multi")]
        language: String,

        /// Thematic domain tag (e.g. `prose`, `stem`, or `*`).
        #[arg(long, default_value = "all")]
        domain: String,

        /// Immutable model version number (`1` -> `raivo-rwkv7-<quant>-<lang>-<domain>-v1`).
        #[arg(long, default_value_t = 1)]
        model_version: u32,

        /// Optional explicit codec identifier overriding the auto-derived name.
        #[arg(long)]
        codec_id: Option<String>,

        /// Optional directory of held-out `.rbk` or raw books to run a lossless benchmark against `zstd -6`, `zstd -19`, and `NeuralAns`.
        #[arg(long)]
        benchmark_dir: Option<PathBuf>,

        /// Optional Stage A `.zdict` file to include in the unseen-corpus benchmark.
        #[arg(long)]
        zstd_dict: Option<PathBuf>,

        /// Independent chapter-chunk size in bytes (`1024..=131072`, default: 16 KiB).
        #[arg(long, default_value_t = DEFAULT_NEURAL_CHUNK_BYTES)]
        chunk_size: usize,

        /// Maximum books benchmarked from `--benchmark-dir` (`0` = all).
        #[arg(long, default_value_t = 0)]
        max_benchmark_books: usize,

        /// Repeatable HTTPS/IPFS/Tor mirror URLs (attached as `BEP 19` WebSeeds & `CodecArtifactPin.mirror_urls`).
        #[arg(long = "mirror-url")]
        mirror_urls: Vec<String>,

        /// Optional human-readable description recorded inside `<codec_id>.pin.json`.
        #[arg(long)]
        description: Option<String>,

        /// Continue benchmarking remaining files if a source file is unreadable.
        #[arg(long, default_value_t = false)]
        skip_missing: bool,
    },

    /// Stream NDJSON records and/or real books (`.epub`, `.fb2`, `.pdf`, `.txt`, `.md`, `.rbk`)
    /// through `canonical-ir` into a binary framed `RBKC` v1 stream of `(metadata_prompt, rbk_bytes)` pairs.
    EmitRbkCorpus {
        /// Optional NDJSON file path (`"-"` reads stdin; if both `--input` and `--books-dir` are omitted, reads stdin).
        #[arg(long)]
        input: Option<PathBuf>,

        /// Optional directory of real `.epub`, `.fb2`, `.fb2.zip`, `.pdf`, `.txt`, `.md`, `.rbk` books.
        #[arg(long)]
        books_dir: Option<PathBuf>,

        /// Optional output `.rbkc` file path (`"-"` or omitted writes binary stream to stdout and summary JSON to stderr).
        #[arg(long)]
        output: Option<PathBuf>,

        /// Optional directory to also write standalone `<seq:06>_<edition_prefix>.rbk` files.
        #[arg(long)]
        emit_rbk_dir: Option<PathBuf>,

        /// Maximum total records emitted across all sources (`0` = unlimited).
        #[arg(long, default_value_t = 0)]
        max_records: usize,

        /// Minimum NDJSON `text` byte length required to emit a record.
        #[arg(long, default_value_t = 128)]
        min_text_bytes: usize,

        /// Fallback ISO 639-1 language tag applied when a record lacks `language`.
        #[arg(long)]
        default_language: Option<String>,

        /// Fallback domain tag applied when a record lacks `domain`.
        #[arg(long)]
        default_domain: Option<String>,

        /// Skip unreadable or malformed records instead of aborting.
        #[arg(long, default_value_t = true)]
        skip_invalid: bool,
    },

    /// Fetch a single item from `core_manifest.parquet` via CAS -> Hot v2 -> Cold BEP 3 slice and promote to Hot Tier.
    Fetch {
        /// Path to Phase 1's `core_manifest.parquet`.
        #[arg(long)]
        manifest: PathBuf,

        /// Directory for the local Content-Addressed Store (CAS).
        #[arg(long)]
        cas_dir: PathBuf,

        /// Match entry by exact `file_sha256` or substring of `title`.
        #[arg(long)]
        query: String,

        /// Optional standalone Hot Tier BitTorrent v2 `.torrent` file path.
        #[arg(long)]
        hot_torrent: Option<PathBuf>,

        /// Optional Hot Tier peer endpoints (`ip:port`).
        #[arg(long = "hot-peer")]
        hot_peers: Vec<SocketAddr>,

        /// Optional Cold Tier peer endpoints (`ip:port`).
        #[arg(long = "cold-peer")]
        cold_peers: Vec<SocketAddr>,

        /// Optional path to copy the verified extracted book/paper.
        #[arg(long)]
        output_file: Option<PathBuf>,

        /// Use isolated loopback session config (no DHT/LSD/UPnP).
        #[arg(long, default_value_t = false)]
        loopback: bool,
    },

    /// Seed a directory of `.torrent` collections using `libtorrent-rasterbar` 2.0.
    Seed {
        /// Directory containing `.torrent` files to seed.
        #[arg(long)]
        torrents_dir: PathBuf,

        /// Root directory containing the collection payload folders.
        #[arg(long)]
        data_dir: PathBuf,

        /// Listen interface (e.g. `0.0.0.0:6881` or `127.0.0.1:0`).
        #[arg(long, default_value = "0.0.0.0:6881")]
        listen: String,

        /// Optional I2P SAM bridge host (e.g. `127.0.0.1`) for anonymous seeding.
        #[arg(long)]
        i2p_host: Option<String>,

        /// I2P SAM bridge port.
        #[arg(long, default_value_t = 7656)]
        i2p_port: i32,

        /// Upload rate limit in bytes/sec (0 = unlimited).
        #[arg(long, default_value_t = 0)]
        upload_limit: i32,

        /// Optional bounded run duration in seconds (0 = seed indefinitely until Ctrl-C).
        #[arg(long, default_value_t = 0)]
        duration_secs: u64,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    match cli.command {
        Commands::DistillV2 {
            manifest,
            output_dir,
            torrents_dir,
            data_dir,
            cold_peers,
            enable_dht,
            collection_max_bytes,
            piece_size,
            v2_only,
            also_standalone_v2,
            skip_missing,
        } => run_distill_v2(
            &manifest,
            &output_dir,
            torrents_dir.as_deref(),
            data_dir.as_deref(),
            &cold_peers,
            enable_dht,
            collection_max_bytes,
            piece_size,
            v2_only,
            also_standalone_v2,
            skip_missing,
        ),

        Commands::DistillRpk {
            manifest,
            input_dir,
            output_dir,
            torrents_dir,
            data_dir,
            cold_peers,
            enable_dht,
            collection_max_bytes,
            piece_size,
            max_books_per_frame,
            zstd_level,
            no_zstd_dict,
            dict_dir,
            dict_file,
            neural_model,
            neural_ans,
            neural_chunk_size,
            neural_fallback,
            codec_id,
            no_edition_deltas,
            v2_only,
            skip_missing,
        } => {
            let neural_fallback = match neural_fallback.trim().to_ascii_lowercase().as_str() {
                "auto" => NeuralFallbackPolicy::Auto,
                "always" => NeuralFallbackPolicy::Always,
                "never" => NeuralFallbackPolicy::Never,
                other => {
                    bail!(
                        "invalid --neural-fallback '{other}': expected auto, always, or never"
                    );
                }
            };
            run_distill_rpk(&DistillRpkArgs {
                manifest,
                input_dir,
                output_dir,
                torrents_dir,
                data_dir,
                cold_peers,
                enable_dht,
                collection_max_bytes,
                piece_size,
                max_books_per_frame,
                zstd_level,
                use_zstd_dict: !no_zstd_dict,
                dict_dir,
                dict_file,
                neural_model,
                use_neural_ans: neural_ans,
                neural_chunk_size,
                neural_fallback,
                codec_id,
                enable_edition_deltas: !no_edition_deltas,
                v2_only,
                skip_missing,
            })
        }

        Commands::TrainDict {
            input_dir,
            output_dir,
            language,
            domain,
            dict_version,
            codec_id,
            max_dict_bytes,
            zstd_level,
            mirror_urls,
            description,
            skip_missing,
        } => run_train_dict(&TrainDictArgs {
            input_dir,
            output_dir,
            language,
            domain,
            dict_version,
            codec_id,
            max_dict_bytes,
            zstd_level,
            mirror_urls,
            description,
            skip_missing,
        }),

        Commands::TrainNeuralCodec {
            input_dir,
            output_dir,
            language,
            domain,
            model_version,
            codec_id,
            d_model,
            d_ffn,
            n_layers,
            adaptive_mix_q10,
            adaptive_ctx_order,
            chunk_size,
            epochs,
            max_train_bytes,
            seed,
            mirror_urls,
            description,
            skip_missing,
        } => run_train_neural(&TrainNeuralArgs {
            input_dir,
            output_dir,
            language,
            domain,
            model_version,
            codec_id,
            d_model,
            d_ffn,
            n_layers,
            adaptive_mix_q10,
            adaptive_ctx_order,
            chunk_size,
            epochs,
            max_train_bytes,
            seed,
            mirror_urls,
            description,
            skip_missing,
        }),

        Commands::PackageNeuralCodec {
            model,
            expected_sha256,
            output_dir,
            language,
            domain,
            model_version,
            codec_id,
            benchmark_dir,
            zstd_dict,
            chunk_size,
            max_benchmark_books,
            mirror_urls,
            description,
            skip_missing,
        } => run_package_neural(&PackageNeuralArgs {
            model_path: model,
            expected_sha256,
            output_dir,
            language,
            domain,
            model_version,
            codec_id,
            benchmark_dir,
            zstd_dict,
            chunk_size,
            max_benchmark_books,
            mirror_urls,
            description,
            skip_missing,
        }),

        Commands::EmitRbkCorpus {
            input,
            books_dir,
            output,
            emit_rbk_dir,
            max_records,
            min_text_bytes,
            default_language,
            default_domain,
            skip_invalid,
        } => run_emit_rbk_corpus(&EmitRbkCorpusArgs {
            input,
            books_dir,
            output,
            emit_rbk_dir,
            max_records,
            min_text_bytes,
            default_language,
            default_domain,
            skip_invalid,
        }),

        Commands::Fetch {
            manifest,
            cas_dir,
            query,
            hot_torrent,
            hot_peers,
            cold_peers,
            output_file,
            loopback,
        } => run_fetch(
            &manifest,
            &cas_dir,
            &query,
            hot_torrent.as_deref(),
            &hot_peers,
            &cold_peers,
            output_file.as_deref(),
            loopback,
        ),

        Commands::Seed {
            torrents_dir,
            data_dir,
            listen,
            i2p_host,
            i2p_port,
            upload_limit,
            duration_secs,
        } => run_seed(
            &torrents_dir,
            &data_dir,
            &listen,
            i2p_host.as_deref(),
            i2p_port,
            upload_limit,
            duration_secs,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_distill_v2(
    manifest_path: &Path,
    output_dir: &Path,
    torrents_dir: Option<&Path>,
    data_dir: Option<&Path>,
    cold_peers: &[SocketAddr],
    enable_dht: bool,
    collection_max_bytes: u64,
    piece_size: i32,
    v2_only: bool,
    also_standalone_v2: bool,
    skip_missing: bool,
) -> Result<()> {
    let rows = read_core_manifest_parquet(manifest_path)?;
    if rows.is_empty() {
        bail!("core_manifest.parquet contains 0 rows");
    }

    let collections_root = output_dir.join("collections");
    let torrents_out_dir = output_dir.join("torrents");
    let standalone_out_dir = output_dir.join("standalone_v2");
    fs::create_dir_all(&collections_root)?;
    fs::create_dir_all(&torrents_out_dir)?;
    if also_standalone_v2 {
        fs::create_dir_all(&standalone_out_dir)?;
    }

    // Pre-index available local `.torrent` files by v1_infohash for fast O(1) lookup.
    let local_torrents = if let Some(tdir) = torrents_dir {
        load_torrents_by_v1_hash(tdir)?
    } else {
        HashMap::new()
    };

    // Lazily initialize a HybridArchiveClient only if network slicing is requested.
    let net_client = if !cold_peers.is_empty() || enable_dht {
        let mut cfg = if enable_dht {
            default_session_config()
        } else {
            loopback_session_config()
        };
        cfg.enable_dht = enable_dht;
        Some(HybridArchiveClient::new(output_dir.join("cas_scratch"), &cfg)?)
    } else {
        None
    };

    // Group rows by source v1_infohash so each legacy container torrent is opened
    // once in rolling order rather than thrashing across hundreds of containers.
    let mut grouped: BTreeMap<String, Vec<CoreManifestRow>> = BTreeMap::new();
    for row in rows {
        let key = row
            .container
            .as_ref()
            .and_then(|c| c.v1_infohash.clone())
            .unwrap_or_else(|| "_unindexed".to_string());
        grouped.entry(key).or_default().push(row);
    }

    struct PendingItem {
        row: CoreManifestRow,
        file_sha256: String,
        file_md5: String,
        bt2_merkle_root: String,
        byte_len: u64,
        collection_name: String,
        collection_rel_path: String,
    }

    struct BucketState {
        shard_num: u32,
        current_bytes: u64,
    }

    let mut bucket_states: HashMap<String, BucketState> = HashMap::new();
    let mut collection_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut pending_items: Vec<PendingItem> = Vec::new();
    let mut skipped_count = 0usize;

    for (v1_key, batch_rows) in grouped {
        // If local torrent + data_dir exist, open VirtualTorrentStream once for this swarm.
        let mut local_vstream = if let (Some(meta), Some(ddir)) =
            (local_torrents.get(&v1_key), data_dir)
        {
            match VirtualTorrentStream::open(meta, ddir) {
                Ok(vs) => Some((meta.total_v1_stream_length, vs)),
                Err(err) => {
                    warn!(v1_infohash = %v1_key, error = %err, "could not open local torrent stream");
                    None
                }
            }
        } else {
            None
        };

        for row in batch_rows {
            let Some(ref container_rec) = row.container else {
                if skip_missing {
                    skipped_count += 1;
                    continue;
                }
                bail!(
                    "work '{}' ({}) has no container offset entry",
                    row.title,
                    row.work_cluster_id
                );
            };

            // Extract verified raw payload either locally or via live BEP 3 wire slicing.
            let extracted_bytes = if let Some((total_len, ref mut vstream)) = local_vstream {
                extract_and_verify_from_stream(vstream, total_len, container_rec)
                    .with_context(|| format!("local extraction failed for '{}'", row.title))?
                    .bytes
            } else if let Some(ref client) = net_client {
                let mut req = FetchRequest::from_record(container_rec.clone());
                req.cold_peers = cold_peers.to_vec();
                req.auto_promote = false;
                if let Some(ref oa) = row.oa_pdf_url {
                    req.web_seeds.push(oa.clone());
                }
                match client.fetch_or_promote(&req) {
                    Ok(out) => fs::read(&out.saved_path)?,
                    Err(err) => {
                        if skip_missing {
                            warn!(title = %row.title, error = %err, "skipping unreachable item");
                            skipped_count += 1;
                            continue;
                        }
                        return Err(err.into());
                    }
                }
            } else if skip_missing {
                skipped_count += 1;
                continue;
            } else {
                bail!(
                    "no local payload or network cold peer configured to extract '{}' ({})",
                    row.title,
                    v1_key
                );
            };

            let mut hasher = MultiHasher::new();
            hasher.update(&extracted_bytes);
            let digests = hasher.finalize();
            let sha256_hex = digests.sha256_hex();
            let md5_hex = digests.md5_hex();
            let Some(bt2_root) = digests.bt2_merkle_root_hex() else {
                warn!(title = %row.title, "skipping empty 0-byte file");
                skipped_count += 1;
                continue;
            };

            // Assign to thematic bounded-size collection shard (`core-stem-en-0001`, etc.).
            let theme = if row.is_stem { "stem" } else { "prose" };
            let lang = sanitize_tag(row.language.as_deref().unwrap_or("und"));
            let bucket_prefix = format!("core-{theme}-{lang}");
            let state = bucket_states.entry(bucket_prefix.clone()).or_insert(BucketState {
                shard_num: 1,
                current_bytes: 0,
            });
            if state.current_bytes > 0 && state.current_bytes + digests.byte_len > collection_max_bytes
            {
                state.shard_num += 1;
                state.current_bytes = 0;
            }
            state.current_bytes += digests.byte_len;

            let collection_name = format!("{bucket_prefix}-{:04}", state.shard_num);
            let col_dir = collection_dirs
                .entry(collection_name.clone())
                .or_insert_with(|| collections_root.join(&collection_name))
                .clone();

            let ext = sanitize_tag(&row.format);
            let rel_path = format!("{}/{}.{}", &sha256_hex[0..2], sha256_hex, ext);
            let disk_target = col_dir.join(&rel_path);
            if let Some(parent) = disk_target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&disk_target, &extracted_bytes)?;

            if also_standalone_v2 {
                let web_seeds = row.oa_pdf_url.iter().cloned().collect();
                let single_t = create_torrent(
                    &disk_target,
                    piece_size,
                    true,
                    web_seeds,
                    format!("work:{} sha256:{}", row.work_cluster_id, sha256_hex),
                )?;
                fs::write(
                    standalone_out_dir.join(format!("{bt2_root}.torrent")),
                    &single_t.torrent_bytes,
                )?;
            }

            pending_items.push(PendingItem {
                row,
                file_sha256: sha256_hex,
                file_md5: md5_hex,
                bt2_merkle_root: bt2_root,
                byte_len: digests.byte_len,
                collection_name,
                collection_rel_path: rel_path,
            });
        }
    }

    // Package every populated thematic collection directory with `libtorrent-rasterbar` 2.0!
    struct BuiltCollection {
        v1_infohash: Option<String>,
        v2_infohash: String,
        torrent_path: PathBuf,
        piece_length: u32,
        num_pieces: u32,
        total_size: u64,
    }

    let mut built_collections: BTreeMap<String, BuiltCollection> = BTreeMap::new();
    for (col_name, col_dir) in &collection_dirs {
        let created = create_torrent(
            col_dir,
            piece_size,
            v2_only,
            vec![],
            format!("Decentralized Library Core Collection: {col_name}"),
        )
        .with_context(|| format!("libtorrent failed packaging collection '{col_name}'"))?;

        let torrent_path = torrents_out_dir.join(format!("{col_name}.torrent"));
        fs::write(&torrent_path, &created.torrent_bytes)?;

        info!(
            collection = %col_name,
            v2_infohash = %created.v2_infohash,
            v1_infohash = %created.v1_infohash,
            pieces = created.num_pieces,
            bytes = created.total_size,
            "packaged thematic BitTorrent v2 collection"
        );

        built_collections.insert(
            col_name.clone(),
            BuiltCollection {
                v1_infohash: if created.v1_infohash.is_empty() {
                    None
                } else {
                    Some(created.v1_infohash)
                },
                v2_infohash: created.v2_infohash,
                torrent_path,
                piece_length: created.piece_length,
                num_pieces: created.num_pieces,
                total_size: created.total_size,
            },
        );
    }

    let manifest_entries: Vec<V2CollectionEntry> = pending_items
        .into_iter()
        .map(|item| {
            let built = &built_collections[&item.collection_name];
            V2CollectionEntry {
                work_cluster_id: item.row.work_cluster_id,
                title: item.row.title,
                author: item.row.author,
                language: item.row.language,
                format: item.row.format,
                is_stem: item.row.is_stem,
                file_sha256: item.file_sha256,
                file_md5: item.file_md5,
                bt2_merkle_root: item.bt2_merkle_root,
                byte_len: item.byte_len,
                collection_name: item.collection_name,
                collection_v1_infohash: built.v1_infohash.clone(),
                collection_v2_infohash: built.v2_infohash.clone(),
                collection_rel_path: item.collection_rel_path,
                collection_torrent_path: built.torrent_path.to_string_lossy().into_owned(),
                oa_pdf_url: item.row.oa_pdf_url,
            }
        })
        .collect();

    let v2_manifest_path = output_dir.join("v2_collections_manifest.parquet");
    let rows_written = write_v2_manifest_parquet(&v2_manifest_path, &manifest_entries)?;

    let summary = serde_json::json!({
        "libtorrent_version": libtorrent_bridge::version(),
        "files_distilled": rows_written,
        "files_skipped": skipped_count,
        "collections_built": built_collections.len(),
        "v2_manifest_path": v2_manifest_path.to_string_lossy(),
        "collections": built_collections.iter().map(|(name, c)| {
            serde_json::json!({
                "name": name,
                "v1_infohash": c.v1_infohash,
                "v2_infohash": c.v2_infohash,
                "piece_length": c.piece_length,
                "num_pieces": c.num_pieces,
                "total_size": c.total_size,
                "torrent_path": c.torrent_path.to_string_lossy(),
            })
        }).collect::<Vec<_>>(),
    });
    let summary_path = output_dir.join("v2_collections_summary.json");
    fs::write(&summary_path, serde_json::to_string_pretty(&summary)? + "\n")?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_fetch(
    manifest_path: &Path,
    cas_dir: &Path,
    query: &str,
    hot_torrent: Option<&Path>,
    hot_peers: &[SocketAddr],
    cold_peers: &[SocketAddr],
    output_file: Option<&Path>,
    loopback: bool,
) -> Result<()> {
    let rows = read_core_manifest_parquet(manifest_path)?;
    let needle = query.to_ascii_lowercase();
    let matched = rows
        .into_iter()
        .find(|r| {
            r.container
                .as_ref()
                .and_then(|c| c.file_sha256.as_deref())
                .map(|s| s.eq_ignore_ascii_case(query))
                .unwrap_or(false)
                || r.title.to_ascii_lowercase().contains(&needle)
        })
        .with_context(|| format!("no Core Library entry matched '{query}'"))?;

    let container = matched
        .container
        .with_context(|| format!("matched entry '{}' has no container offset metadata", matched.title))?;

    let cfg = if loopback {
        loopback_session_config()
    } else {
        default_session_config()
    };
    let client = HybridArchiveClient::new(cas_dir, &cfg)?;

    let mut req = FetchRequest::from_record(container);
    req.hot_peers = hot_peers.to_vec();
    req.cold_peers = cold_peers.to_vec();
    if let Some(ht) = hot_torrent {
        req.hot_v2_torrent = Some(fs::read(ht)?);
    }
    if let Some(oa) = matched.oa_pdf_url {
        req.web_seeds.push(oa);
    }

    let outcome = client.fetch_or_promote(&req)?;
    if let Some(dest) = output_file {
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::copy(&outcome.saved_path, dest)?;
    }

    let report = serde_json::json!({
        "title": matched.title,
        "tier": format!("{:?}", outcome.tier),
        "saved_path": outcome.saved_path.to_string_lossy(),
        "file_sha256": outcome.file_sha256,
        "file_md5": outcome.file_md5,
        "bt2_merkle_root": outcome.bt2_merkle_root,
        "byte_len": outcome.byte_len,
        "raw_network_bytes_fetched": outcome.raw_network_bytes_fetched,
        "promoted_v2_infohash": outcome.promoted_v2_infohash,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn run_seed(
    torrents_dir: &Path,
    data_dir: &Path,
    listen: &str,
    i2p_host: Option<&str>,
    i2p_port: i32,
    upload_limit: i32,
    duration_secs: u64,
) -> Result<()> {
    let mut cfg = default_session_config();
    cfg.listen_interfaces = listen.to_string();
    cfg.upload_rate_limit = upload_limit;
    if let Some(host) = i2p_host {
        cfg.i2p_hostname = host.to_string();
        cfg.i2p_port = i2p_port;
        cfg.anonymous_mode = true;
    }

    let session = LibtorrentSession::new(&cfg)?;
    let mut handles = Vec::new();

    for entry in fs::read_dir(torrents_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("torrent") {
            let bytes = fs::read(&path)?;
            let hid = session.add_torrent_bytes(&bytes, data_dir, true, false, false)?;
            handles.push((path, hid));
        }
    }
    if handles.is_empty() {
        bail!("no .torrent files found in '{}'", torrents_dir.display());
    }

    info!(
        port = session.listen_port(),
        torrents = handles.len(),
        "seeding collections via libtorrent-rasterbar {}",
        libtorrent_bridge::version()
    );

    if duration_secs > 0 {
        std::thread::sleep(Duration::from_secs(duration_secs));
    } else {
        loop {
            std::thread::sleep(Duration::from_secs(30));
            for (path, hid) in &handles {
                if let Ok(st) = session.status(*hid) {
                    info!(
                        torrent = %path.file_name().unwrap_or_default().to_string_lossy(),
                        peers = st.num_peers,
                        uploaded_bytes = st.total_payload_upload,
                        "seeding heartbeat"
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn load_torrents_by_v1_hash(dir: &Path) -> Result<HashMap<String, TorrentMeta>> {
    let mut map = HashMap::new();
    if !dir.is_dir() {
        return Ok(map);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| e.eq_ignore_ascii_case("torrent"))
            .unwrap_or(false)
        {
            let meta = TorrentMeta::from_file(&path)?;
            if let Some(v1) = meta.v1_infohash_hex() {
                map.insert(v1, meta);
            }
        }
    }
    Ok(map)
}

pub(crate) fn sanitize_tag(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.is_empty() {
        "misc".to_string()
    } else {
        clean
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
