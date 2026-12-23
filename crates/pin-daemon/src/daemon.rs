//! Headless `Library@Home` auto-pinning daemon engine (`PinDaemon`), catalog loaders,
//! and crash-safe atomic `pin_state.json` persistence.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use container_index::TorrentMeta;
use libtorrent_bridge::LibtorrentSession;
use manifest::{normalize_bt2_hash, SignedRootManifest};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::balancer::{
    BalancerConfig, PinnedShardSnapshot, RebalancePlan, ShardTier, SwarmCandidate,
    WeightedRarityBalancer,
};
use crate::bep33::{LibtorrentBep33Scraper, SwarmScrapeEstimate, SwarmScraper};
use crate::error::PinDaemonError;
use crate::external::{
    effective_magnet_uri, ExternalHintScraper, PinBackendConfig, QbittorrentDriver, WatchDirDriver,
};
use crate::privacy::{KillSwitchDecision, KillSwitchSupervisor, PrivacyHealthStatus, PrivacyTransport};

/// On-disk JSON catalog listing shards eligible for volunteer auto-pinning.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinCatalogFile {
    pub schema_version: u32,
    pub candidates: Vec<SwarmCandidate>,
}

/// Loads auto-pinning candidates from:
/// 1. A directory containing `.torrent` files (parsed via Phase 1 [`TorrentMeta`]),
/// 2. A [`PinCatalogFile`] JSON file (`{ "schema_version": 1, "candidates": [...] }`), or
/// 3. A Phase 4 [`SignedRootManifest`] JSON file (extracts `base_index_bt2`, `delta_segments`,
///    and optional `offline_sqlite_bt2` as `SearchIndex` magnet candidates).
pub fn load_candidates_from_path(path: &Path) -> Result<Vec<SwarmCandidate>, PinDaemonError> {
    if path.is_dir() {
        let mut out = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("torrent") {
                let bytes = fs::read(&p)?;
                let meta = TorrentMeta::from_bytes(&bytes)?;
                let infohash = meta
                    .v2_infohash_hex()
                    .or_else(|| meta.v1_infohash_hex())
                    .ok_or_else(|| {
                        PinDaemonError::InvalidCatalog(format!(
                            "torrent {} has neither v1 nor v2 infohash",
                            p.display()
                        ))
                    })?;
                let shard_id = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("shard")
                    .to_owned();
                let tier = infer_tier_from_name(&shard_id);
                let size_bytes: u64 = meta
                    .files
                    .iter()
                    .filter(|f| !f.is_pad)
                    .map(|f| f.length)
                    .sum();
                out.push(SwarmCandidate {
                    shard_id,
                    infohash,
                    size_bytes,
                    tier,
                    torrent_path: Some(p),
                    magnet_uri: None,
                    web_seeds: vec![],
                    direct_peers: vec![],
                    tracker_seeders: None,
                });
            }
        }
        out.sort_by(|a, b| a.shard_id.cmp(&b.shard_id));
        return Ok(out);
    }

    let raw = fs::read(path)?;
    if let Ok(cat) = serde_json::from_slice::<PinCatalogFile>(&raw) {
        return Ok(cat.candidates);
    }
    if let Ok(root) = serde_json::from_slice::<SignedRootManifest>(&raw) {
        return candidates_from_signed_manifest(&root);
    }

    Err(PinDaemonError::InvalidCatalog(format!(
        "could not parse {} as a .torrent directory, PinCatalogFile JSON, or SignedRootManifest JSON",
        path.display()
    )))
}

/// Extracts BitTorrent v2 shard candidates (`base_index_bt2`, `delta_segments`, and optional
/// `offline_sqlite_bt2`) from a verified [`SignedRootManifest`].
pub fn candidates_from_signed_manifest(
    root: &SignedRootManifest,
) -> Result<Vec<SwarmCandidate>, PinDaemonError> {
    let mut out = Vec::new();
    let base_hex = hex::encode(normalize_bt2_hash(&root.payload.base_index_bt2)?);
    out.push(SwarmCandidate {
        shard_id: format!(
            "{}-base-seq{}",
            root.payload.curator_name, root.payload.sequence
        ),
        infohash: base_hex.clone(),
        size_bytes: 512 * 1024 * 1024, // Conservative default estimate when torrent metadata isn't local yet
        tier: ShardTier::SearchIndex,
        torrent_path: None,
        magnet_uri: Some(format!("magnet:?xt=urn:btmh:1220{base_hex}")),
        web_seeds: vec![],
        direct_peers: vec![],
        tracker_seeders: None,
    });
    for delta in &root.payload.delta_segments {
        let dh = hex::encode(normalize_bt2_hash(&delta.bt2_infohash)?);
        out.push(SwarmCandidate {
            shard_id: delta.shard_id.clone(),
            infohash: dh.clone(),
            size_bytes: 32 * 1024 * 1024,
            tier: ShardTier::SearchIndex,
            torrent_path: None,
            magnet_uri: Some(format!("magnet:?xt=urn:btmh:1220{dh}")),
            web_seeds: vec![],
            direct_peers: vec![],
            tracker_seeders: None,
        });
    }
    if let Some(ref offline) = root.payload.offline_sqlite_bt2 {
        let oh = hex::encode(normalize_bt2_hash(offline)?);
        out.push(SwarmCandidate {
            shard_id: format!("{}-offline-sqlite", root.payload.curator_name),
            infohash: oh.clone(),
            size_bytes: 1_500_000_000,
            tier: ShardTier::SearchIndex,
            torrent_path: None,
            magnet_uri: Some(format!("magnet:?xt=urn:btmh:1220{oh}")),
            web_seeds: vec![],
            direct_peers: vec![],
            tracker_seeders: None,
        });
    }
    Ok(out)
}

fn infer_tier_from_name(name: &str) -> ShardTier {
    let low = name.to_ascii_lowercase();
    if low.contains("index") || low.contains("base") || low.contains("delta") || low.contains("sqlite") {
        ShardTier::SearchIndex
    } else if low.contains("core") {
        ShardTier::CoreLibrary
    } else {
        ShardTier::CommunityShard
    }
}

/// Persistent state for a single shard pinned by this `Library@Home` node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedShardRecord {
    pub shard_id: String,
    pub infohash: String,
    pub size_bytes: u64,
    pub tier: ShardTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnet_uri: Option<String>,
    /// File path dropped inside `--watch-dir` (tracked so surplus eviction deletes only
    /// files written by `library-pin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_file_path: Option<PathBuf>,
    pub pinned_at: u64,
    pub last_estimated_seeds: f64,
    pub bytes_downloaded: u64,
    pub bytes_uploaded: u64,
    pub is_seeding: bool,
}

/// Crash-safe atomic `pin_state.json` store persisted inside `storage_dir`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinStateStore {
    pub schema_version: u32,
    pub pinned: Vec<PinnedShardRecord>,
}

impl Default for PinStateStore {
    fn default() -> Self {
        Self {
            schema_version: 1,
            pinned: Vec::new(),
        }
    }
}

impl PinStateStore {
    pub fn load_or_default(path: &Path) -> Result<Self, PinDaemonError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read(path)?;
        let mut store: Self = serde_json::from_slice(&raw)?;
        if store.schema_version == 0 {
            store.schema_version = 1;
        }
        Ok(store)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), PinDaemonError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn total_pinned_bytes(&self) -> u64 {
        self.pinned.iter().map(|p| p.size_bytes).sum()
    }

    pub fn snapshots(&self) -> Vec<PinnedShardSnapshot> {
        self.pinned
            .iter()
            .map(|p| PinnedShardSnapshot {
                shard_id: p.shard_id.clone(),
                infohash: p.infohash.clone(),
                size_bytes: p.size_bytes,
                tier: p.tier,
            })
            .collect()
    }
}

