//! `curator-cli` — Phase 4 CLI for serverless Ed25519 / M-of-N root manifests,
//! `BEP 44` PKARR DHT publishing & resolution, Nostr / Tor SOCKS5h mirrors,
//! curator subscriptions, and federated deduplicated search across Phase 3 shards.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use libtorrent_bridge::{
    default_session_config, loopback_dht_session_config, LibtorrentSession,
};
use manifest::{
    format_bt2_uri, normalize_bt2_hash, parse_ed25519_pubkey, parse_raivo_uri, CodecArtifactPin,
    CompactDhtPointer, CuratorInvite, CuratorKeypair, CuratorPack, CuratorSubscription,
    CuratorSubscriptionStore, DeltaPointer, FederatedCatalogSearcher, GovernancePolicy,
    LibtorrentBep44Transport, LocalFileMirrorTransport, MultiTransportResolver,
    NostrEnvelopeTransport, NostrManifestEvent, RaivoLink, RecommendedCurator,
    RootManifestPayload, SignedRootManifest, TorOnionHttpTransport, BEP44_DEFAULT_SALT,
    CURATOR_PACK_SCHEMA_VERSION, MANIFEST_SCHEMA_VERSION,
};
use reader_core::{
    compile_sign_and_assemble_site_with_rpk, default_publish_trust_priority,
    distill_ingested_books_to_rpk, ingest_publish_sources, load_or_create_keypair,
    resolve_next_sequence, sanitize_curator_slug, PublishShardRequest,
};
use sha2::{Digest, Sha256};
use tantivy_p2p_vfs::{
    ChunkedVfsDirectory, LocalChunkFetcher, MultiShardSearcher, SearchQuery, ShardIndexManifest,
};

