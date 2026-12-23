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
use tracing::{info, warn};

use crate::balancer::{
    BalancerConfig, PinnedShardSnapshot, RebalancePlan, ShardTier, SwarmCandidate,
    WeightedRarityBalancer,
};
use crate::bep33::{LibtorrentBep33Scraper, SwarmScrapeEstimate, SwarmScraper};
use crate::error::PinDaemonError;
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

/// Running headless `Library@Home` daemon managing a privacy-hardened `libtorrent-rasterbar`
/// session, `BEP 33` rarity scraping, weighted selection, and disk-budget enforcement.
pub struct PinDaemon {
    storage_dir: PathBuf,
    state_path: PathBuf,
    supervisor: KillSwitchSupervisor,
    balancer: WeightedRarityBalancer,
    session: Arc<LibtorrentSession>,
    dht_bootstrap_nodes: Vec<String>,
    scrape_timeout: Duration,
    state: PinStateStore,
    /// Lowercase infohash -> active `libtorrent` handle ID.
    active_handles: HashMap<String, i64>,
    startup_health: PrivacyHealthStatus,
}

impl PinDaemon {
    /// Verifies privacy transport pre-flight (fail-closed!), starts `libtorrent-rasterbar`,
    /// and restores any previously pinned shards from `pin_state.json`.
    pub fn start(cfg: PinDaemonConfig) -> Result<Self, PinDaemonError> {
        let balancer = WeightedRarityBalancer::new(cfg.balancer)?;
        let supervisor = KillSwitchSupervisor::new(
            cfg.transport,
            cfg.probe_timeout,
            cfg.auto_resume_on_recovery,
        );

        let bootstrap_csv = cfg.dht_bootstrap_nodes.join(",");
        let (startup_health, session_cfg) = supervisor.build_verified_session_config(
            cfg.download_rate_limit,
            cfg.upload_rate_limit,
            &bootstrap_csv,
        )?;

        fs::create_dir_all(cfg.storage_dir.join("shards"))?;
        let state_path = cfg.storage_dir.join("pin_state.json");
        let state = PinStateStore::load_or_default(&state_path)?;

        let session = Arc::new(LibtorrentSession::new(&session_cfg)?);
        for node in &cfg.dht_bootstrap_nodes {
            if let Some((host, port_str)) = node.rsplit_once(':') {
                if let Ok(port) = port_str.parse::<u16>() {
                    let _ = session.add_dht_node(host, port);
                }
            }
        }

        let mut daemon = Self {
            storage_dir: cfg.storage_dir,
            state_path,
            supervisor,
            balancer,
            session,
            dht_bootstrap_nodes: cfg.dht_bootstrap_nodes,
            scrape_timeout: cfg.scrape_timeout,
            state,
            active_handles: HashMap::new(),
            startup_health,
        };

        daemon.restore_persisted_pins()?;
        Ok(daemon)
    }

    pub fn startup_health(&self) -> &PrivacyHealthStatus {
        &self.startup_health
    }

    pub fn session(&self) -> &Arc<LibtorrentSession> {
        &self.session
    }

    pub fn listen_port(&self) -> u16 {
        self.session.listen_port()
    }

    pub fn state(&self) -> &PinStateStore {
        &self.state
    }

    pub fn balancer_config(&self) -> &BalancerConfig {
        self.balancer.config()
    }