/// Full configuration for starting a [`PinDaemon`] instance.
#[derive(Debug, Clone)]
pub struct PinDaemonConfig {
    pub storage_dir: PathBuf,
    pub transport: PrivacyTransport,
    pub backend: PinBackendConfig,
    pub balancer: BalancerConfig,
    pub download_rate_limit: i32,
    pub upload_rate_limit: i32,
    pub dht_bootstrap_nodes: Vec<String>,
    pub probe_timeout: Duration,
    pub scrape_timeout: Duration,
    pub auto_resume_on_recovery: bool,
}

/// Live per-shard telemetry snapshot combining persisted `pin_state.json` metadata
/// with real-time `libtorrent-rasterbar` rates, peer counts, and progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveShardStatus {
    pub shard_id: String,
    pub infohash: String,
    pub tier: ShardTier,
    pub size_bytes: u64,
    pub pinned_at: u64,
    pub last_estimated_seeds: f64,
    pub bytes_downloaded: u64,
    pub bytes_uploaded: u64,
    pub upload_ratio: f64,
    pub download_rate_bps: i32,
    pub upload_rate_bps: i32,
    pub progress_pct: f64,
    pub num_peers: i32,
    pub num_seeds: i32,
    pub is_seeding: bool,
    pub is_paused: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_message: String,
}

/// Structured report emitted after each rebalance cycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebalanceCycleReport {
    pub privacy_decision: KillSwitchDecision,
    pub transport: String,
    pub listen_port: u16,
    pub scraped_swarms: usize,
    pub plan: RebalancePlan,
    pub active_pins: Vec<PinnedShardRecord>,
    pub total_pinned_bytes: u64,
    pub total_uploaded_bytes: u64,
}

enum ActiveBackend {
    Embedded {
        session: Arc<LibtorrentSession>,
        /// Lowercase infohash -> active `libtorrent` handle ID.
        active_handles: HashMap<String, i64>,
    },
    WatchDir(WatchDirDriver),
    Qbittorrent(Box<QbittorrentDriver>),
}

/// Running headless `Library@Home` daemon managing either a privacy-hardened embedded
/// `libtorrent-rasterbar` session, an external `--watch-dir`, or an external `--qbittorrent-url`
/// seedbox client, alongside rarity balancing and disk-budget enforcement.
pub struct PinDaemon {
    storage_dir: PathBuf,
    state_path: PathBuf,
    supervisor: KillSwitchSupervisor,
    balancer: WeightedRarityBalancer,
    backend: ActiveBackend,
    dht_bootstrap_nodes: Vec<String>,
    scrape_timeout: Duration,
    state: PinStateStore,
    startup_health: PrivacyHealthStatus,
}

impl PinDaemon {
    /// Verifies backend/transport pre-flight (fail-closed!), initializes the configured backend,
    /// and restores any previously pinned shards from `pin_state.json`.
    pub fn start(cfg: PinDaemonConfig) -> Result<Self, PinDaemonError> {
        let balancer = WeightedRarityBalancer::new(cfg.balancer)?;
        let supervisor = KillSwitchSupervisor::new(
            cfg.transport,
            cfg.probe_timeout,
            cfg.auto_resume_on_recovery,
        );

        fs::create_dir_all(&cfg.storage_dir)?;
        let state_path = cfg.storage_dir.join("pin_state.json");
        let state = PinStateStore::load_or_default(&state_path)?;

        let (startup_health, backend) = match cfg.backend {
            PinBackendConfig::EmbeddedLibtorrent => {
                let bootstrap_csv = cfg.dht_bootstrap_nodes.join(",");
                let (health, session_cfg) = supervisor.build_verified_session_config(
                    cfg.download_rate_limit,
                    cfg.upload_rate_limit,
                    &bootstrap_csv,
                )?;
                fs::create_dir_all(cfg.storage_dir.join("shards"))?;
                let session = Arc::new(LibtorrentSession::new(&session_cfg)?);
                for node in &cfg.dht_bootstrap_nodes {
                    if let Some((host, port_str)) = node.rsplit_once(':') {
                        if let Ok(port) = port_str.parse::<u16>() {
                            let _ = session.add_dht_node(host, port);
                        }
                    }
                }
                (
                    health,
                    ActiveBackend::Embedded {
                        session,
                        active_handles: HashMap::new(),
                    },
                )
            }
            PinBackendConfig::WatchDir { watch_dir } => {
                let driver = WatchDirDriver::new(watch_dir)?;
                let detail = format!(
                    "External watch-dir ready at {} (no duplicate libtorrent engine)",
                    driver.watch_dir().display()
                );
                let health = PrivacyHealthStatus {
                    transport: "watch-dir".to_owned(),
                    healthy: true,
                    detail,
                };
                (health, ActiveBackend::WatchDir(driver))
            }
            PinBackendConfig::Qbittorrent(qcfg) => {
                let mut driver = QbittorrentDriver::connect(qcfg)?;
                let _ = driver.list_torrents(true)?;
                let detail = format!(
                    "Connected to qBittorrent {} at {} (tag: {}; no duplicate libtorrent engine)",
                    driver.client_version(),
                    driver.base_url(),
                    driver.tag()
                );
                let health = PrivacyHealthStatus {
                    transport: "qbittorrent".to_owned(),
                    healthy: true,
                    detail,
                };
                (health, ActiveBackend::Qbittorrent(Box::new(driver)))
            }
        };

        let mut daemon = Self {
            storage_dir: cfg.storage_dir,
            state_path,
            supervisor,
            balancer,
            backend,
            dht_bootstrap_nodes: cfg.dht_bootstrap_nodes,
            scrape_timeout: cfg.scrape_timeout,
            state,
            startup_health,
        };

        if matches!(daemon.backend, ActiveBackend::Embedded { .. }) {
            daemon.restore_persisted_pins()?;
        } else if matches!(daemon.backend, ActiveBackend::Qbittorrent(_)) {
            daemon.sync_qbit_state(false);
        }

        Ok(daemon)
    }

    pub fn startup_health(&self) -> &PrivacyHealthStatus {
        &self.startup_health
    }

    pub fn session(&self) -> Option<&Arc<LibtorrentSession>> {
        match &self.backend {
            ActiveBackend::Embedded { session, .. } => Some(session),
            ActiveBackend::WatchDir(_) | ActiveBackend::Qbittorrent(_) => None,
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            ActiveBackend::Embedded { .. } => "libtorrent",
            ActiveBackend::WatchDir(_) => "watch-dir",
            ActiveBackend::Qbittorrent(_) => "qbittorrent",
        }
    }

    pub fn listen_port(&self) -> u16 {
        match &self.backend {
            ActiveBackend::Embedded { session, .. } => session.listen_port(),
            ActiveBackend::WatchDir(_) | ActiveBackend::Qbittorrent(_) => 0,
        }
    }

    pub fn state(&self) -> &PinStateStore {
        &self.state
    }

    pub fn balancer_config(&self) -> &BalancerConfig {
        self.balancer.config()
    }