#[derive(Debug, Parser)]
#[command(
    name = "curator-cli",
    version,
    about = "Serverless Ed25519/M-of-N manifest governance, BEP 44 DHT / Nostr / Tor resolution, and federated catalog search"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Generate a new Ed25519 curator keypair (saved with 0600 permissions) and display PKARR URI.
    Keygen {
        #[arg(long, default_value = "curator")]
        label: String,
        #[arg(long)]
        output: PathBuf,
    },

    /// Create a canonical GovernancePolicy JSON file (SingleKey or M-of-N ThresholdQuorum).
    InitPolicy {
        /// Minimum distinct signatures required (1 for single key, M for M-of-N quorum).
        #[arg(long, default_value_t = 1)]
        threshold: usize,
        /// Authorized signer public keys (`pk:...`, `ed25519:...`, 64-hex) or paths to key JSON files.
        #[arg(long = "signer", required = true)]
        signers: Vec<String>,
        /// Optional dedicated Ed25519 pubkey (or keyfile path) used as the BEP 44 DHT slot.
        #[arg(long)]
        dht_slot_pubkey: Option<String>,
        #[arg(long)]
        output: PathBuf,
    },

    /// Build and sign a new RootManifestPayload (auto-extracts hashes from Phase 3 index_manifest.json if given).
    InitManifest {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        curator_name: String,
        #[arg(long, default_value_t = 1)]
        sequence: u64,
        /// Optional path to a GovernancePolicy JSON (used to set `curator_pubkey` for M-of-N quorums).
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Optional Phase 3 base `index_manifest.json` (auto-populates base_index_bt2 and base_manifest_sha256).
        #[arg(long)]
        base_shard_manifest: Option<PathBuf>,
        /// Explicit BitTorrent v2 infohash (`btmh:1220<hex>` or 64-hex), overrides auto-extraction.
        #[arg(long)]
        base_bt2: Option<String>,
        /// Explicit SHA-256 hex of base `index_manifest.json`, overrides auto-extraction.
        #[arg(long)]
        base_manifest_sha256: Option<String>,
        /// Repeatable Phase 3 delta `index_manifest.json` files to include in `delta_segments`.
        #[arg(long = "delta-shard-manifest")]
        delta_shard_manifests: Vec<PathBuf>,
        /// Optional BitTorrent v2 infohash of Phase 3 offline SQLite FTS5 + zstd bundle.
        #[arg(long)]
        offline_sqlite_bt2: Option<String>,
        /// Repeatable bootstrap relays/mirrors (`wss://...`, `onion:...`, `i2p:...`).
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Repeatable Web-of-Trust peer curator `raivo://subscribe?...` invite links to vouch for.
        #[arg(long = "recommend-invite")]
        recommend_invites: Vec<String>,
        /// Repeatable Stage A/B `CodecArtifactPin` JSON files (`*.pin.json` from `core-distiller train-dict`) to pin in the root manifest.
        #[arg(long = "codec-pin")]
        codec_pins: Vec<PathBuf>,
        #[arg(long)]
        output: PathBuf,
    },

    /// Append another curator's Ed25519 signature to an existing manifest (for M-of-N quorum workflows).
    CoSign {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        key: PathBuf,
        /// Optional output path (defaults to updating `--manifest` in place).
        #[arg(long)]
        output: Option<PathBuf>,
    },

    /// Strictly verify a SignedRootManifest against a pinned pubkey or M-of-N policy + optional anti-rollback floor.
    Verify {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        pubkey: Option<String>,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long)]
        min_sequence: Option<u64>,
    },

    /// Publish a verified manifest to BEP 44 Mainline DHT, Nostr relays, and/or mirror files.
    Publish {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        key: Option<PathBuf>,
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Repeatable DHT bootstrap nodes (`host:port`). Providing any enables BEP 44 DHT publish.
        #[arg(long = "dht-bootstrap")]
        dht_bootstrap: Vec<String>,
        /// Enable loopback DHT mode for local Kademlia test meshes.
        #[arg(long)]
        dht_loopback: bool,
        #[arg(long, default_value = BEP44_DEFAULT_SALT)]
        dht_salt: String,
        #[arg(long)]
        dht_mirror_hint: Option<String>,
        /// Repeatable Nostr WebSocket relays (`ws://...`).
        #[arg(long = "nostr-relay")]
        nostr_relays: Vec<String>,
        /// Optional SOCKS5h proxy (`127.0.0.1:9050`) for `.onion` relays.
        #[arg(long)]
        socks5_proxy: Option<String>,
        /// Repeatable local/mirror JSON paths to write the verified manifest to.
        #[arg(long = "mirror-file")]
        mirror_files: Vec<PathBuf>,
        #[arg(long, default_value_t = 15)]
        timeout_secs: u64,
    },

    /// Resolve the latest verified manifest across DHT, Nostr, Tor SOCKS5h `.onion`/HTTP, and file mirrors.
    Resolve {
        #[arg(long)]
        pubkey: Option<String>,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long = "dht-bootstrap")]
        dht_bootstrap: Vec<String>,
        #[arg(long)]
        dht_loopback: bool,
        #[arg(long, default_value = BEP44_DEFAULT_SALT)]
        dht_salt: String,
        #[arg(long = "nostr-relay")]
        nostr_relays: Vec<String>,
        #[arg(long = "http-mirror")]
        http_mirrors: Vec<String>,
        #[arg(long)]
        socks5_proxy: Option<String>,
        #[arg(long = "file-mirror")]
        file_mirrors: Vec<PathBuf>,
        #[arg(long)]
        watermark_file: Option<PathBuf>,
        #[arg(long)]
        min_sequence: Option<u64>,
        #[arg(long)]
        output_manifest: Option<PathBuf>,
        #[arg(long, default_value_t = 15)]
        timeout_secs: u64,
    },

    /// Add or update a curator subscription in a local subscription store (`subscriptions.json`).
    Subscribe {
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        alias: String,
        #[arg(long)]
        pubkey: Option<String>,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long, default_value_t = 50)]
        trust_priority: u32,
        #[arg(long)]
        local_shard_dir: Option<PathBuf>,
        #[arg(long = "nostr-relay")]
        nostr_relays: Vec<String>,
        #[arg(long = "mirror-url")]
        mirror_urls: Vec<String>,
        /// Optional signed manifest JSON to immediately verify and apply to this subscription.
        #[arg(long)]
        manifest: Option<PathBuf>,
    },

    /// List all configured curator subscriptions in JSON format.
    ListSubscriptions {
        #[arg(long)]
        store: PathBuf,
    },

    /// Execute a local federated search merged across subscribed curators (deduplicated by `file_sha256`).
    SearchFederated {
        #[arg(long)]
        store: Option<PathBuf>,
        /// Optional ad-hoc curator specs in `<alias>:<trust_priority>:<shard_dir>` format.
        #[arg(long = "curator")]
        curators: Vec<String>,
        #[arg(long, default_value = "")]
        text: String,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        isbn13: Option<String>,
        #[arg(long)]
        doi: Option<String>,
        #[arg(long)]
        is_stem: Option<bool>,
        #[arg(long)]
        year_min: Option<i64>,
        #[arg(long)]
        year_max: Option<i64>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },

    /// Generate a clickable `raivo://subscribe?...` 1-click invite link for any key or M-of-N quorum policy.
    Invite {
        #[arg(long)]
        alias: String,
        #[arg(long)]
        pubkey: Option<String>,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, default_value_t = 50)]
        trust_priority: u32,
        #[arg(long, default_value = BEP44_DEFAULT_SALT)]
        dht_salt: String,
        #[arg(long = "nostr-relay")]
        nostr_relays: Vec<String>,
        #[arg(long = "mirror-url")]
        mirror_urls: Vec<String>,
    },

    /// Export a shareable OPML-style Curator Pack JSON from a subscriptions store and/or `raivo://` invites.
    ExportPack {
        #[arg(long)]
        pack_name: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        maintainer: Option<String>,
        #[arg(long)]
        store: Option<PathBuf>,
        #[arg(long = "invite")]
        invites: Vec<String>,
        #[arg(long)]
        output: PathBuf,
    },

    /// Turnkey 1-command curator publisher: ingests books/Calibre/CSV/JSON/Parquet/torrents,
    /// compiles a 128 KiB multilingual Tantivy shard, signs & verifies `root_manifest.json`
    /// with automatic monotonic sequence increments, generates `raivo://subscribe?...` +
    /// `curator-pack.json`, and builds a zero-CDN static site (plus optional DHT/Nostr broadcast).
    PublishShard {
        /// Optional `curator.toml` configuration file (CLI flags override/extend config values).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Human-readable Curator / Shard name (required unless set in `--config`).
        #[arg(long)]
        name: Option<String>,
        /// Short description displayed on the static site & in curator packs.
        #[arg(long)]
        description: Option<String>,
        /// Maintainer / collective display name.
        #[arg(long)]
        maintainer: Option<String>,
        /// Optional URL/filesystem slug (derived from `--name` if omitted).
        #[arg(long)]
        slug: Option<String>,
        /// Path to Ed25519 keypair JSON (auto-generated with 0600 permissions if absent).
        #[arg(long)]
        key: Option<PathBuf>,
        /// Public static mirror base URL (e.g. `https://alice.github.io/my-books/catalog`).
        #[arg(long)]
        mirror_url: Option<String>,
        /// Repeatable local book folders or Calibre libraries (auto-detects `metadata.db`).
        #[arg(long = "books-dir")]
        books_dirs: Vec<PathBuf>,
        /// Repeatable catalog files (`.csv`, `.tsv`, `.json`, `.ndjson`, `.parquet`, or magnets).
        #[arg(long = "catalog-file")]
        catalog_files: Vec<PathBuf>,
        /// Repeatable directories containing existing `.torrent` files.
        #[arg(long = "torrents-dir")]
        torrents_dirs: Vec<PathBuf>,
        /// Output directory where the static site (`index.html`, `.nojekyll`, `catalog/*`) is written.
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// Explicit sequence number (auto-increments monotonically when omitted).
        #[arg(long)]
        sequence: Option<u64>,
        /// Default trust priority suggested in `raivo://subscribe?...` invites (1..=100).
        #[arg(long)]
        trust_priority: Option<u32>,
        /// Opt-in: distill local books into canonical `.rbk` piece-aligned `.rpk` solid packs + pinned Stage A `.zdict` codec.
        #[arg(long)]
        distill_rpk: bool,
        /// Piece length in bytes for distilled `.rpk` solid packs (power of two >= 16384; default 262144).
        #[arg(long)]
        rpk_piece_size: Option<u32>,
        /// Disable Stage A `ZstdDict` dictionary training when `--distill-rpk` is enabled (pack with solid Zstd instead).
        #[arg(long)]
        rpk_no_zstd_dict: bool,
        /// Optional custom immutable Stage A codec ID (e.g. `raivo-dict-en-prose-v1`).
        #[arg(long)]
        rpk_codec_id: Option<String>,
        /// Disable intra-frame "Git for Books" Edition-Delta deduplication inside `.rpk` frames.
        #[arg(long)]
        rpk_no_edition_deltas: bool,
        /// Maximum canonical books packed per seekable `.rpk` solid frame (default 8).
        #[arg(long)]
        rpk_max_books_per_frame: Option<usize>,
        /// Disable generating piece-aligned `catalog/shard.torrent` (enabled by default).
        #[arg(long)]
        no_torrent: bool,
        /// Also build an air-gapped zstd-compressed SQLite FTS5 offline catalog bundle.
        #[arg(long)]
        build_offline_sqlite: bool,
        /// Repeatable Nostr WebSocket relays (`wss://...`) embedded in manifest & invite.
        #[arg(long = "nostr-relay")]
        nostr_relays: Vec<String>,
        /// Broadcast the freshly signed `root_manifest.json` live to `--nostr-relay` relays.
        #[arg(long)]
        broadcast_nostr: bool,
        /// Repeatable DHT bootstrap nodes (`host:port`). Providing any broadcasts BEP 44 pointer.
        #[arg(long = "dht-bootstrap")]
        dht_bootstrap: Vec<String>,
        /// Enable loopback DHT mode for local Kademlia tests.
        #[arg(long)]
        dht_loopback: bool,
        /// BEP 44 mutable-item salt.
        #[arg(long)]
        dht_salt: Option<String>,
        /// Repeatable Web-of-Trust peer `raivo://subscribe?...` invites to vouch for.
        #[arg(long = "recommend-invite")]
        recommend_invites: Vec<String>,
        /// Optional SOCKS5h proxy (`127.0.0.1:9050`) for remote manifest checks & Nostr relays.
        #[arg(long)]
        socks5_proxy: Option<String>,
        /// Network timeout in seconds for optional live DHT/Nostr broadcast.
        #[arg(long, default_value_t = 15)]
        timeout_secs: u64,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Keygen { label, output } => cmd_keygen(label, output),
        Commands::InitPolicy {
            threshold,
            signers,
            dht_slot_pubkey,
            output,
        } => cmd_init_policy(threshold, signers, dht_slot_pubkey, output),
        Commands::InitManifest {
            key,
            curator_name,
            sequence,
            policy,
            base_shard_manifest,
            base_bt2,
            base_manifest_sha256,
            delta_shard_manifests,
            offline_sqlite_bt2,
            relays,
            recommend_invites,
            codec_pins,
            output,
        } => cmd_init_manifest(
            key,
            curator_name,
            sequence,
            policy,
            base_shard_manifest,
            base_bt2,
            base_manifest_sha256,
            delta_shard_manifests,
            offline_sqlite_bt2,
            relays,
            recommend_invites,
            codec_pins,
            output,
        ),
        Commands::CoSign {
            manifest,
            key,
            output,
        } => cmd_co_sign(manifest, key, output),
        Commands::Verify {
            manifest,
            pubkey,
            policy,
            min_sequence,
        } => cmd_verify(manifest, pubkey, policy, min_sequence),
        Commands::Publish {
            manifest,
            key,
            policy,
            dht_bootstrap,
            dht_loopback,
            dht_salt,
            dht_mirror_hint,
            nostr_relays,
            socks5_proxy,
            mirror_files,
            timeout_secs,
        } => cmd_publish(
            manifest,
            key,
            policy,
            dht_bootstrap,
            dht_loopback,
            dht_salt,
            dht_mirror_hint,
            nostr_relays,
            socks5_proxy,
            mirror_files,
            timeout_secs,
        ),
        Commands::Resolve {
            pubkey,
            policy,
            dht_bootstrap,
            dht_loopback,
            dht_salt,
            nostr_relays,
            http_mirrors,
            socks5_proxy,
            file_mirrors,
            watermark_file,
            min_sequence,
            output_manifest,
            timeout_secs,
        } => cmd_resolve(
            pubkey,
            policy,
            dht_bootstrap,
            dht_loopback,
            dht_salt,
            nostr_relays,
            http_mirrors,
            socks5_proxy,
            file_mirrors,
            watermark_file,
            min_sequence,
            output_manifest,
            timeout_secs,
        ),
        Commands::Subscribe {
            store,
            alias,
            pubkey,
            policy,
            trust_priority,
            local_shard_dir,
            nostr_relays,
            mirror_urls,
            manifest,
        } => cmd_subscribe(
            store,
            alias,
            pubkey,
            policy,
            trust_priority,
            local_shard_dir,
            nostr_relays,
            mirror_urls,
            manifest,
        ),
        Commands::ListSubscriptions { store } => {
            let reg = CuratorSubscriptionStore::load_or_default(&store)?;
            println!("{}", serde_json::to_string_pretty(&reg)?);
            Ok(())
        }
        Commands::SearchFederated {
            store,
            curators,
            text,
            format,
            language,
            isbn13,
            doi,
            is_stem,
            year_min,
            year_max,
            limit,
            offset,
        } => cmd_search_federated(
            store, curators, text, format, language, isbn13, doi, is_stem, year_min, year_max,
            limit, offset,
        ),
        Commands::Invite {
            alias,
            pubkey,
            policy,
            description,
            trust_priority,
            dht_salt,
            nostr_relays,
            mirror_urls,
        } => cmd_invite(
            alias,
            pubkey,
            policy,
            description,
            trust_priority,
            dht_salt,
            nostr_relays,
            mirror_urls,
        ),
        Commands::ExportPack {
            pack_name,
            description,
            maintainer,
            store,
            invites,
            output,
        } => cmd_export_pack(pack_name, description, maintainer, store, invites, output),
        Commands::PublishShard {
            config,
            name,
            description,
            maintainer,
            slug,
            key,
            mirror_url,
            books_dirs,
            catalog_files,
            torrents_dirs,
            output_dir,
            sequence,
            trust_priority,
            distill_rpk,
            rpk_piece_size,
            rpk_no_zstd_dict,
            rpk_codec_id,
            rpk_no_edition_deltas,
            rpk_max_books_per_frame,
            no_torrent,
            build_offline_sqlite,
            nostr_relays,
            broadcast_nostr,
            dht_bootstrap,
            dht_loopback,
            dht_salt,
            recommend_invites,
            socks5_proxy,
            timeout_secs,
        } => cmd_publish_shard(PublishShardCliArgs {
            config,
            name,
            description,
            maintainer,
            slug,
            key,
            mirror_url,
            books_dirs,
            catalog_files,
            torrents_dirs,
            output_dir,
            sequence,
            trust_priority,
            distill_rpk,
            rpk_piece_size,
            rpk_no_zstd_dict,
            rpk_codec_id,
            rpk_no_edition_deltas,
            rpk_max_books_per_frame,
            no_torrent,
            build_offline_sqlite,
            nostr_relays,
            broadcast_nostr,
            dht_bootstrap,
            dht_loopback,
            dht_salt,
            recommend_invites,
            socks5_proxy,
            timeout_secs,
        }),
    }
}