    pub fn transport_name(&self) -> &'static str {
        self.supervisor.transport().name()
    }

    /// Refreshes live `libtorrent-rasterbar` counters for every pinned shard without touching disk
    /// and returns structured per-shard telemetry for status dashboards / APIs.
    pub fn live_shard_statuses(&mut self) -> Vec<LiveShardStatus> {
        let mut out = Vec::with_capacity(self.state.pinned.len());
        for rec in &mut self.state.pinned {
            let live = self
                .active_handles
                .get(&rec.infohash.to_ascii_lowercase())
                .and_then(|&hid| self.session.status(hid).ok());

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

            out.push(LiveShardStatus {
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
            });
        }
        out
    }

    /// Creates a live [`LibtorrentBep33Scraper`] wired to this daemon's session and DHT bootstrap nodes.
    pub fn live_bep33_scraper(&self) -> LibtorrentBep33Scraper {
        LibtorrentBep33Scraper::new(
            Arc::clone(&self.session),
            self.dht_bootstrap_nodes.clone(),
            self.scrape_timeout,
        )
    }

    /// Executes one full kill-switch check -> BEP 33 scrape -> weighted rebalance -> pin/evict cycle.
    pub fn run_rebalance_cycle(
        &mut self,
        candidates: &[SwarmCandidate],
        scraper: &dyn SwarmScraper,
    ) -> Result<RebalanceCycleReport, PinDaemonError> {
        // 1. Strict live kill-switch verification before ANY swarm activity!
        let privacy_decision = self.supervisor.enforce_live_health(&self.session);
        if let KillSwitchDecision::Tripped { reason } = privacy_decision {
            return Err(PinDaemonError::KillSwitchTripped(reason));
        }

        // 2. Refresh live stats for currently pinned torrents
        self.refresh_active_stats();

        // 3. Scrape unique infohashes across candidates + currently pinned shards
        let mut estimates: HashMap<String, SwarmScrapeEstimate> = HashMap::new();
        for ih in candidates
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
        let plan = self.balancer.plan(candidates, &snapshots, &estimates)?;

        // 5. Execute evictions FIRST so disk footprint never exceeds budget
        for ev in &plan.evict {
            let key = ev.infohash.to_ascii_lowercase();
            if let Some(hid) = self.active_handles.remove(&key) {
                let _ = self.session.remove_torrent(hid, true);
            }
            let shard_dir = self.shard_save_dir(&ev.shard_id);
            if shard_dir.exists() {
                let _ = fs::remove_dir_all(&shard_dir);
            }
            self.state
                .pinned
                .retain(|p| !p.infohash.eq_ignore_ascii_case(&ev.infohash));
            info!(shard_id = %ev.shard_id, reason = %ev.reason, "evicted surplus shard");
        }

        // 6. Add newly selected pins to the live `libtorrent-rasterbar` session
        let cand_map: HashMap<String, &SwarmCandidate> = candidates
            .iter()
            .map(|c| (c.infohash.to_ascii_lowercase(), c))
            .collect();
        let now = now_unix_secs();

        for decision in &plan.pin {
            let key = decision.infohash.to_ascii_lowercase();
            if let Some(cand) = cand_map.get(&key) {
                let hid = self.attach_candidate(cand)?;
                self.active_handles.insert(key, hid);
                self.state.pinned.push(PinnedShardRecord {
                    shard_id: cand.shard_id.clone(),
                    infohash: cand.infohash.clone(),
                    size_bytes: cand.size_bytes,
                    tier: cand.tier,
                    torrent_path: cand.torrent_path.clone(),
                    magnet_uri: cand.magnet_uri.clone(),
                    pinned_at: now,
                    last_estimated_seeds: decision.estimated_seeds,
                    bytes_downloaded: 0,
                    bytes_uploaded: 0,
                    is_seeding: false,
                });
                info!(
                    shard_id = %cand.shard_id,
                    estimated_seeds = decision.estimated_seeds,
                    size_bytes = cand.size_bytes,
                    "pinned under-replicated shard"
                );
            }
        }

        self.refresh_active_stats();
        self.state.save_atomic(&self.state_path)?;

        let total_pinned_bytes = self.state.total_pinned_bytes();
        let total_uploaded_bytes = self.state.pinned.iter().map(|p| p.bytes_uploaded).sum();

        Ok(RebalanceCycleReport {
            privacy_decision,
            transport: self.supervisor.transport().name().to_owned(),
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
            self.refresh_active_stats();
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
            };
            match self.attach_candidate(&cand) {
                Ok(hid) => {
                    self.active_handles
                        .insert(rec.infohash.to_ascii_lowercase(), hid);
                }
                Err(err) => {
                    warn!(shard_id = %rec.shard_id, %err, "failed to restore persisted pin");
                }
            }
        }
        Ok(())
    }

    fn attach_candidate(&self, cand: &SwarmCandidate) -> Result<i64, PinDaemonError> {
        let save_dir = self.shard_save_dir(&cand.shard_id);
        fs::create_dir_all(&save_dir)?;

        let handle_id = if let Some(ref tp) = cand.torrent_path {
            let bytes = fs::read(tp)?;
            self.session
                .add_torrent_bytes(&bytes, &save_dir, false, false, false)?
        } else if let Some(ref magnet) = cand.magnet_uri {
            self.session
                .add_magnet_uri(magnet, &save_dir, false, false)?
        } else {
            let magnet = if cand.infohash.len() == 64 {
                format!("magnet:?xt=urn:btmh:1220{}", cand.infohash)
            } else {
                format!("magnet:?xt=urn:btih:{}", cand.infohash)
            };
            self.session
                .add_magnet_uri(&magnet, &save_dir, false, false)?
        };

        for url in &cand.web_seeds {
            let _ = self.session.add_url_seed(handle_id, url);
        }
        for peer in &cand.direct_peers {
            if let Some((ip, port_str)) = peer.rsplit_once(':') {
                if let Ok(port) = port_str.parse::<u16>() {
                    let _ = self.session.connect_peer(handle_id, ip, port);
                }
            }
        }

        Ok(handle_id)
    }

    fn refresh_active_stats(&mut self) {
        for rec in &mut self.state.pinned {
            if let Some(&hid) = self.active_handles.get(&rec.infohash.to_ascii_lowercase()) {
                if let Ok(st) = self.session.status(hid) {
                    rec.bytes_downloaded = st.total_payload_download;
                    rec.bytes_uploaded = st.total_payload_upload;
                    rec.is_seeding = st.is_seeding;
                }
            }
        }
    }

    fn shard_save_dir(&self, shard_id: &str) -> PathBuf {
        let sanitized: String = shard_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.storage_dir.join("shards").join(sanitized)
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
}