    pub fn transport_name(&self) -> &'static str {
        match &self.backend {
            ActiveBackend::Embedded { .. } => self.supervisor.transport().name(),
            ActiveBackend::WatchDir(_) => "watch-dir",
            ActiveBackend::Qbittorrent(_) => "qbittorrent",
        }
    }

    /// Evaluates the embedded session's privacy kill-switch immediately (pausing libtorrent
    /// on any transport drop or I2P alert). Returns `Healthy` for external backends.
    pub fn enforce_privacy_kill_switch(&mut self) -> KillSwitchDecision {
        match &self.backend {
            ActiveBackend::Embedded { session, .. } => {
                self.supervisor.enforce_live_health(session)
            }
            ActiveBackend::WatchDir(_) => KillSwitchDecision::Healthy {
                detail: "external watch-dir backend".to_owned(),
            },
            ActiveBackend::Qbittorrent(_) => KillSwitchDecision::Healthy {
                detail: "external qbittorrent backend".to_owned(),
            },
        }
    }

    /// Refreshes live per-shard counters from the active backend (`libtorrent-rasterbar`,
    /// `--qbittorrent-url`, or `--watch-dir`) without touching disk and returns structured
    /// telemetry for status dashboards / APIs.
    pub fn live_shard_statuses(&mut self) -> Vec<LiveShardStatus> {
        match &mut self.backend {
            ActiveBackend::Embedded {
                session,
                active_handles,
            } => {
                let mut out = Vec::with_capacity(self.state.pinned.len());
                for rec in &mut self.state.pinned {
                    let live = active_handles
                        .get(&rec.infohash.to_ascii_lowercase())
                        .and_then(|&hid| session.status(hid).ok());

                    let (
                        download_rate_bps,
                        upload_rate_bps,
                        progress_pct,
                        num_peers,
                        num_seeds,
                        is_paused,
                        error_message,
                    ) = if let Some(st) = live {
                        rec.bytes_downloaded = st.total_payload_download;
                        rec.bytes_uploaded = st.total_payload_upload;
                        rec.is_seeding = st.is_seeding;
                        if st.total_size > 0 && rec.size_bytes == 0 {
                            rec.size_bytes = st.total_size;
                        }
                        let progress = if st.is_seeding || st.is_finished {
                            100.0
                        } else if st.total_wanted > 0 {
                            ((st.total_wanted_done as f64 / st.total_wanted as f64) * 100.0)
                                .clamp(0.0, 100.0)
                        } else if rec.size_bytes > 0 {
                            ((rec.bytes_downloaded as f64 / rec.size_bytes as f64) * 100.0)
                                .clamp(0.0, 100.0)
                        } else {
                            0.0
                        };
                        (
                            st.download_payload_rate.max(0),
                            st.upload_payload_rate.max(0),
                            progress,
                            st.num_peers.max(0),
                            st.num_seeds.max(0),
                            st.is_paused,
                            st.error_message,
                        )
                    } else {
                        let progress = if rec.is_seeding {
                            100.0
                        } else if rec.size_bytes > 0 {
                            ((rec.bytes_downloaded as f64 / rec.size_bytes as f64) * 100.0)
                                .clamp(0.0, 100.0)
                        } else {
                            0.0
                        };
                        (0, 0, progress, 0, 0, false, String::new())
                    };

                    out.push(build_live_shard_status(
                        rec,
                        download_rate_bps,
                        upload_rate_bps,
                        progress_pct,
                        num_peers,
                        num_seeds,
                        is_paused,
                        error_message,
                    ));
                }
                out
            }
            ActiveBackend::WatchDir(_) => self
                .state
                .pinned
                .iter()
                .map(|rec| {
                    build_live_shard_status(rec, 0, 0, 100.0, 0, 0, false, String::new())
                })
                .collect(),
            ActiveBackend::Qbittorrent(driver) => {
                let torrents = driver
                    .list_torrents(false)
                    .map(|slice| slice.to_vec())
                    .unwrap_or_default();
                let mut out = Vec::with_capacity(self.state.pinned.len());
                for rec in &mut self.state.pinned {
                    let needle = rec.infohash.to_ascii_lowercase();
                    if let Some(t) = torrents.iter().find(|t| t.matches_infohash(&needle)) {
                        rec.bytes_downloaded = t.downloaded_bytes;
                        rec.bytes_uploaded = t.uploaded_bytes;
                        rec.is_seeding = t.is_seeding;
                        if t.size_bytes > 0 {
                            rec.size_bytes = t.size_bytes;
                        }
                        out.push(build_live_shard_status(
                            rec,
                            t.download_rate_bps,
                            t.upload_rate_bps,
                            t.progress_pct,
                            t.num_peers,
                            t.num_seeds,
                            t.is_paused,
                            String::new(),
                        ));
                    } else {
                        let progress = if rec.is_seeding { 100.0 } else { 0.0 };
                        out.push(build_live_shard_status(
                            rec,
                            0,
                            0,
                            progress,
                            0,
                            0,
                            false,
                            String::new(),
                        ));
                    }
                }
                out
            }
        }
    }

    /// Creates a live [`LibtorrentBep33Scraper`] wired to this daemon's embedded session.
    ///
    /// Panics if called on an external backend (`--watch-dir` / `--qbittorrent-url`);
    /// prefer [`PinDaemon::create_scraper`] which works across all backends.
    pub fn live_bep33_scraper(&self) -> LibtorrentBep33Scraper {
        match &self.backend {
            ActiveBackend::Embedded { session, .. } => LibtorrentBep33Scraper::new(
                Arc::clone(session),
                self.dht_bootstrap_nodes.clone(),
                self.scrape_timeout,
            ),
            ActiveBackend::WatchDir(_) | ActiveBackend::Qbittorrent(_) => {
                panic!("live_bep33_scraper requires embedded libtorrent backend; use create_scraper()")
            }
        }
    }

    /// Creates the appropriate [`SwarmScraper`] for the active backend:
    /// - Embedded `libtorrent`: live `BEP 33` DHT Bloom-filter scraper.
    /// - External `--watch-dir` / `--qbittorrent-url`: tracker/seedbox hint scraper (no duplicate DHT).
    pub fn create_scraper(&mut self, candidates: &[SwarmCandidate]) -> Box<dyn SwarmScraper> {
        match &mut self.backend {
            ActiveBackend::Embedded { session, .. } => Box::new(LibtorrentBep33Scraper::new(
                Arc::clone(session),
                self.dht_bootstrap_nodes.clone(),
                self.scrape_timeout,
            )),
            ActiveBackend::WatchDir(_) => Box::new(ExternalHintScraper::from_candidates_and_hints(
                candidates,
                &HashMap::new(),
            )),
            ActiveBackend::Qbittorrent(driver) => {
                let _ = driver.list_torrents(false);
                let hints = driver.seed_hints();
                Box::new(ExternalHintScraper::from_candidates_and_hints(
                    candidates,
                    &hints,
                ))
            }
        }
    }

    /// Executes one full health check -> scrape -> weighted rebalance -> pin/evict cycle.
    pub fn run_rebalance_cycle(
        &mut self,
        candidates: &[SwarmCandidate],
        scraper: &dyn SwarmScraper,
    ) -> Result<RebalanceCycleReport, PinDaemonError> {
        // 1. Strict live backend/privacy verification before ANY swarm activity!
        let privacy_decision = match &mut self.backend {
            ActiveBackend::Embedded { session, .. } => {
                let dec = self.supervisor.enforce_live_health(session);
                if let KillSwitchDecision::Tripped { reason } = dec {
                    return Err(PinDaemonError::KillSwitchTripped(reason));
                }
                dec
            }
            ActiveBackend::WatchDir(driver) => {
                driver.verify_writable()?;
                KillSwitchDecision::Healthy {
                    detail: format!("Watch directory writable: {}", driver.watch_dir().display()),
                }
            }
            ActiveBackend::Qbittorrent(driver) => {
                let count = driver.list_torrents(true)?.len();
                KillSwitchDecision::Healthy {
                    detail: format!(
                        "qBittorrent {} reachable ({} total torrents on seedbox)",
                        driver.client_version(),
                        count
                    ),
                }
            }
        };

        // 2. Refresh live stats & deduplicate against existing external torrents
        let external_unmanaged_hashes = match &self.backend {
            ActiveBackend::Embedded { .. } => {
                self.refresh_active_stats();
                std::collections::HashSet::new()
            }
            ActiveBackend::WatchDir(_) => std::collections::HashSet::new(),
            ActiveBackend::Qbittorrent(_) => {
                self.sync_qbit_state(true);
                match &self.backend {
                    ActiveBackend::Qbittorrent(driver) => {
                        let pinned_set: std::collections::HashSet<String> = self
                            .state
                            .pinned
                            .iter()
                            .map(|p| p.infohash.to_ascii_lowercase())
                            .collect();
                        driver
                            .existing_hash_set()
                            .into_iter()
                            .filter(|h| !pinned_set.contains(h))
                            .collect()
                    }
                    _ => std::collections::HashSet::new(),
                }
            }
        };

        let eligible_candidates: Vec<SwarmCandidate> = candidates
            .iter()
            .filter(|c| !external_unmanaged_hashes.contains(&c.infohash.to_ascii_lowercase()))
            .cloned()
            .collect();

        // 3. Scrape unique infohashes across eligible candidates + currently pinned shards
        let mut estimates: HashMap<String, SwarmScrapeEstimate> = HashMap::new();
        for ih in eligible_candidates
            .iter()
            .map(|c| c.infohash.as_str())
            .chain(self.state.pinned.iter().map(|p| p.infohash.as_str()))
        {
            let key = ih.to_ascii_lowercase();
            if estimates.contains_key(&key) {
                continue;
            }
            match scraper.scrape(ih) {
                Ok(est) => {
                    estimates.insert(key, est);
                }
                Err(err) => {
                    warn!(infohash = %ih, %err, "BEP 33 scrape failed; treating as 0 seeds");
                    estimates.insert(
                        key,
                        SwarmScrapeEstimate {
                            infohash: ih.to_owned(),
                            estimated_seeds: 0.0,
                            estimated_peers: 0.0,
                            compact_peers_count: 0,
                            nodes_queried: 0,
                            nodes_responded: 0,
                            used_bep33_bloom: false,
                        },
                    );
                }
            }
        }

        for rec in &mut self.state.pinned {
            if let Some(est) = estimates.get(&rec.infohash.to_ascii_lowercase()) {
                rec.last_estimated_seeds = est.estimated_seeds;
            }
        }

        // 4. Plan weighted anti-stampede pins & surplus evictions strictly within disk budget
        let snapshots = self.state.snapshots();
        let plan = self
            .balancer
            .plan(&eligible_candidates, &snapshots, &estimates)?;

        // 5. Execute evictions FIRST so disk footprint never exceeds budget
        for ev in &plan.evict {
            let key = ev.infohash.to_ascii_lowercase();
            let prev_record = self
                .state
                .pinned
                .iter()
                .find(|p| p.infohash.eq_ignore_ascii_case(&ev.infohash))
                .cloned();
            match &mut self.backend {
                ActiveBackend::Embedded {
                    session,
                    active_handles,
                } => {
                    if let Some(hid) = active_handles.remove(&key) {
                        let _ = session.remove_torrent(hid, true);
                    }
                    remove_shard_dir_safely(&self.storage_dir, &ev.shard_id);
                }
                ActiveBackend::WatchDir(driver) => {
                    if let Some(ref rec) = prev_record {
                        driver.remove_dropped(rec);
                    }
                }
                ActiveBackend::Qbittorrent(driver) => {
                    driver.delete_torrent(&ev.infohash)?;
                }
            }
            self.state
                .pinned
                .retain(|p| !p.infohash.eq_ignore_ascii_case(&ev.infohash));
            info!(shard_id = %ev.shard_id, reason = %ev.reason, "evicted surplus shard");
        }

        // 6. Add newly selected pins to the active backend
        let cand_map: HashMap<String, &SwarmCandidate> = eligible_candidates
            .iter()
            .map(|c| (c.infohash.to_ascii_lowercase(), c))
            .collect();
        let now = now_unix_secs();

        for decision in &plan.pin {
            let key = decision.infohash.to_ascii_lowercase();
            if let Some(cand) = cand_map.get(&key) {
                let mut watch_file_path: Option<PathBuf> = None;
                let mut initial_seeding = false;

                match &mut self.backend {
                    ActiveBackend::Embedded {
                        session,
                        active_handles,
                    } => {
                        let hid = attach_candidate_to_session(session, &self.storage_dir, cand)?;
                        active_handles.insert(key, hid);
                    }
                    ActiveBackend::WatchDir(driver) => {
                        watch_file_path = Some(driver.drop_candidate(cand)?);
                        initial_seeding = true;
                    }
                    ActiveBackend::Qbittorrent(driver) => {
                        driver.add_candidate(cand)?;
                    }
                }

                self.state.pinned.push(PinnedShardRecord {
                    shard_id: cand.shard_id.clone(),
                    infohash: cand.infohash.clone(),
                    size_bytes: cand.size_bytes,
                    tier: cand.tier,
                    torrent_path: cand.torrent_path.clone(),
                    magnet_uri: Some(effective_magnet_uri(cand)),
                    watch_file_path,
                    pinned_at: now,
                    last_estimated_seeds: decision.estimated_seeds,
                    bytes_downloaded: 0,
                    bytes_uploaded: 0,
                    is_seeding: initial_seeding,
                });
                info!(
                    shard_id = %cand.shard_id,
                    backend = self.backend_name(),
                    estimated_seeds = decision.estimated_seeds,
                    size_bytes = cand.size_bytes,
                    "pinned under-replicated shard"
                );
            }
        }

        match &mut self.backend {
            ActiveBackend::Embedded { .. } => self.refresh_active_stats(),
            ActiveBackend::WatchDir(driver) => {
                driver.sync_magnets_manifest(&self.state.pinned)?;
            }
            ActiveBackend::Qbittorrent(_) => self.sync_qbit_state(true),
        }

        self.state.save_atomic(&self.state_path)?;

        let total_pinned_bytes = self.state.total_pinned_bytes();
        let total_uploaded_bytes = self.state.pinned.iter().map(|p| p.bytes_uploaded).sum();

        Ok(RebalanceCycleReport {
            privacy_decision,
            transport: self.transport_name().to_owned(),
            listen_port: self.listen_port(),
            scraped_swarms: estimates.len(),
            plan,
            active_pins: self.state.pinned.clone(),
            total_pinned_bytes,
            total_uploaded_bytes,
        })
    }

    /// Blocks up to `timeout` until every active pinned torrent reaches `is_seeding == true`,
    /// returning the count of shards actively seeding.
    pub fn wait_for_active_pins_seeding(
        &mut self,
        timeout: Duration,
    ) -> Result<usize, PinDaemonError> {
        let deadline = Instant::now() + timeout;
        loop {
            match &self.backend {
                ActiveBackend::Embedded { .. } => self.refresh_active_stats(),
                ActiveBackend::WatchDir(_) => {
                    return Ok(self.state.pinned.len());
                }
                ActiveBackend::Qbittorrent(_) => self.sync_qbit_state(true),
            }
            let seeding_count = self.state.pinned.iter().filter(|p| p.is_seeding).count();
            if !self.state.pinned.is_empty() && seeding_count == self.state.pinned.len() {
                self.state.save_atomic(&self.state_path)?;
                return Ok(seeding_count);
            }
            if Instant::now() >= deadline {
                self.state.save_atomic(&self.state_path)?;
                return Ok(seeding_count);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn restore_persisted_pins(&mut self) -> Result<(), PinDaemonError> {
        let existing = self.state.pinned.clone();
        if let ActiveBackend::Embedded {
            session,
            active_handles,
        } = &mut self.backend
        {
            for rec in &existing {
                let cand = SwarmCandidate {
                    shard_id: rec.shard_id.clone(),
                    infohash: rec.infohash.clone(),
                    size_bytes: rec.size_bytes,
                    tier: rec.tier,
                    torrent_path: rec.torrent_path.clone(),
                    magnet_uri: rec.magnet_uri.clone(),
                    web_seeds: vec![],
                    direct_peers: vec![],
                    tracker_seeders: None,
                };
                match attach_candidate_to_session(session, &self.storage_dir, &cand) {
                    Ok(hid) => {
                        active_handles.insert(rec.infohash.to_ascii_lowercase(), hid);
                    }
                    Err(err) => {
                        warn!(shard_id = %rec.shard_id, %err, "failed to restore persisted pin");
                    }
                }
            }
        }
        Ok(())
    }

    fn refresh_active_stats(&mut self) {
        if let ActiveBackend::Embedded {
            session,
            active_handles,
        } = &self.backend
        {
            for rec in &mut self.state.pinned {
                if let Some(&hid) = active_handles.get(&rec.infohash.to_ascii_lowercase()) {
                    if let Ok(st) = session.status(hid) {
                        rec.bytes_downloaded = st.total_payload_download;
                        rec.bytes_uploaded = st.total_payload_upload;
                        rec.is_seeding = st.is_seeding;
                    }
                }
            }
        }
    }

    /// Synchronizes `self.state.pinned` counters against live qBittorrent torrents and adopts
    /// any pre-existing torrents carrying our configured `raivo-archive` tag so disk-budget
    /// enforcement stays accurate across restarts or desktop Seedbox Mode pushes.
    fn sync_qbit_state(&mut self, force_refresh: bool) {
        let torrents = match &mut self.backend {
            ActiveBackend::Qbittorrent(driver) => match driver.list_torrents(force_refresh) {
                Ok(slice) => slice.to_vec(),
                Err(err) => {
                    warn!(%err, "failed refreshing qBittorrent torrents");
                    return;
                }
            },
            _ => return,
        };

        for rec in &mut self.state.pinned {
            let needle = rec.infohash.to_ascii_lowercase();
            if let Some(t) = torrents.iter().find(|t| t.matches_infohash(&needle)) {
                rec.bytes_downloaded = t.downloaded_bytes;
                rec.bytes_uploaded = t.uploaded_bytes;
                rec.is_seeding = t.is_seeding;
                if t.size_bytes > 0 {
                    rec.size_bytes = t.size_bytes;
                }
            }
        }

        let now = now_unix_secs();
        for t in torrents.iter().filter(|t| t.tagged_managed) {
            let already_tracked = self.state.pinned.iter().any(|rec| {
                let needle = rec.infohash.to_ascii_lowercase();
                t.matches_infohash(&needle)
            });
            if !already_tracked && !t.hash.is_empty() {
                let ih = t
                    .infohash_v2
                    .clone()
                    .or_else(|| t.infohash_v1.clone())
                    .unwrap_or_else(|| t.hash.clone());
                let name = if t.name.trim().is_empty() {
                    let short_ih: String = ih.chars().take(12).collect();
                    format!("qbit-{short_ih}")
                } else {
                    t.name.clone()
                };
                self.state.pinned.push(PinnedShardRecord {
                    shard_id: name.clone(),
                    infohash: ih,
                    size_bytes: t.size_bytes,
                    tier: infer_tier_from_name(&name),
                    torrent_path: None,
                    magnet_uri: None,
                    watch_file_path: None,
                    pinned_at: now,
                    last_estimated_seeds: f64::from(t.num_complete.max(t.num_seeds).max(0)),
                    bytes_downloaded: t.downloaded_bytes,
                    bytes_uploaded: t.uploaded_bytes,
                    is_seeding: t.is_seeding,
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_live_shard_status(
    rec: &PinnedShardRecord,
    download_rate_bps: i32,
    upload_rate_bps: i32,
    progress_pct: f64,
    num_peers: i32,
    num_seeds: i32,
    is_paused: bool,
    error_message: String,
) -> LiveShardStatus {
    let ratio_denom = if rec.bytes_downloaded > 0 {
        rec.bytes_downloaded
    } else if rec.is_seeding && rec.size_bytes > 0 {
        rec.size_bytes
    } else {
        0
    };
    let upload_ratio = if ratio_denom > 0 {
        rec.bytes_uploaded as f64 / ratio_denom as f64
    } else {
        0.0
    };

    LiveShardStatus {
        shard_id: rec.shard_id.clone(),
        infohash: rec.infohash.clone(),
        tier: rec.tier,
        size_bytes: rec.size_bytes,
        pinned_at: rec.pinned_at,
        last_estimated_seeds: rec.last_estimated_seeds,
        bytes_downloaded: rec.bytes_downloaded,
        bytes_uploaded: rec.bytes_uploaded,
        upload_ratio,
        download_rate_bps,
        upload_rate_bps,
        progress_pct,
        num_peers,
        num_seeds,
        is_seeding: rec.is_seeding,
        is_paused,
        error_message,
    }
}

fn attach_candidate_to_session(
    session: &LibtorrentSession,
    storage_dir: &Path,
    cand: &SwarmCandidate,
) -> Result<i64, PinDaemonError> {
    let shards_root = storage_dir.join("shards");
    let save_dir = shard_save_dir_for(storage_dir, &cand.shard_id);
    if save_dir.parent() != Some(shards_root.as_path()) {
        return Err(PinDaemonError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid shard save directory '{}'", save_dir.display()),
        )));
    }
    if let Ok(meta) = fs::symlink_metadata(&save_dir) {
        if meta.file_type().is_symlink() {
            return Err(PinDaemonError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing symlink shard directory '{}'", save_dir.display()),
            )));
        }
    }
    fs::create_dir_all(&save_dir)?;
    let canon_shards_root = fs::canonicalize(&shards_root)?;
    let canon_save = fs::canonicalize(&save_dir)?;
    if canon_save == canon_shards_root || canon_save.parent() != Some(canon_shards_root.as_path()) {
        return Err(PinDaemonError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "shard directory '{}' escapes shards root",
                save_dir.display()
            ),
        )));
    }

    let handle_id = if let Some(ref tp) = cand.torrent_path {
        let bytes = fs::read(tp)?;
        session.add_torrent_bytes(&bytes, &canon_save, false, false, false)?
    } else if let Some(ref magnet) = cand.magnet_uri {
        session.add_magnet_uri(magnet, &canon_save, false, false)?
    } else {
        let magnet = if cand.infohash.len() == 64 {
            format!("magnet:?xt=urn:btmh:1220{}", cand.infohash)
        } else {
            format!("magnet:?xt=urn:btih:{}", cand.infohash)
        };
        session.add_magnet_uri(&magnet, &canon_save, false, false)?
    };

    if !session.is_i2p_only() {
        for url in &cand.web_seeds {
            let _ = session.add_url_seed(handle_id, url);
        }
        for peer in &cand.direct_peers {
            if let Some((ip, port_str)) = peer.rsplit_once(':') {
                if let Ok(port) = port_str.parse::<u16>() {
                    let _ = session.connect_peer(handle_id, ip, port);
                }
            }
        }
    }

    Ok(handle_id)
}

fn shard_save_dir_for(storage_dir: &Path, shard_id: &str) -> PathBuf {
    let raw_clean: String = shard_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = raw_clean.trim_matches(|c| c == '_' || c == '-');
    let clean: String = trimmed.chars().take(64).collect();
    let digest = hex::encode(Sha256::digest(shard_id.as_bytes()));
    let dir_name = if clean.is_empty() {
        format!("shard_{}", &digest[..16])
    } else if clean != shard_id {
        format!("{clean}_{}", &digest[..12])
    } else {
        clean
    };
    storage_dir.join("shards").join(dir_name)
}

fn remove_shard_dir_safely(storage_dir: &Path, shard_id: &str) {
    let shards_root = storage_dir.join("shards");
    let shard_dir = shard_save_dir_for(storage_dir, shard_id);
    if shard_dir.parent() != Some(shards_root.as_path()) {
        warn!(
            shard_id = %shard_id,
            path = %shard_dir.display(),
            "refusing to evict shard directory outside shards root"
        );
        return;
    }
    let meta = match fs::symlink_metadata(&shard_dir) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(shard_id = %shard_id, %err, "failed inspecting shard directory before eviction");
            return;
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        warn!(
            shard_id = %shard_id,
            path = %shard_dir.display(),
            "refusing to evict symlink or non-directory shard path"
        );
        return;
    }
    let (Ok(canon_shards_root), Ok(canon_shard)) =
        (fs::canonicalize(&shards_root), fs::canonicalize(&shard_dir))
    else {
        return;
    };
    if canon_shard == canon_shards_root || canon_shard.parent() != Some(canon_shards_root.as_path())
    {
        warn!(
            shard_id = %shard_id,
            path = %canon_shard.display(),
            "refusing to evict shard directory escaping canonical shards root"
        );
        return;
    }
    if let Err(err) = fs::remove_dir_all(&canon_shard) {
        warn!(
            shard_id = %shard_id,
            path = %canon_shard.display(),
            %err,
            "failed removing evicted shard directory"
        );
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use libtorrent_bridge::{create_torrent, loopback_dht_session_config, loopback_session_config};
    use tempfile::tempdir;

    /// Full live loopback `Library@Home` end-to-end test:
    /// 1. Origin Seeder seeds two real BitTorrent v2/hybrid shards (`shard_healthy` and `shard_rare`).
    /// 2. Live 3-node loopback DHT mesh has `shard_healthy` announced as a seeder (`~1.0` seeds on BEP 33)
    ///    while `shard_rare` has `0.0` seeds on BEP 33.
    /// 3. `PinDaemon` (with `target_redundancy = 1` and budget fitting strictly 1 shard) runs a real
    ///    `LibtorrentBep33Scraper` rebalance cycle: skips `shard_healthy`, pins & downloads `shard_rare`
    ///    from Origin Seeder, verifies it reaches `is_seeding == true`, and persists `pin_state.json`!
    /// 4. An independent Reader peer downloads `shard_rare` directly from `PinDaemon` (proving the
    ///    volunteer node is now actively serving the rescued shard to the swarm!).
    #[test]
    fn live_loopback_pin_daemon_scrapes_bep33_rescues_rarest_shard_and_seeds_to_peer() {
        let tmp = tempdir().unwrap();
        let origin_dir = tmp.path().join("origin");
        let daemon_dir = tmp.path().join("daemon_storage");
        let reader_dir = tmp.path().join("reader");
        fs::create_dir_all(&origin_dir).unwrap();
        fs::create_dir_all(&reader_dir).unwrap();

        let healthy_data: Vec<u8> = (0..65_536).map(|i| ((i * 13 + 3) % 251) as u8).collect();
        let rare_data: Vec<u8> = (0..65_536).map(|i| ((i * 29 + 17) % 251) as u8).collect();

        let healthy_file = origin_dir.join("healthy_pack.bin");
        let rare_file = origin_dir.join("rare_math_pack.bin");
        fs::write(&healthy_file, &healthy_data).unwrap();
        fs::write(&rare_file, &rare_data).unwrap();

        let t_healthy = create_torrent(&healthy_file, 16_384, false, vec![], "healthy").unwrap();
        let t_rare = create_torrent(&rare_file, 16_384, false, vec![], "rare").unwrap();

        let t_healthy_path = tmp.path().join("healthy_pack.torrent");
        let t_rare_path = tmp.path().join("rare_math_pack.torrent");
        fs::write(&t_healthy_path, &t_healthy.torrent_bytes).unwrap();
        fs::write(&t_rare_path, &t_rare.torrent_bytes).unwrap();

        // 1. Spin up 3 loopback DHT nodes + a separate non-DHT origin seeder hosting both torrents
        //    so `h_rare` is NOT implicitly announced to the DHT before BEP 33 scraping.
        let dht_cfg = loopback_dht_session_config();
        let dht_nodes: Vec<LibtorrentSession> = (0..3)
            .map(|_| LibtorrentSession::new(&dht_cfg).unwrap())
            .collect();
        let dht_ports: Vec<u16> = dht_nodes
            .iter()
            .map(LibtorrentSession::listen_port)
            .collect();
        for (i, n) in dht_nodes.iter().enumerate() {
            for (j, &p) in dht_ports.iter().enumerate() {
                if i != j {
                    n.add_dht_node("127.0.0.1", p).unwrap();
                }
            }
        }

        let origin_seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let h_healthy = origin_seeder
            .add_torrent_bytes(&t_healthy.torrent_bytes, &origin_dir, true, false, false)
            .unwrap();
        let h_rare = origin_seeder
            .add_torrent_bytes(&t_rare.torrent_bytes, &origin_dir, true, false, false)
            .unwrap();
        origin_seeder
            .wait_for_seeding(h_healthy, Duration::from_secs(5))
            .unwrap();
        origin_seeder
            .wait_for_seeding(h_rare, Duration::from_secs(5))
            .unwrap();

        std::thread::sleep(Duration::from_millis(800));
        // Announce ONLY `healthy` on the DHT as a seeder so BEP 33 sees ~1.0 seed for healthy vs 0.0 for rare!
        dht_nodes[1]
            .dht_announce(&t_healthy.v2_infohash, dht_ports[1], true)
            .unwrap();
        std::thread::sleep(Duration::from_millis(700));

        let bootstrap: Vec<String> = dht_ports
            .iter()
            .map(|p| format!("127.0.0.1:{p}"))
            .collect();

        // 2. Start PinDaemon with budget fitting strictly 1 shard (80 KB) and target_redundancy = 1
        let mut bcfg = BalancerConfig::with_budget(80_000);
        bcfg.target_redundancy = 1;
        let mut daemon = PinDaemon::start(PinDaemonConfig {
            storage_dir: daemon_dir.clone(),
            transport: PrivacyTransport::Clearnet {
                listen_interfaces: "127.0.0.1:0".into(),
                enable_dht: true,
                dht_loopback_mode: true,
            },
            backend: PinBackendConfig::EmbeddedLibtorrent,
            balancer: bcfg,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            dht_bootstrap_nodes: bootstrap,
            probe_timeout: Duration::from_secs(2),
            scrape_timeout: Duration::from_secs(5),
            auto_resume_on_recovery: true,
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(600));

        let origin_peer = format!("127.0.0.1:{}", origin_seeder.listen_port());
        let candidates = vec![
            SwarmCandidate {
                shard_id: "healthy-pack".into(),
                infohash: t_healthy.v2_infohash.clone(),
                size_bytes: t_healthy.total_size,
                tier: ShardTier::CoreLibrary,
                torrent_path: Some(t_healthy_path),
                magnet_uri: None,
                web_seeds: vec![],
                direct_peers: vec![origin_peer.clone()],
                tracker_seeders: None,
            },
            SwarmCandidate {
                shard_id: "rare-math-pack".into(),
                infohash: t_rare.v2_infohash.clone(),
                size_bytes: t_rare.total_size,
                tier: ShardTier::CoreLibrary,
                torrent_path: Some(t_rare_path),
                magnet_uri: None,
                web_seeds: vec![],
                direct_peers: vec![origin_peer],
                tracker_seeders: None,
            },
        ];

        let scraper = daemon.live_bep33_scraper();
        let report = daemon.run_rebalance_cycle(&candidates, &scraper).unwrap();
        assert_eq!(report.plan.pin.len(), 1);
        assert_eq!(
            report.plan.pin[0].shard_id, "rare-math-pack",
            "PinDaemon must rescue the 0-seed rare shard instead of the already-seeded shard"
        );

        let seeding = daemon
            .wait_for_active_pins_seeding(Duration::from_secs(10))
            .unwrap();
        assert_eq!(seeding, 1, "PinDaemon must finish downloading and seed rare-math-pack");
        assert!(daemon_dir.join("pin_state.json").is_file());

        // 3. Independent Reader downloads `rare-math-pack` DIRECTLY from PinDaemon!
        let reader = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let rh = reader
            .add_torrent_bytes(&t_rare.torrent_bytes, &reader_dir, false, false, false)
            .unwrap();
        reader
            .connect_peer(rh, "127.0.0.1", daemon.listen_port())
            .unwrap();
        reader
            .wait_for_seeding(rh, Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            fs::read(reader_dir.join("rare_math_pack.bin")).unwrap(),
            rare_data
        );
    }

    #[test]
    fn watch_dir_backend_drops_torrents_magnets_and_evicts_surplus_without_libtorrent() {
        let tmp = tempdir().unwrap();
        let storage_dir = tmp.path().join("pin_state");
        let watch_dir = tmp.path().join("seedbox_watch");
        let sample_torrent = tmp.path().join("rare_shard.torrent");
        fs::write(&sample_torrent, b"d4:infod4:name4:testee").unwrap();

        let mut bcfg = BalancerConfig::with_budget(1_000_000);
        bcfg.target_redundancy = 10;
        bcfg.eviction_surplus_threshold = 20;

        let mut daemon = PinDaemon::start(PinDaemonConfig {
            storage_dir,
            transport: PrivacyTransport::Clearnet {
                listen_interfaces: "127.0.0.1:0".into(),
                enable_dht: false,
                dht_loopback_mode: false,
            },
            backend: PinBackendConfig::WatchDir {
                watch_dir: watch_dir.clone(),
            },
            balancer: bcfg,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            dht_bootstrap_nodes: vec![],
            probe_timeout: Duration::from_secs(2),
            scrape_timeout: Duration::from_secs(2),
            auto_resume_on_recovery: true,
        })
        .unwrap();

        assert!(daemon.session().is_none(), "watch-dir mode must not start duplicate libtorrent");
        assert_eq!(daemon.listen_port(), 0);
        assert_eq!(daemon.backend_name(), "watch-dir");

        let ih_tor = "11".repeat(20);
        let ih_mag = "22".repeat(20);
        let cands_cycle1 = vec![
            SwarmCandidate {
                shard_id: "rare-tor".into(),
                infohash: ih_tor.clone(),
                size_bytes: 500_000,
                tier: ShardTier::CoreLibrary,
                torrent_path: Some(sample_torrent.clone()),
                magnet_uri: None,
                web_seeds: vec![],
                direct_peers: vec![],
                tracker_seeders: Some(1),
            },
            SwarmCandidate {
                shard_id: "rare-mag".into(),
                infohash: ih_mag.clone(),
                size_bytes: 400_000,
                tier: ShardTier::CommunityShard,
                torrent_path: None,
                magnet_uri: Some(format!("magnet:?xt=urn:btih:{ih_mag}&dn=rare-mag")),
                web_seeds: vec![],
                direct_peers: vec![],
                tracker_seeders: Some(2),
            },
        ];

        let scraper1 = daemon.create_scraper(&cands_cycle1);
        let rep1 = daemon.run_rebalance_cycle(&cands_cycle1, scraper1.as_ref()).unwrap();
        assert_eq!(rep1.plan.pin.len(), 2);
        assert_eq!(rep1.transport, "watch-dir");

        let tor_drop = rep1
            .active_pins
            .iter()
            .find(|p| p.shard_id == "rare-tor")
            .unwrap()
            .watch_file_path
            .clone()
            .unwrap();
        assert!(tor_drop.is_file());
        assert_eq!(fs::read(&tor_drop).unwrap(), b"d4:infod4:name4:testee");
        let magnets_txt = fs::read_to_string(watch_dir.join("raivo_magnets.txt")).unwrap();
        assert!(magnets_txt.contains(&ih_mag));

        // Cycle 2: `rare-tor` becomes healthy (30 seeds > 20 surplus threshold) and an endangered
        // 0-seed shard arrives needing its space -> `rare-tor`'s dropped .torrent must be evicted!
        let ih_new = "33".repeat(20);
        let cands_cycle2 = vec![
            SwarmCandidate {
                shard_id: "rare-tor".into(),
                infohash: ih_tor.clone(),
                size_bytes: 500_000,
                tier: ShardTier::CoreLibrary,
                torrent_path: Some(sample_torrent),
                magnet_uri: None,
                web_seeds: vec![],
                direct_peers: vec![],
                tracker_seeders: Some(30),
            },
            SwarmCandidate {
                shard_id: "rare-mag".into(),
                infohash: ih_mag,
                size_bytes: 400_000,
                tier: ShardTier::CommunityShard,
                torrent_path: None,
                magnet_uri: None,
                web_seeds: vec![],
                direct_peers: vec![],
                tracker_seeders: Some(2),
            },
            SwarmCandidate {
                shard_id: "endangered-new".into(),
                infohash: ih_new.clone(),
                size_bytes: 500_000,
                tier: ShardTier::SearchIndex,
                torrent_path: None,
                magnet_uri: Some(format!("magnet:?xt=urn:btih:{ih_new}")),
                web_seeds: vec![],
                direct_peers: vec![],
                tracker_seeders: Some(0),
            },
        ];
        let scraper2 = daemon.create_scraper(&cands_cycle2);
        let rep2 = daemon.run_rebalance_cycle(&cands_cycle2, scraper2.as_ref()).unwrap();
        assert_eq!(rep2.plan.evict.len(), 1);
        assert_eq!(rep2.plan.evict[0].shard_id, "rare-tor");
        assert!(!tor_drop.exists(), "evicted .torrent must be removed from watch-dir");
        assert!(rep2.active_pins.iter().any(|p| p.shard_id == "endangered-new"));
    }

    #[test]
    fn qbittorrent_backend_pushes_tagged_torrents_deduplicates_reports_live_ratio_and_evicts() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use crate::external::QbittorrentBackendConfig;

        #[derive(Default)]
        struct MockQbitState {
            added_bodies: Vec<String>,
            deleted_bodies: Vec<String>,
            torrents_json: String,
        }

        let existing_unmanaged = "aa".repeat(20);
        let rare_hash = "bb".repeat(20);
        let surplus_hash = "cc".repeat(20);

        let state = Arc::new(Mutex::new(MockQbitState {
            added_bodies: Vec::new(),
            deleted_bodies: Vec::new(),
            torrents_json: serde_json::json!([
                {
                    "hash": existing_unmanaged,
                    "name": "user-existing-book-pack",
                    "state": "uploading",
                    "progress": 1.0,
                    "size": 300_000,
                    "uploaded": 900_000,
                    "downloaded": 300_000,
                    "upspeed": 50_000,
                    "dlspeed": 0,
                    "num_seeds": 4,
                    "num_leechs": 1,
                    "num_complete": 4,
                    "tags": "personal"
                },
                {
                    "hash": surplus_hash,
                    "name": "surplus-raivo-shard",
                    "state": "uploading",
                    "progress": 1.0,
                    "size": 600_000,
                    "uploaded": 1_800_000,
                    "downloaded": 600_000,
                    "upspeed": 120_000,
                    "dlspeed": 0,
                    "num_seeds": 35,
                    "num_leechs": 2,
                    "num_complete": 35,
                    "tags": "raivo-archive"
                }
            ])
            .to_string(),
        }));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_state = Arc::clone(&state);

        std::thread::spawn(move || {
            for stream_res in listener.incoming().take(32) {
                let Ok(mut stream) = stream_res else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = vec![0u8; 65_536];
                let mut total = 0usize;
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf[total..]) {
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if header_end.is_none() {
                        if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&buf[..pos]);
                            for line in head.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if total >= he + content_len {
                            break;
                        }
                    }
                }
                let he = header_end.unwrap_or(total);
                let head = String::from_utf8_lossy(&buf[..he]).to_string();
                let body = String::from_utf8_lossy(&buf[he..total]).to_string();
                let first_line = head.lines().next().unwrap_or("");

                let response = if first_line.starts_with("POST /api/v2/auth/login") {
                    "HTTP/1.1 200 OK\r\nSet-Cookie: SID=test-sid; Path=/\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk.".to_owned()
                } else if first_line.starts_with("GET /api/v2/app/version") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nv4.6.7".to_owned()
                } else if first_line.starts_with("GET /api/v2/torrents/info") {
                    let json = server_state.lock().unwrap().torrents_json.clone();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        json.len(),
                        json
                    )
                } else if first_line.starts_with("POST /api/v2/torrents/add") {
                    server_state.lock().unwrap().added_bodies.push(body);
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk.".to_owned()
                } else if first_line.starts_with("POST /api/v2/torrents/delete") {
                    server_state.lock().unwrap().deleted_bodies.push(body);
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let tmp = tempdir().unwrap();
        let mut bcfg = BalancerConfig::with_budget(800_000);
        bcfg.target_redundancy = 10;
        bcfg.eviction_surplus_threshold = 20;

        let mut daemon = PinDaemon::start(PinDaemonConfig {
            storage_dir: tmp.path().join("qbit_pin"),
            transport: PrivacyTransport::Clearnet {
                listen_interfaces: "127.0.0.1:0".into(),
                enable_dht: false,
                dht_loopback_mode: false,
            },
            backend: PinBackendConfig::Qbittorrent(QbittorrentBackendConfig {
                url: format!("http://{addr}"),
                username: Some("admin".into()),
                password: Some("secret".into()),
                tag: "raivo-archive".into(),
                category: Some("books".into()),
                save_path: None,
                paused: false,
                delete_files_on_evict: true,
                http_proxy: None,
                timeout: Duration::from_secs(3),
            }),
            balancer: bcfg,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            dht_bootstrap_nodes: vec![],
            probe_timeout: Duration::from_secs(2),
            scrape_timeout: Duration::from_secs(2),
            auto_resume_on_recovery: true,
        })
        .unwrap();

        assert!(daemon.session().is_none());
        assert_eq!(daemon.backend_name(), "qbittorrent");
        // Pre-existing `raivo-archive`-tagged torrent was adopted with live 3.0x upload ratio!
        let initial_live = daemon.live_shard_statuses();
        assert_eq!(initial_live.len(), 1);
        assert_eq!(initial_live[0].bytes_uploaded, 1_800_000);
        assert!((initial_live[0].upload_ratio - 3.0).abs() < 0.01);

        // Candidates include:
        // 1. `existing_unmanaged` (already on seedbox under user's `personal` tag -> MUST BE SKIPPED!)
        // 2. `rare_hash` (1 seeder, 500 KB -> triggers eviction of 35-seeder `surplus_hash` and pushes `rare_hash`!)
        let candidates = vec![
            SwarmCandidate {
                shard_id: "already-on-box".into(),
                infohash: existing_unmanaged,
                size_bytes: 300_000,
                tier: ShardTier::SearchIndex,
                torrent_path: None,
                magnet_uri: None,
                web_seeds: vec![],
                direct_peers: vec![],
                tracker_seeders: Some(0),
            },
            SwarmCandidate {
                shard_id: "rare-book-pack".into(),
                infohash: rare_hash.clone(),
                size_bytes: 500_000,
                tier: ShardTier::CoreLibrary,
                torrent_path: None,
                magnet_uri: Some(format!("magnet:?xt=urn:btih:{rare_hash}&dn=rare-book-pack")),
                web_seeds: vec![],
                direct_peers: vec![],
                tracker_seeders: Some(1),
            },
        ];

        let scraper = daemon.create_scraper(&candidates);
        let rep = daemon.run_rebalance_cycle(&candidates, scraper.as_ref()).unwrap();
        assert_eq!(rep.plan.evict.len(), 1);
        assert_eq!(rep.plan.evict[0].infohash, surplus_hash);
        assert_eq!(rep.plan.pin.len(), 1);
        assert_eq!(rep.plan.pin[0].infohash, rare_hash);

        let guard = state.lock().unwrap();
        assert_eq!(guard.deleted_bodies.len(), 1);
        assert!(guard.deleted_bodies[0].contains(&surplus_hash));
        assert!(guard.deleted_bodies[0].contains("deleteFiles=true"));
        assert_eq!(guard.added_bodies.len(), 1);
        assert!(guard.added_bodies[0].contains(&rare_hash));
        assert!(guard.added_bodies[0].contains("raivo-archive"));
        assert!(guard.added_bodies[0].contains("books"));
    }

    #[test]
    fn shard_save_dir_neutralizes_traversal_and_avoids_collisions() {
        let tmp = tempdir().unwrap();
        let storage_dir = tmp.path();
        let shards_root = storage_dir.join("shards");
        let malicious = ["..", ".", "", "../escape", "a/../../b", "..."];
        let mut seen = std::collections::HashSet::new();
        for id in malicious {
            let dir = shard_save_dir_for(storage_dir, id);
            assert_eq!(dir.parent(), Some(shards_root.as_path()), "id={id:?}");
            let name = dir.file_name().unwrap().to_str().unwrap();
            assert!(!name.is_empty() && name != "." && name != "..");
            assert!(!name.contains('/') && !name.contains('\\'));
            assert!(
                !dir.components()
                    .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir)),
                "dir={dir:?}"
            );
            assert!(seen.insert(dir), "collision for id={id:?}");
        }
    }

    #[test]
    fn remove_shard_dir_safely_preserves_storage_root_and_refuses_symlinks() {
        let tmp = tempdir().unwrap();
        let storage_dir = tmp.path().join("storage");
        let shards_root = storage_dir.join("shards");
        let sibling = shards_root.join("legit_shard");
        let outside = tmp.path().join("outside_secret_dir");
        fs::create_dir_all(&sibling).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let pin_state = storage_dir.join("pin_state.json");
        let watermarks = storage_dir.join("curator_watermarks.json");
        let outside_file = outside.join("keep.txt");
        fs::write(&pin_state, b"{}").unwrap();
        fs::write(&watermarks, b"{}").unwrap();
        fs::write(&outside_file, b"secret").unwrap();

        remove_shard_dir_safely(&storage_dir, "..");
        assert!(pin_state.is_file());
        assert!(watermarks.is_file());
        assert!(sibling.is_dir());

        #[cfg(unix)]
        {
            let sym_shard = shards_root.join("symlinked_shard");
            std::os::unix::fs::symlink(&outside, &sym_shard).unwrap();
            remove_shard_dir_safely(&storage_dir, "symlinked_shard");
            assert!(outside.is_dir(), "symlink target must not be deleted");
            assert!(outside_file.is_file(), "symlink target contents must remain");
        }
    }

    #[test]
    fn enforce_privacy_kill_switch_pauses_session_when_transport_drops() {
        let tmp = tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);

        let transport = PrivacyTransport::I2pSam {
            sam_host: "127.0.0.1".into(),
            sam_port: dead_port,
            inbound_quantity: 1,
            outbound_quantity: 1,
            inbound_length: 1,
            outbound_length: 1,
        };
        let session = Arc::new(LibtorrentSession::new(&libtorrent_bridge::loopback_session_config()).unwrap());
        assert!(!session.is_paused());
        let mut daemon = PinDaemon {
            storage_dir: tmp.path().to_path_buf(),
            state_path: tmp.path().join("pin_state.json"),
            supervisor: KillSwitchSupervisor::new(transport, Duration::from_millis(250), false),
            balancer: WeightedRarityBalancer::new(BalancerConfig::with_budget(1024 * 1024 * 1024))
                .unwrap(),
            backend: ActiveBackend::Embedded {
                session: Arc::clone(&session),
                active_handles: HashMap::new(),
            },
            dht_bootstrap_nodes: vec![],
            scrape_timeout: Duration::from_secs(1),
            state: PinStateStore::default(),
            startup_health: PrivacyHealthStatus {
                transport: "i2p-sam-v3".into(),
                healthy: true,
                detail: "test".into(),
            },
        };

        let dec = daemon.enforce_privacy_kill_switch();
        assert!(matches!(dec, KillSwitchDecision::Tripped { .. }), "got: {dec:?}");
        assert!(session.is_paused());
    }
}