fn cmd_keygen(label: String, output: PathBuf) -> Result<()> {
    let kp = CuratorKeypair::generate()?;
    let kf = kp.save_key_file(&output, label)?;
    let summary = serde_json::json!({
        "saved_to": output,
        "label": kf.label,
        "pkarr_uri": kf.pkarr_uri,
        "ed25519_uri": kf.ed25519_uri,
        "public_key_hex": kf.public_key_hex,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn resolve_pubkey_arg(arg: &str) -> Result<[u8; 32]> {
    let p = Path::new(arg);
    if p.exists() && p.is_file() {
        let (kp, _) = CuratorKeypair::load_key_file(p)
            .with_context(|| format!("failed to load keyfile {}", p.display()))?;
        return Ok(kp.public_key_bytes());
    }
    Ok(parse_ed25519_pubkey(arg)?)
}

fn load_governance(pubkey: Option<String>, policy: Option<PathBuf>) -> Result<GovernancePolicy> {
    match (pubkey, policy) {
        (Some(_), Some(_)) => bail!("specify either --pubkey or --policy, not both"),
        (None, None) => bail!("must specify either --pubkey or --policy"),
        (Some(pk), None) => {
            let bytes = resolve_pubkey_arg(&pk)?;
            Ok(GovernancePolicy::single_key(&bytes))
        }
        (None, Some(path)) => {
            let raw = fs::read(&path)
                .with_context(|| format!("failed to read policy file {}", path.display()))?;
            let pol: GovernancePolicy = serde_json::from_slice(&raw)?;
            pol.validate()?;
            Ok(pol)
        }
    }
}

fn cmd_init_policy(
    threshold: usize,
    signers: Vec<String>,
    dht_slot_pubkey: Option<String>,
    output: PathBuf,
) -> Result<()> {
    let mut keys = Vec::with_capacity(signers.len());
    for s in &signers {
        keys.push(resolve_pubkey_arg(s)?);
    }
    let policy = if keys.len() == 1 && threshold == 1 && dht_slot_pubkey.is_none() {
        GovernancePolicy::single_key(&keys[0])
    } else {
        let slot = match dht_slot_pubkey {
            Some(ref s) => Some(resolve_pubkey_arg(s)?),
            None => None,
        };
        GovernancePolicy::threshold_quorum(threshold, keys, slot)?
    };
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(&output, serde_json::to_vec_pretty(&policy)?)?;
    let summary = serde_json::json!({
        "saved_to": output,
        "canonical_id": policy.canonical_id()?,
        "required_threshold": policy.required_threshold(),
        "policy": policy,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn sha256_file_hex(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut h = Sha256::new();
    h.update(&bytes);
    Ok(hex::encode(h.finalize()))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_init_manifest(
    key: PathBuf,
    curator_name: String,
    sequence: u64,
    policy: Option<PathBuf>,
    base_shard_manifest: Option<PathBuf>,
    base_bt2: Option<String>,
    base_manifest_sha256: Option<String>,
    delta_shard_manifests: Vec<PathBuf>,
    offline_sqlite_bt2: Option<String>,
    relays: Vec<String>,
    recommend_invites: Vec<String>,
    codec_pins: Vec<PathBuf>,
    output: PathBuf,
) -> Result<()> {
    let (kp, _) = CuratorKeypair::load_key_file(&key)?;
    let curator_pubkey = match policy {
        Some(ref pol_path) => {
            let pol: GovernancePolicy = serde_json::from_slice(&fs::read(pol_path)?)?;
            pol.canonical_id()?
        }
        None => kp.ed25519_uri(),
    };

    let (derived_bt2, derived_sha256) = match base_shard_manifest {
        Some(ref p) => {
            let sm = ShardIndexManifest::from_file(p)?;
            let sha = sha256_file_hex(p)?;
            let bt2 = sm
                .chunks_v2_infohash
                .as_deref()
                .map(|h| normalize_bt2_hash(h).map(|arr| format_bt2_uri(&arr)))
                .transpose()?;
            (bt2, Some(sha))
        }
        None => (None, None),
    };

    let final_bt2 = base_bt2
        .or(derived_bt2)
        .ok_or_else(|| anyhow!("provide --base-bt2 or a --base-shard-manifest with chunks_v2_infohash"))?;
    let final_bt2 = format_bt2_uri(&normalize_bt2_hash(&final_bt2)?);

    let final_sha = base_manifest_sha256
        .or(derived_sha256)
        .ok_or_else(|| anyhow!("provide --base-manifest-sha256 or --base-shard-manifest"))?;

    let now = now_unix_secs();
    let mut deltas = Vec::with_capacity(delta_shard_manifests.len());
    for dp in &delta_shard_manifests {
        let sm = ShardIndexManifest::from_file(dp)?;
        let sha = sha256_file_hex(dp)?;
        let bt2_raw = sm.chunks_v2_infohash.as_deref().ok_or_else(|| {
            anyhow!(
                "delta shard manifest {} is missing chunks_v2_infohash",
                dp.display()
            )
        })?;
        deltas.push(DeltaPointer {
            shard_id: sm.shard_id,
            bt2_infohash: format_bt2_uri(&normalize_bt2_hash(bt2_raw)?),
            manifest_sha256: sha,
            published_at: now,
            description: None,
        });
    }

    let mut recommended_curators = Vec::with_capacity(recommend_invites.len());
    for raw_uri in &recommend_invites {
        match parse_raivo_uri(raw_uri)? {
            RaivoLink::Subscribe(inv) => recommended_curators.push(RecommendedCurator {
                alias: inv.alias,
                governance: inv.governance,
                description: inv.description,
                suggested_priority: inv.trust_priority,
                nostr_relays: inv.nostr_relays,
                mirror_urls: inv.mirror_urls,
                local_shard_dir: inv.local_shard_dir,
            }),
            _ => bail!("--recommend-invite requires a raivo://subscribe?... URI"),
        }
    }

    let mut codec_artifacts = Vec::with_capacity(codec_pins.len());
    for pin_path in &codec_pins {
        let raw = fs::read(pin_path)
            .with_context(|| format!("failed reading --codec-pin '{}'", pin_path.display()))?;
        let pin: CodecArtifactPin = serde_json::from_slice(&raw)
            .with_context(|| format!("failed parsing CodecArtifactPin JSON '{}'", pin_path.display()))?;
        pin.validate()
            .with_context(|| format!("invalid CodecArtifactPin in '{}'", pin_path.display()))?;
        codec_artifacts.push(pin);
    }

    let payload = RootManifestPayload {
        schema_version: MANIFEST_SCHEMA_VERSION,
        curator_pubkey,
        curator_name,
        sequence,
        timestamp: now,
        base_index_bt2: final_bt2,
        base_manifest_sha256: final_sha,
        delta_segments: deltas,
        offline_sqlite_bt2: offline_sqlite_bt2
            .map(|h| normalize_bt2_hash(&h).map(|arr| format_bt2_uri(&arr)))
            .transpose()?,
        bootstrap_relays: relays,
        key_rotation: None,
        recommended_curators,
        codec_artifacts,
    };

    let signed = SignedRootManifest::sign_new(payload, &kp)?;
    signed.save_json(&output)?;
    let compact = CompactDhtPointer::from_manifest(&signed, None)?;
    let compact_len = compact.to_canonical_bencode()?.len();
    let summary = serde_json::json!({
        "saved_to": output,
        "sequence": signed.payload.sequence,
        "signatures": signed.signatures.len(),
        "codec_artifacts": signed.payload.codec_artifacts.len(),
        "bep44_compact_bytes": compact_len,
        "payload_sha256": hex::encode(signed.payload.payload_sha256()?),
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn cmd_co_sign(manifest_path: PathBuf, key_path: PathBuf, output: Option<PathBuf>) -> Result<()> {
    let (kp, _) = CuratorKeypair::load_key_file(&key_path)?;
    let mut signed = SignedRootManifest::load_json(&manifest_path)?;
    signed.co_sign(&kp)?;
    let dest = output.unwrap_or(manifest_path);
    signed.save_json(&dest)?;
    let summary = serde_json::json!({
        "saved_to": dest,
        "sequence": signed.payload.sequence,
        "added_signer": kp.public_key_hex(),
        "total_signatures": signed.signatures.len(),
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn cmd_verify(
    manifest_path: PathBuf,
    pubkey: Option<String>,
    policy_path: Option<PathBuf>,
    min_sequence: Option<u64>,
) -> Result<()> {
    let policy = load_governance(pubkey, policy_path)?;
    let signed = SignedRootManifest::load_json(&manifest_path)?;
    let report = signed.verify(&policy, min_sequence)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn build_dht_session(bootstrap_nodes: &[String], loopback: bool) -> Result<Arc<LibtorrentSession>> {
    let cfg = if loopback {
        loopback_dht_session_config()
    } else {
        default_session_config()
    };
    let session = Arc::new(LibtorrentSession::new(&cfg)?);
    for node in bootstrap_nodes {
        let (host, port_str) = node
            .rsplit_once(':')
            .ok_or_else(|| anyhow!("invalid --dht-bootstrap '{node}' (expected host:port)"))?;
        let port: u16 = port_str.parse()?;
        session.add_dht_node(host, port)?;
    }
    if !bootstrap_nodes.is_empty() {
        std::thread::sleep(Duration::from_millis(700));
    }
    Ok(session)
}

#[allow(clippy::too_many_arguments)]
fn cmd_publish(
    manifest_path: PathBuf,
    key_path: Option<PathBuf>,
    policy_path: Option<PathBuf>,
    dht_bootstrap: Vec<String>,
    dht_loopback: bool,
    dht_salt: String,
    dht_mirror_hint: Option<String>,
    nostr_relays: Vec<String>,
    socks5_proxy: Option<String>,
    mirror_files: Vec<PathBuf>,
    timeout_secs: u64,
) -> Result<()> {
    let signed = SignedRootManifest::load_json(&manifest_path)?;
    let keypair = match key_path {
        Some(ref p) => Some(CuratorKeypair::load_key_file(p)?.0),
        None => None,
    };

    // Always verify manifest before publishing anywhere!
    let policy = match policy_path {
        Some(p) => load_governance(None, Some(p))?,
        None => match &keypair {
            Some(kp) => GovernancePolicy::single_key(&kp.public_key_bytes()),
            None => bail!("provide --policy or --key so the manifest can be verified before publish"),
        },
    };
    let verified = signed.verify(&policy, None)?;
    let timeout = Duration::from_secs(timeout_secs);
    let mut results = serde_json::Map::new();
    results.insert("verified".into(), serde_json::to_value(&verified)?);

    // 1. Optional BEP 44 Mainline DHT publish
    if !dht_bootstrap.is_empty() || dht_loopback {
        let kp = keypair
            .as_ref()
            .ok_or_else(|| anyhow!("--key is required to sign the BEP 44 DHT record"))?;
        let session = build_dht_session(&dht_bootstrap, dht_loopback)?;
        let dht = LibtorrentBep44Transport::new(session, dht_salt, timeout);
        let rep = dht.publish(kp, &signed, dht_mirror_hint)?;
        results.insert("dht".into(), serde_json::to_value(&rep)?);
    }

    // 2. Optional Nostr relay publishing
    if !nostr_relays.is_empty() {
        let kp = keypair
            .as_ref()
            .ok_or_else(|| anyhow!("--key is required to wrap the Nostr kind:30078 event"))?;
        let event = NostrManifestEvent::wrap_manifest(&verified.curator_id, kp, &signed)?;
        let mut relay_reports = Vec::new();
        for url in &nostr_relays {
            let tr = match &socks5_proxy {
                Some(p) => NostrEnvelopeTransport::with_socks5_proxy(url, p, timeout),
                None => NostrEnvelopeTransport::new(url, timeout),
            };
            let msg = tr.publish_event(&event)?;
            relay_reports.push(serde_json::json!({
                "relay": url,
                "event_id": event.id,
                "status": msg,
            }));
        }
        results.insert("nostr".into(), serde_json::Value::Array(relay_reports));
    }

    // 3. Optional file mirrors
    if !mirror_files.is_empty() {
        let mut written = Vec::new();
        for path in &mirror_files {
            LocalFileMirrorTransport::new(path).publish(&signed)?;
            written.push(path.display().to_string());
        }
        results.insert("mirror_files".into(), serde_json::to_value(written)?);
    }

    println!("{}", serde_json::to_string_pretty(&results)?);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_resolve(
    pubkey: Option<String>,
    policy_path: Option<PathBuf>,
    dht_bootstrap: Vec<String>,
    dht_loopback: bool,
    dht_salt: String,
    nostr_relays: Vec<String>,
    http_mirrors: Vec<String>,
    socks5_proxy: Option<String>,
    file_mirrors: Vec<PathBuf>,
    watermark_file: Option<PathBuf>,
    min_sequence: Option<u64>,
    output_manifest: Option<PathBuf>,
    timeout_secs: u64,
) -> Result<()> {
    let policy = load_governance(pubkey, policy_path)?;
    let timeout = Duration::from_secs(timeout_secs);
    let mut resolver = MultiTransportResolver::new();

    if !dht_bootstrap.is_empty() || dht_loopback {
        let session = build_dht_session(&dht_bootstrap, dht_loopback)?;
        resolver = resolver.with_dht(LibtorrentBep44Transport::new(session, dht_salt, timeout));
    }
    for url in &nostr_relays {
        let tr = match &socks5_proxy {
            Some(p) => NostrEnvelopeTransport::with_socks5_proxy(url, p, timeout),
            None => NostrEnvelopeTransport::new(url, timeout),
        };
        resolver = resolver.add_nostr_relay(tr);
    }
    for url in &http_mirrors {
        let tr = match &socks5_proxy {
            Some(p) => TorOnionHttpTransport::via_socks5h(p, url, timeout),
            None => TorOnionHttpTransport::direct_http(url, timeout),
        };
        resolver = resolver.add_http_mirror(tr);
    }
    for path in &file_mirrors {
        resolver = resolver.add_file_mirror(LocalFileMirrorTransport::new(path));
    }
    if let Some(wm) = watermark_file {
        resolver = resolver.with_watermark_store(wm);
    }

    let res = resolver.resolve(&policy, min_sequence)?;
    if let (Some(dest), Some(ref m)) = (output_manifest, &res.manifest) {
        m.save_json(&dest)?;
    }
    println!("{}", serde_json::to_string_pretty(&res)?);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_subscribe(
    store_path: PathBuf,
    alias: String,
    pubkey: Option<String>,
    policy_path: Option<PathBuf>,
    trust_priority: u32,
    local_shard_dir: Option<PathBuf>,
    nostr_relays: Vec<String>,
    mirror_urls: Vec<String>,
    manifest_path: Option<PathBuf>,
) -> Result<()> {
    let policy = load_governance(pubkey, policy_path)?;
    let mut store = CuratorSubscriptionStore::load_or_default(&store_path)?;
    let mut sub = CuratorSubscription::new(&alias, policy, trust_priority)?;
    sub.local_shard_dir = local_shard_dir;
    sub.nostr_relays = nostr_relays;
    sub.mirror_urls = mirror_urls;
    let cid = sub.curator_id()?;
    store.upsert(sub)?;

    let applied_report = match manifest_path {
        Some(mp) => {
            let m = SignedRootManifest::load_json(&mp)?;
            Some(store.apply_verified_manifest(&cid, m)?)
        }
        None => None,
    };

    store.save_atomic(&store_path)?;
    let summary = serde_json::json!({
        "store": store_path,
        "alias": alias,
        "subscriptions_total": store.subscriptions.len(),
        "verified_manifest": applied_report,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_search_federated(
    store_path: Option<PathBuf>,
    ad_hoc_curators: Vec<String>,
    text: String,
    format: Option<String>,
    language: Option<String>,
    isbn13: Option<String>,
    doi: Option<String>,
    is_stem: Option<bool>,
    year_min: Option<i64>,
    year_max: Option<i64>,
    limit: usize,
    offset: usize,
) -> Result<()> {
    let mut fed = FederatedCatalogSearcher::new();

    if let Some(ref sp) = store_path {
        let store = CuratorSubscriptionStore::load_or_default(sp)?;
        for sub in &store.subscriptions {
            if !sub.enabled {
                continue;
            }
            if let Some(ref shard_dir) = sub.local_shard_dir {
                let searcher = open_local_shard_dir(shard_dir)?;
                fed.add_curator(&sub.alias, sub.trust_priority, searcher);
            }
        }
    }

    for spec in &ad_hoc_curators {
        let parts: Vec<&str> = spec.splitn(3, ':').collect();
        if parts.len() != 3 {
            bail!("invalid --curator '{spec}' (expected <alias>:<trust_priority>:<shard_dir>)");
        }
        let alias = parts[0];
        let prio: u32 = parts[1]
            .parse()
            .with_context(|| format!("invalid priority in --curator '{spec}'"))?;
        let dir = Path::new(parts[2]);
        let searcher = open_local_shard_dir(dir)?;
        fed.add_curator(alias, prio, searcher);
    }

    if fed.curator_count() == 0 {
        bail!("no curators configured (pass --store with local_shard_dir entries or --curator alias:priority:dir)");
    }

    let q = SearchQuery {
        text,
        format,
        language,
        isbn13,
        doi,
        is_stem,
        year_min,
        year_max,
        limit,
        offset,
        ..Default::default()
    };
    let resp = fed.search(&q)?;
    println!("{}", serde_json::to_string_pretty(&resp)?);
    Ok(())
}

fn open_local_shard_dir(dir: &Path) -> Result<MultiShardSearcher> {
    let manifest_path = dir.join("index_manifest.json");
    let sm = ShardIndexManifest::from_file(&manifest_path)
        .with_context(|| format!("failed to open shard manifest {}", manifest_path.display()))?;
    let fetcher = Arc::new(LocalChunkFetcher::new(dir));
    let vfs = ChunkedVfsDirectory::new(sm, fetcher, 64, None);
    Ok(MultiShardSearcher::open(vfs, vec![])?)
}

#[allow(clippy::too_many_arguments)]
fn cmd_invite(
    alias: String,
    pubkey: Option<String>,
    policy: Option<PathBuf>,
    description: Option<String>,
    trust_priority: u32,
    dht_salt: String,
    nostr_relays: Vec<String>,
    mirror_urls: Vec<String>,
) -> Result<()> {
    let governance = load_governance(pubkey, policy)?;
    let invite = CuratorInvite {
        alias,
        governance,
        description,
        trust_priority,
        dht_salt,
        nostr_relays,
        mirror_urls,
        local_shard_dir: None,
    };
    let uri = invite.to_uri()?;
    let summary = serde_json::json!({
        "canonical_id": invite.canonical_id()?,
        "invite_uri": uri,
        "invite": invite,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn cmd_export_pack(
    pack_name: String,
    description: Option<String>,
    maintainer: Option<String>,
    store: Option<PathBuf>,
    invites: Vec<String>,
    output: PathBuf,
) -> Result<()> {
    let mut entries: Vec<CuratorInvite> = Vec::new();
    if let Some(store_path) = store {
        let reg = CuratorSubscriptionStore::load_or_default(&store_path)?;
        for sub in &reg.subscriptions {
            entries.push(CuratorInvite::from_subscription(sub)?);
        }
    }
    for raw in &invites {
        match parse_raivo_uri(raw)? {
            RaivoLink::Subscribe(inv) => entries.push(inv),
            RaivoLink::PackInline(p) => entries.extend(p.curators),
            RaivoLink::PackUrl { .. } => {
                bail!("--invite expects a raivo://subscribe?... or inline raivo://pack?data=... URI")
            }
        }
    }
    let pack = CuratorPack {
        schema_version: CURATOR_PACK_SCHEMA_VERSION,
        pack_name,
        description,
        maintainer,
        updated_at: Some(now_unix_secs()),
        curators: entries,
    };
    let pretty = pack.to_json_pretty()?;
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(&output, &pretty)?;
    let summary = serde_json::json!({
        "saved_to": output,
        "curators": pack.curators.len(),
        "inline_uri": pack.to_inline_uri()?,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

struct PublishShardCliArgs {
    config: Option<PathBuf>,
    name: Option<String>,
    description: Option<String>,
    maintainer: Option<String>,
    slug: Option<String>,
    key: Option<PathBuf>,
    mirror_url: Option<String>,
    books_dirs: Vec<PathBuf>,
    catalog_files: Vec<PathBuf>,
    torrents_dirs: Vec<PathBuf>,
    output_dir: Option<PathBuf>,
    sequence: Option<u64>,
    trust_priority: Option<u32>,
    distill_rpk: bool,
    rpk_piece_size: Option<u32>,
    rpk_no_zstd_dict: bool,
    rpk_codec_id: Option<String>,
    rpk_no_edition_deltas: bool,
    rpk_max_books_per_frame: Option<usize>,
    no_torrent: bool,
    build_offline_sqlite: bool,
    nostr_relays: Vec<String>,
    broadcast_nostr: bool,
    dht_bootstrap: Vec<String>,
    dht_loopback: bool,
    dht_salt: Option<String>,
    recommend_invites: Vec<String>,
    socks5_proxy: Option<String>,
    timeout_secs: u64,
}

#[derive(Debug, Default)]
struct CuratorTomlConfig {
    name: Option<String>,
    description: Option<String>,
    maintainer: Option<String>,
    slug: Option<String>,
    mirror_url: Option<String>,
    key: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    trust_priority: Option<u32>,
    distill_rpk: Option<bool>,
    rpk_piece_size: Option<u32>,
    rpk_use_zstd_dict: Option<bool>,
    rpk_codec_id: Option<String>,
    rpk_enable_edition_deltas: Option<bool>,
    rpk_max_books_per_frame: Option<usize>,
    build_torrent: Option<bool>,
    build_offline_sqlite: Option<bool>,
    books_dirs: Vec<PathBuf>,
    catalog_files: Vec<PathBuf>,
    torrents_dirs: Vec<PathBuf>,
    nostr_relays: Vec<String>,
    broadcast_nostr: Option<bool>,
    dht_bootstrap: Vec<String>,
    dht_salt: Option<String>,
    recommend_invites: Vec<String>,
    socks5_proxy: Option<String>,
}

fn cmd_publish_shard(args: PublishShardCliArgs) -> Result<()> {
    let cfg = match args.config {
        Some(ref path) => load_curator_toml(path)?,
        None => CuratorTomlConfig::default(),
    };

    let name = args
        .name
        .or(cfg.name)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("provide --name or set `name = \"...\"` in --config curator.toml"))?;

    let description = args.description.or(cfg.description);
    let maintainer = args.maintainer.or(cfg.maintainer);
    let slug = args
        .slug
        .or(cfg.slug)
        .map(|s| sanitize_curator_slug(&s))
        .unwrap_or_else(|| sanitize_curator_slug(&name));
    let mirror_url = args
        .mirror_url
        .or(cfg.mirror_url)
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty());
    let key_path = args
        .key
        .or(cfg.key)
        .unwrap_or_else(|| PathBuf::from("curator.key.json"));
    let site_dir = args
        .output_dir
        .or(cfg.output_dir)
        .unwrap_or_else(|| PathBuf::from("site"));
    let trust_priority = args
        .trust_priority
        .or(cfg.trust_priority)
        .unwrap_or_else(default_publish_trust_priority)
        .clamp(1, 100);
    let distill_rpk = args.distill_rpk || cfg.distill_rpk.unwrap_or(false);
    let rpk_piece_size = args.rpk_piece_size.or(cfg.rpk_piece_size);
    let rpk_use_zstd_dict = if args.rpk_no_zstd_dict {
        false
    } else {
        cfg.rpk_use_zstd_dict.unwrap_or(true)
    };
    let rpk_codec_id = args.rpk_codec_id.or(cfg.rpk_codec_id);
    let rpk_enable_edition_deltas = if args.rpk_no_edition_deltas {
        false
    } else {
        cfg.rpk_enable_edition_deltas.unwrap_or(true)
    };
    let rpk_max_books_per_frame = args.rpk_max_books_per_frame.or(cfg.rpk_max_books_per_frame);
    let build_torrent = if args.no_torrent {
        false
    } else {
        cfg.build_torrent.unwrap_or(true)
    };
    let build_offline_sqlite = args.build_offline_sqlite || cfg.build_offline_sqlite.unwrap_or(false);
    let broadcast_nostr = args.broadcast_nostr || cfg.broadcast_nostr.unwrap_or(false);
    let dht_salt = args
        .dht_salt
        .or(cfg.dht_salt)
        .unwrap_or_else(|| BEP44_DEFAULT_SALT.to_owned());
    let socks5_proxy = args.socks5_proxy.or(cfg.socks5_proxy);

    let mut books_dirs = cfg.books_dirs;
    books_dirs.extend(args.books_dirs);
    let mut catalog_files = cfg.catalog_files;
    catalog_files.extend(args.catalog_files);
    let mut torrents_dirs = cfg.torrents_dirs;
    torrents_dirs.extend(args.torrents_dirs);
    let mut nostr_relays = cfg.nostr_relays;
    for r in args.nostr_relays {
        if !nostr_relays.iter().any(|x| x == &r) {
            nostr_relays.push(r);
        }
    }
    let mut dht_bootstrap = cfg.dht_bootstrap;
    for d in args.dht_bootstrap {
        if !dht_bootstrap.iter().any(|x| x == &d) {
            dht_bootstrap.push(d);
        }
    }
    let mut recommend_invites = cfg.recommend_invites;
    recommend_invites.extend(args.recommend_invites);

    let req = PublishShardRequest {
        name: name.clone(),
        description: description.clone(),
        maintainer: maintainer.clone(),
        slug: Some(slug.clone()),
        mirror_url: mirror_url.clone(),
        trust_priority: Some(trust_priority),
        include_local_library: false,
        pinned_only: false,
        books_dirs: books_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        catalog_files: catalog_files
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        inline_catalog_text: None,
        torrents_dirs: torrents_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        seed_local_books: false,
        distill_rpk,
        rpk_piece_size,
        rpk_use_zstd_dict,
        rpk_codec_id,
        rpk_enable_edition_deltas,
        rpk_max_books_per_frame,
        build_torrent,
        build_offline_sqlite,
        subscribe_locally: false,
        announce_nostr: false,
        nostr_relays: nostr_relays.clone(),
        recommend_invites: recommend_invites.clone(),
        output_dir: Some(site_dir.to_string_lossy().into_owned()),
        key_path: Some(key_path.to_string_lossy().into_owned()),
        sequence_override: args.sequence,
    };

    let mut ingested = ingest_publish_sources(&req, &[])
        .map_err(|e| anyhow!("failed ingesting publish sources: {e}"))?;
    if ingested.books.is_empty() {
        bail!(
            "no books were ingested; specify at least one --books-dir, --catalog-file, or --torrents-dir (or configure them in curator.toml)"
        );
    }

    let rpk_staging_dir = site_dir.join(".rpk_staging");
    let rpk_bundle = if req.distill_rpk {
        let bundle = distill_ingested_books_to_rpk(
            &mut ingested,
            &req,
            &slug,
            mirror_url.as_deref(),
            &rpk_staging_dir,
        )
        .map_err(|e| anyhow!("failed distilling books to .rpk solid pack: {e}"))?;
        if let Some(ref b) = bundle {
            ingested.warnings.extend(b.warnings.clone());
        }
        bundle
    } else {
        None
    };

    let keypair = load_or_create_keypair(&key_path, &name)
        .map_err(|e| anyhow!("failed loading/generating keypair '{}': {e}", key_path.display()))?;

    let sequence = resolve_next_sequence(
        args.sequence,
        0,
        &site_dir,
        mirror_url.as_deref(),
        socks5_proxy.as_deref(),
    );

    let docs: Vec<_> = ingested.books.iter().map(|b| b.doc.clone()).collect();
    let assembled_res = compile_sign_and_assemble_site_with_rpk(
        &docs,
        &keypair,
        &name,
        description.as_deref(),
        maintainer.as_deref(),
        &slug,
        sequence,
        trust_priority,
        mirror_url.as_deref(),
        &nostr_relays,
        &recommend_invites,
        build_torrent,
        build_offline_sqlite,
        &site_dir,
        rpk_bundle.as_ref(),
    );
    if rpk_staging_dir.exists() {
        let _ = fs::remove_dir_all(&rpk_staging_dir);
    }
    let assembled =
        assembled_res.map_err(|e| anyhow!("failed building signed curator shard site: {e}"))?;

    // Optional live broadcasts (BEP 44 DHT and/or Nostr relays)
    let timeout = Duration::from_secs(args.timeout_secs);
    let mut live_transports = serde_json::Map::new();
    let mut warnings = ingested.warnings;

    if !dht_bootstrap.is_empty() || args.dht_loopback {
        match build_dht_session(&dht_bootstrap, args.dht_loopback).and_then(|session| {
            let dht = LibtorrentBep44Transport::new(session, dht_salt.clone(), timeout);
            Ok(dht.publish(&keypair, &assembled.signed_manifest, mirror_url.clone())?)
        }) {
            Ok(rep) => {
                live_transports.insert("dht".into(), serde_json::to_value(&rep)?);
            }
            Err(err) => warnings.push(format!("BEP 44 DHT broadcast failed: {err}")),
        }
    }

    if broadcast_nostr && !nostr_relays.is_empty() {
        let curator_id = assembled.policy.canonical_id()?;
        let event =
            NostrManifestEvent::wrap_manifest(&curator_id, &keypair, &assembled.signed_manifest)?;
        let mut relay_reports = Vec::new();
        for url in &nostr_relays {
            let tr = match &socks5_proxy {
                Some(p) => NostrEnvelopeTransport::with_socks5_proxy(url, p, timeout),
                None => NostrEnvelopeTransport::new(url, timeout),
            };
            match tr.publish_event(&event) {
                Ok(msg) => relay_reports.push(serde_json::json!({
                    "relay": url,
                    "event_id": event.id,
                    "status": msg,
                })),
                Err(err) => warnings.push(format!("Nostr broadcast to '{url}' failed: {err}")),
            }
        }
        live_transports.insert("nostr".into(), serde_json::Value::Array(relay_reports));
    }

    let receipt = serde_json::json!({
        "curator_name": name,
        "slug": slug,
        "sequence": sequence,
        "pkarr_uri": assembled.pkarr_uri,
        "key_path": key_path,
        "invite_uri": assembled.invite_uri,
        "base_manifest_sha256": assembled.base_manifest_sha256,
        "shard_bt2_uri": assembled.shard_bt2_uri,
        "total_documents": docs.len(),
        "duplicates_merged": ingested.duplicates_merged,
        "detected_calibre": ingested.detected_calibre,
        "chunk_count": assembled.chunk_count,
        "total_index_bytes": assembled.total_index_bytes,
        "site_dir": assembled.site_dir,
        "catalog_dir": assembled.catalog_dir,
        "index_html_path": assembled.index_html_path,
        "root_manifest_path": assembled.root_manifest_path,
        "pack_path": assembled.pack_path,
        "shard_torrent_path": assembled.shard_torrent_path,
        "offline_sqlite_path": assembled.offline_sqlite_path,
        "library_pin_command": assembled.library_pin_command,
        "rpk_summary": assembled.rpk_summary,
        "published_transports": live_transports,
        "warnings": warnings,
    });
    println!("{}", serde_json::to_string_pretty(&receipt)?);
    Ok(())
}

/// Minimal zero-dependency `curator.toml` parser supporting comments, `[section]` headers,
/// strings, booleans, integers, and single- or multi-line string arrays. Relative paths resolve
/// against the directory containing `config_path`.
fn load_curator_toml(config_path: &Path) -> Result<CuratorTomlConfig> {
    let raw = fs::read_to_string(config_path)
        .with_context(|| format!("failed to read config '{}'", config_path.display()))?;
    let base_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut cfg = CuratorTomlConfig::default();
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let stripped = strip_toml_comment(lines[i]).trim().to_owned();
        i += 1;
        if stripped.is_empty() || stripped.starts_with('[') {
            continue;
        }
        let Some((raw_key, raw_val)) = stripped.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let mut val_buf = raw_val.trim().to_owned();

        // Accumulate multi-line array values until balanced `]`
        if val_buf.starts_with('[') && !val_buf.ends_with(']') {
            while i < lines.len() {
                let next_part = strip_toml_comment(lines[i]).trim().to_owned();
                i += 1;
                if !next_part.is_empty() {
                    val_buf.push(' ');
                    val_buf.push_str(&next_part);
                }
                if val_buf.trim_end().ends_with(']') {
                    break;
                }
            }
        }

        let resolve_rel = |p: String| -> PathBuf {
            let pb = PathBuf::from(p);
            if pb.is_absolute() {
                pb
            } else {
                base_dir.join(pb)
            }
        };

        match key.as_str() {
            "name" | "curator_name" => cfg.name = parse_toml_string(&val_buf),
            "description" => cfg.description = parse_toml_string(&val_buf),
            "maintainer" => cfg.maintainer = parse_toml_string(&val_buf),
            "slug" => cfg.slug = parse_toml_string(&val_buf),
            "mirror_url" => cfg.mirror_url = parse_toml_string(&val_buf),
            "key" | "key_path" => cfg.key = parse_toml_string(&val_buf).map(resolve_rel),
            "output_dir" | "site_dir" => {
                cfg.output_dir = parse_toml_string(&val_buf).map(resolve_rel);
            }
            "trust_priority" => cfg.trust_priority = val_buf.trim().parse::<u32>().ok(),
            "distill_rpk" => cfg.distill_rpk = parse_toml_bool(&val_buf),
            "rpk_piece_size" => cfg.rpk_piece_size = val_buf.trim().parse::<u32>().ok(),
            "rpk_use_zstd_dict" => cfg.rpk_use_zstd_dict = parse_toml_bool(&val_buf),
            "rpk_codec_id" => cfg.rpk_codec_id = parse_toml_string(&val_buf),
            "rpk_enable_edition_deltas" => {
                cfg.rpk_enable_edition_deltas = parse_toml_bool(&val_buf);
            }
            "rpk_max_books_per_frame" => {
                cfg.rpk_max_books_per_frame = val_buf.trim().parse::<usize>().ok();
            }
            "build_torrent" => cfg.build_torrent = parse_toml_bool(&val_buf),
            "build_offline_sqlite" => cfg.build_offline_sqlite = parse_toml_bool(&val_buf),
            "broadcast_nostr" => cfg.broadcast_nostr = parse_toml_bool(&val_buf),
            "dht_salt" => cfg.dht_salt = parse_toml_string(&val_buf),
            "socks5_proxy" => cfg.socks5_proxy = parse_toml_string(&val_buf),
            "books_dirs" | "books_dir" => {
                for s in parse_toml_string_list(&val_buf) {
                    cfg.books_dirs.push(resolve_rel(s));
                }
            }
            "catalog_files" | "catalog_file" => {
                for s in parse_toml_string_list(&val_buf) {
                    cfg.catalog_files.push(resolve_rel(s));
                }
            }
            "torrents_dirs" | "torrents_dir" => {
                for s in parse_toml_string_list(&val_buf) {
                    cfg.torrents_dirs.push(resolve_rel(s));
                }
            }
            "nostr_relays" | "nostr_relay" => {
                cfg.nostr_relays.extend(parse_toml_string_list(&val_buf));
            }
            "dht_bootstrap" => {
                cfg.dht_bootstrap.extend(parse_toml_string_list(&val_buf));
            }
            "recommend_invites" | "recommend_invite" => {
                cfg.recommend_invites
                    .extend(parse_toml_string_list(&val_buf));
            }
            _ => {}
        }
    }

    Ok(cfg)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next()? {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'u' => out.push(parse_toml_unicode_escape(&mut chars, 4)?),
                    'U' => out.push(parse_toml_unicode_escape(&mut chars, 8)?),
                    _ => return None,
                }
            } else if ch.is_control() && ch != '\t' {
                return None;
            } else {
                out.push(ch);
            }
        }
        if out.trim().is_empty() {
            None
        } else {
            Some(out)
        }
    } else if s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2 {
        let inner = &s[1..s.len() - 1];
        if inner.trim().is_empty() {
            None
        } else {
            Some(inner.to_owned())
        }
    } else {
        Some(s.to_owned())
    }
}

fn parse_toml_unicode_escape(chars: &mut std::str::Chars<'_>, digits: usize) -> Option<char> {
    let mut val = 0u32;
    for _ in 0..digits {
        let d = chars.next()?.to_digit(16)?;
        val = (val << 4) | d;
    }
    char::from_u32(val)
}

fn parse_toml_string_list(raw: &str) -> Vec<String> {
    let s = raw.trim();
    if !s.starts_with('[') {
        return parse_toml_string(s).into_iter().collect();
    }
    let inner = s.trim_start_matches('[').trim_end_matches(']');
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => {
                cur.push(ch);
                escaped = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                cur.push(ch);
            }
            '\'' if !in_double => {
                in_single = !in_single;
                cur.push(ch);
            }
            ',' if !in_double && !in_single => {
                if let Some(parsed) = parse_toml_string(&cur) {
                    out.push(parsed);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if let Some(parsed) = parse_toml_string(&cur) {
        out.push(parsed);
    }
    out
}

#[cfg(test)]
mod toml_escape_tests {
    use super::parse_toml_string;

    #[test]
    fn parse_toml_string_handles_windows_paths_and_escapes_in_single_pass() {
        assert_eq!(
            parse_toml_string(r#""C:\\new_books\\temp\\notes.csv""#).as_deref(),
            Some(r"C:\new_books\temp\notes.csv")
        );
        assert_eq!(
            parse_toml_string(r#""C:\\Users\\test\\\"quoted\"\\file.txt""#).as_deref(),
            Some(r#"C:\Users\test\"quoted"\file.txt"#)
        );
        assert_eq!(
            parse_toml_string(r"'C:\new\temp'").as_deref(),
            Some(r"C:\new\temp")
        );
        assert_eq!(
            parse_toml_string(r#""\u0041\nB\tC""#).as_deref(),
            Some("A\nB\tC")
        );
        assert_eq!(
            parse_toml_string(r#""dangling\\""#),
            Some(r"dangling\".to_owned())
        );
        assert_eq!(parse_toml_string(r#""bad\""#), None);
        assert_eq!(parse_toml_string(r#""bad\x""#), None);
    }
}

