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
    format_bt2_uri, normalize_bt2_hash, parse_ed25519_pubkey, parse_raivo_uri, CompactDhtPointer,
    CuratorInvite, CuratorKeypair, CuratorPack, CuratorSubscription, CuratorSubscriptionStore,
    DeltaPointer, FederatedCatalogSearcher, GovernancePolicy, LibtorrentBep44Transport,
    LocalFileMirrorTransport, MultiTransportResolver, NostrEnvelopeTransport, NostrManifestEvent,
    RaivoLink, RecommendedCurator, RootManifestPayload, SignedRootManifest, TorOnionHttpTransport,
    BEP44_DEFAULT_SALT, CURATOR_PACK_SCHEMA_VERSION, MANIFEST_SCHEMA_VERSION,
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
    };

    let signed = SignedRootManifest::sign_new(payload, &kp)?;
    signed.save_json(&output)?;
    let compact = CompactDhtPointer::from_manifest(&signed, None)?;
    let compact_len = compact.to_canonical_bencode()?.len();
    let summary = serde_json::json!({
        "saved_to": output,
        "sequence": signed.payload.sequence,
        "signatures": signed.signatures.len(),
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
    store.upsert(sub)?;

    let applied_report = match manifest_path {
        Some(mp) => {
            let m = SignedRootManifest::load_json(&mp)?;
            Some(store.apply_verified_manifest(&alias, m)?)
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

