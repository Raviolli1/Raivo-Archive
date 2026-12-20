//! Unified pure-native application engine (`ReaderEngine`) powering both Desktop and
//! Mobile Tauri v2 frontends, uniting:
//! - Phase 2: `libtorrent-rasterbar` 2.0 + Cold-to-Hot `HybridArchiveClient`
//! - Phase 3: `MultiShardSearcher` (128 KiB Tantivy VFS) + air-gapped `OfflineSqliteSearcher`
//! - Phase 4: `CuratorSubscriptionStore` + `FederatedCatalogSearcher` (deduplicated by `file_sha256`)
//! - Phase 6: 10 GiB rolling cache + gentle upload-capped Hot seeder, native EPUB/PDF reader,
//!   and KOReader/OPDS local Wi-Fi Sync server.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use archive_schema::ContainerOffsetRecord;
use base64::Engine as _;
use bt_slicer::{FetchRequest, FetchTier, HybridArchiveClient};
use libtorrent_bridge::{LibtorrentSession, SessionConfig};
use manifest::{
    fetch_curator_pack_from_url, parse_raivo_uri, CuratorInvite, CuratorPack, CuratorSubscription,
    CuratorSubscriptionStore, DiscoveredCurator, FederatedCatalogSearcher, FederatedSearchHit,
    FederatedSearchResponse, GovernancePolicy, RaivoLink, SignedRootManifest, BEP44_DEFAULT_SALT,
};
use pin_daemon::PrivacyTransport;
use serde::{Deserialize, Serialize};
use tantivy_p2p_vfs::{
    CatalogDocument, ChunkedVfsDirectory, LocalChunkFetcher, MultiShardSearcher,
    OfflineSqliteSearcher, SearchQuery, ShardIndexManifest, TelemetrySnapshot,
};

use crate::config::ReaderSettings;
use crate::epub::{parse_epub_file, ParsedEpubBook};
use crate::error::ReaderCoreError;
use crate::seeder::{CacheSummary, CachedBookEntry, ReadingProgress, RollingCacheManager};
use crate::wifi_sync::{WifiSyncServer, WifiSyncStatus};

/// Summary returned after importing one or more curators from a shareable [`CuratorPack`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackImportReport {
    pub pack_name: String,
    pub curators_imported: usize,
    pub subscriptions: Vec<CuratorSubscription>,
}

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

/// High-level application snapshot rendered in the top bar / status panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppStatusSnapshot {
    pub data_dir: PathBuf,
    pub libtorrent_version: String,
    pub listen_port: u16,
    pub settings: ReaderSettings,
    pub cache: CacheSummary,
    pub subscribed_curators: usize,
    pub active_downloads: usize,
    pub wifi_sync: Option<WifiSyncStatus>,
}

/// Faceted search request coming from the native UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReaderSearchRequest {
    #[serde(default)]
    pub text: String,
    pub format: Option<String>,
    pub language: Option<String>,
    pub isbn13: Option<String>,
    pub doi: Option<String>,
    pub is_stem: Option<bool>,
    pub year_min: Option<i64>,
    pub year_max: Option<i64>,
    /// Optional alias filter to restrict search to one subscribed curator.
    pub curator_alias: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_limit() -> usize {
    25
}

/// Download phase state exposed to the UI progress bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    Queued,
    FetchingHot,
    SlicingCold,
    Verifying,
    Completed,
    Failed,
}

/// Live status of a 1-click book download job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJob {
    pub job_id: String,
    pub title: String,
    pub author: Option<String>,
    pub format: String,
    pub target_sha256: Option<String>,
    pub state: DownloadState,
    pub progress_percent: f32,
    pub source_tier: Option<String>,
    pub error: Option<String>,
    pub completed_book: Option<CachedBookEntry>,
    pub updated_at: u64,
}

/// Optional transport hints attached to a 1-click download request (e.g. from search hit metadata).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub doc: CatalogDocument,
    /// Optional path to a Hot-tier BitTorrent v2 `.torrent` file (if available locally).
    #[serde(default)]
    pub hot_v2_torrent_path: Option<PathBuf>,
    /// Optional direct Hot-tier peer endpoints (`ip:port`).
    #[serde(default)]
    pub hot_peers: Vec<String>,
    /// Optional direct Cold-tier v1 peer endpoints (`ip:port`) for surgical piece slicing.
    #[serde(default)]
    pub cold_peers: Vec<String>,
    /// Optional local path to a legacy v1 `.torrent` for Cold-tier piece slicing.
    #[serde(default)]
    pub cold_torrent_path: Option<PathBuf>,
}

/// Thread-safe native library engine managing search, downloads, rolling Hot-tier seeding,
/// reading state, and KOReader Wi-Fi Sync.
pub struct ReaderEngine {
    data_dir: PathBuf,
    settings_path: PathBuf,
    subs_path: PathBuf,
    settings: Mutex<ReaderSettings>,
    session: Mutex<Arc<LibtorrentSession>>,
    cache: Mutex<RollingCacheManager>,
    subscriptions: Mutex<CuratorSubscriptionStore>,
    wifi_sync: Mutex<Option<WifiSyncServer>>,
    downloads: Arc<Mutex<HashMap<String, DownloadJob>>>,
    loopback_mode: bool,
}

impl ReaderEngine {
    /// Opens or initializes a `ReaderEngine` rooted at `data_dir`.
    pub fn open(data_dir: &Path, loopback_mode: bool) -> Result<Self, ReaderCoreError> {
        fs::create_dir_all(data_dir)?;
        let settings_path = data_dir.join("reader_settings.json");
        let subs_path = data_dir.join("subscriptions.json");

        let fallback = if loopback_mode {
            ReaderSettings::loopback_defaults()
        } else {
            ReaderSettings::default()
        };
        let settings = ReaderSettings::load_or_default(&settings_path, fallback)?;
        let session_cfg = build_session_config(&settings, loopback_mode);
        let session = Arc::new(LibtorrentSession::new(&session_cfg)?);

        let mut cache = RollingCacheManager::open(
            data_dir,
            settings.rolling_cache_budget_bytes,
            settings.background_seeding_enabled,
        )?;
        cache.restore_background_seeds(&session);

        let subscriptions = CuratorSubscriptionStore::load_or_default(&subs_path)?;

        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            settings_path,
            subs_path,
            settings: Mutex::new(settings),
            session: Mutex::new(session),
            cache: Mutex::new(cache),
            subscriptions: Mutex::new(subscriptions),
            wifi_sync: Mutex::new(None),
            downloads: Arc::new(Mutex::new(HashMap::new())),
            loopback_mode,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn listen_port(&self) -> u16 {
        self.session.lock().unwrap().listen_port()
    }

    pub fn status_snapshot(&self) -> AppStatusSnapshot {
        let settings = self.settings.lock().unwrap().clone();
        let session = Arc::clone(&self.session.lock().unwrap());
        let cache_summary = self.cache.lock().unwrap().summary(&session);
        let subscribed_curators = self
            .subscriptions
            .lock()
            .unwrap()
            .subscriptions
            .iter()
            .filter(|s| s.enabled)
            .count();
        let active_downloads = self
            .downloads
            .lock()
            .unwrap()
            .values()
            .filter(|j| {
                matches!(
                    j.state,
                    DownloadState::Queued
                        | DownloadState::FetchingHot
                        | DownloadState::SlicingCold
                        | DownloadState::Verifying
                )
            })
            .count();
        let wifi_sync = self
            .wifi_sync
            .lock()
            .unwrap()
            .as_ref()
            .map(WifiSyncServer::status);

        AppStatusSnapshot {
            data_dir: self.data_dir.clone(),
            libtorrent_version: libtorrent_bridge::version(),
            listen_port: session.listen_port(),
            settings,
            cache: cache_summary,
            subscribed_curators,
            active_downloads,
            wifi_sync,
        }
    }

    /// Updates rolling cache budget, upload rate cap, background seeding toggle, or privacy mode.
    pub fn update_settings(&self, new_settings: ReaderSettings) -> Result<AppStatusSnapshot, ReaderCoreError> {
        let mut settings_guard = self.settings.lock().unwrap();
        let need_session_rebuild = settings_guard.upload_rate_limit_kbps
            != new_settings.upload_rate_limit_kbps
            || settings_guard.download_rate_limit_kbps != new_settings.download_rate_limit_kbps
            || settings_guard.privacy_transport != new_settings.privacy_transport;

        new_settings.save_atomic(&self.settings_path)?;
        *settings_guard = new_settings.clone();
        drop(settings_guard);

        if need_session_rebuild {
            let cfg = build_session_config(&new_settings, self.loopback_mode);
            let fresh_session = Arc::new(LibtorrentSession::new(&cfg)?);
            let mut s_guard = self.session.lock().unwrap();
            *s_guard = Arc::clone(&fresh_session);
            drop(s_guard);
            let mut c_guard = self.cache.lock().unwrap();
            c_guard.set_policy(
                new_settings.rolling_cache_budget_bytes,
                new_settings.background_seeding_enabled,
                &fresh_session,
            )?;
            c_guard.restore_background_seeds(&fresh_session);
        } else {
            let session = Arc::clone(&self.session.lock().unwrap());
            self.cache.lock().unwrap().set_policy(
                new_settings.rolling_cache_budget_bytes,
                new_settings.background_seeding_enabled,
                &session,
            )?;
        }

        self.refresh_wifi_sync_catalog();
        Ok(self.status_snapshot())
    }

    /// Subscribes (or updates) an independent curator with a pinned Ed25519 / M-of-N policy.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_curator(
        &self,
        alias: String,
        governance: GovernancePolicy,
        trust_priority: u32,
        local_shard_dir: Option<PathBuf>,
        nostr_relays: Vec<String>,
        mirror_urls: Vec<String>,
        verified_manifest: Option<SignedRootManifest>,
    ) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        let mut store = self.subscriptions.lock().unwrap();
        let mut sub = CuratorSubscription::new(&alias, governance, trust_priority)?;
        sub.local_shard_dir = local_shard_dir;
        sub.nostr_relays = nostr_relays;
        sub.mirror_urls = mirror_urls;
        store.upsert(sub)?;
        if let Some(m) = verified_manifest {
            store.apply_verified_manifest(&alias, m)?;
        }
        store.save_atomic(&self.subs_path)?;
        Ok(store.subscriptions.clone())
    }

    pub fn remove_curator(&self, alias_or_id: &str) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        let mut store = self.subscriptions.lock().unwrap();
        store.remove(alias_or_id);
        store.save_atomic(&self.subs_path)?;
        Ok(store.subscriptions.clone())
    }

    pub fn list_curators(&self) -> Vec<CuratorSubscription> {
        self.subscriptions.lock().unwrap().subscriptions.clone()
    }

    /// Subscribes to a curator from a validated [`CuratorInvite`].
    pub fn subscribe_invite(
        &self,
        invite: CuratorInvite,
    ) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        let sub = invite.to_subscription()?;
        let mut store = self.subscriptions.lock().unwrap();
        store.upsert(sub)?;
        store.save_atomic(&self.subs_path)?;
        Ok(store.subscriptions.clone())
    }

    /// Parses and subscribes to a single `raivo://subscribe?...` invite URI.
    pub fn subscribe_invite_uri(
        &self,
        uri: &str,
    ) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        match parse_raivo_uri(uri)? {
            RaivoLink::Subscribe(invite) => self.subscribe_invite(invite),
            RaivoLink::PackInline(pack) => Ok(self.import_curator_pack(pack, None)?.subscriptions),
            RaivoLink::PackUrl { url, .. } => {
                let pack = self.fetch_curator_pack_url(&url)?;
                Ok(self.import_curator_pack(pack, None)?.subscriptions)
            }
        }
    }

    /// Imports selected (or all) curators from a shareable [`CuratorPack`].
    pub fn import_curator_pack(
        &self,
        pack: CuratorPack,
        selected_canonical_ids: Option<&[String]>,
    ) -> Result<PackImportReport, ReaderCoreError> {
        pack.validate()?;
        let mut store = self.subscriptions.lock().unwrap();
        let mut imported = 0usize;
        for invite in &pack.curators {
            let cid = invite.canonical_id()?;
            if let Some(selected) = selected_canonical_ids {
                if !selected.iter().any(|s| s == &cid) {
                    continue;
                }
            }
            store.upsert(invite.to_subscription()?)?;
            imported += 1;
        }
        store.save_atomic(&self.subs_path)?;
        Ok(PackImportReport {
            pack_name: pack.pack_name,
            curators_imported: imported,
            subscriptions: store.subscriptions.clone(),
        })
    }

    /// Downloads and validates a remote [`CuratorPack`] JSON URL, respecting configured SOCKS5 proxy.
    pub fn fetch_curator_pack_url(&self, url: &str) -> Result<CuratorPack, ReaderCoreError> {
        let socks5_proxy = match &self.settings.lock().unwrap().privacy_transport {
            PrivacyTransport::Socks5 { host, port, .. } => Some(format!("{host}:{port}")),
            _ => None,
        };
        Ok(fetch_curator_pack_from_url(
            url,
            socks5_proxy.as_deref(),
            Duration::from_secs(15),
        )?)
    }

    /// Generates a clickable `raivo://subscribe?...` invite link for an existing subscribed curator.
    pub fn export_curator_invite(&self, alias_or_id: &str) -> Result<String, ReaderCoreError> {
        let store = self.subscriptions.lock().unwrap();
        let sub = store.find(alias_or_id).ok_or_else(|| {
            ReaderCoreError::InvalidRequest(format!("curator '{alias_or_id}' not found"))
        })?;
        Ok(CuratorInvite::from_subscription(sub)?.to_uri()?)
    }

    /// Exports all currently subscribed curators as a shareable OPML-style [`CuratorPack`].
    pub fn export_curator_pack(
        &self,
        pack_name: String,
        description: Option<String>,
    ) -> Result<CuratorPack, ReaderCoreError> {
        let store = self.subscriptions.lock().unwrap();
        if store.subscriptions.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "subscribe to at least one curator before exporting a Curator Pack".into(),
            ));
        }
        Ok(CuratorPack::from_subscriptions(
            pack_name,
            description,
            None,
            &store.subscriptions,
        )?)
    }

    /// Lists sibling curators cryptographically vouched for by currently subscribed curators'
    /// verified manifests (Web-of-Trust discovery).
    pub fn list_recommended_curators(&self) -> Vec<DiscoveredCurator> {
        self.subscriptions.lock().unwrap().recommended_curators()
    }

    /// One-click subscribes to a Web-of-Trust recommended curator by its canonical ID.
    pub fn subscribe_recommended_curator(
        &self,
        canonical_id: &str,
    ) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        let recs = self.list_recommended_curators();
        let rec = recs
            .into_iter()
            .find(|r| r.canonical_id == canonical_id)
            .ok_or_else(|| {
                ReaderCoreError::InvalidRequest(format!(
                    "recommended curator '{canonical_id}' not found in verified manifests"
                ))
            })?;
        let invite = CuratorInvite {
            alias: rec.alias,
            governance: rec.governance,
            description: rec.description,
            trust_priority: rec.suggested_priority,
            dht_salt: BEP44_DEFAULT_SALT.to_owned(),
            nostr_relays: rec.nostr_relays,
            mirror_urls: rec.mirror_urls,
            local_shard_dir: rec.local_shard_dir,
        };
        self.subscribe_invite(invite)
    }

    /// Executes a faceted search across all subscribed curators' Phase 3 Tantivy shards
    /// (deduplicating by `file_sha256`), or falls back to the configured air-gapped offline SQLite FTS5 DB.
    pub fn search(&self, req: ReaderSearchRequest) -> Result<FederatedSearchResponse, ReaderCoreError> {
        let query = SearchQuery {
            text: req.text,
            format: req.format,
            language: req.language,
            isbn13: req.isbn13,
            doi: req.doi,
            is_stem: req.is_stem,
            year_min: req.year_min,
            year_max: req.year_max,
            limit: req.limit.clamp(1, 200),
            offset: req.offset,
        };

        let subs = self.subscriptions.lock().unwrap().subscriptions.clone();
        let mut fed = FederatedCatalogSearcher::new();

        for sub in &subs {
            if !sub.enabled {
                continue;
            }
            if let Some(ref only_alias) = req.curator_alias {
                if !only_alias.is_empty() && sub.alias != *only_alias {
                    continue;
                }
            }
            if let Some(ref shard_dir) = sub.local_shard_dir {
                if shard_dir.join("index_manifest.json").is_file() {
                    let sm = ShardIndexManifest::from_file(&shard_dir.join("index_manifest.json"))?;
                    let fetcher = Arc::new(LocalChunkFetcher::new(shard_dir));
                    let vfs = ChunkedVfsDirectory::new(sm, fetcher, 64, None);
                    let searcher = MultiShardSearcher::open(vfs, vec![])?;
                    fed.add_curator(&sub.alias, sub.trust_priority, searcher);
                }
            }
        }

        if fed.curator_count() > 0 {
            return Ok(fed.search(&query)?);
        }

        // Air-gapped offline SQLite FTS5 fallback if configured
        let offline_path = self.settings.lock().unwrap().offline_sqlite_path.clone();
        if let Some(sqlite_path) = offline_path {
            if sqlite_path.is_file() {
                let sqlite = OfflineSqliteSearcher::open(&sqlite_path)?;
                let resp = sqlite.search(&query)?;
                let converted: Vec<FederatedSearchHit> = resp
                    .hits
                    .into_iter()
                    .map(|h| FederatedSearchHit {
                        score: h.score,
                        primary_curator: "offline-core-catalog".to_owned(),
                        primary_shard_id: h.shard_id,
                        primary_trust_priority: 50,
                        curators_vouching: vec!["offline-core-catalog".to_owned()],
                        doc: h.doc,
                    })
                    .collect();
                let count = converted.len();
                return Ok(FederatedSearchResponse {
                    hits: converted,
                    curators_queried: 1,
                    total_candidates_matched: count,
                    telemetry: TelemetrySnapshot::default(),
                });
            }
        }

        Ok(FederatedSearchResponse {
            hits: Vec::new(),
            curators_queried: 0,
            total_candidates_matched: 0,
            telemetry: TelemetrySnapshot::default(),
        })
    }

    /// Executes a 1-click book acquisition synchronously (checking Local Cache -> Hot v2 Swarm ->
    /// Cold v1 surgical piece slice via `HybridArchiveClient` -> automatic Hot v2 promotion into
    /// the 10 GiB rolling cache).
    pub fn download_book_blocking(
        &self,
        req: DownloadRequest,
    ) -> Result<DownloadJob, ReaderCoreError> {
        let job_id = format!("dl-{}", JOB_SEQ.fetch_add(1, Ordering::SeqCst));
        let mut job = DownloadJob {
            job_id: job_id.clone(),
            title: req.doc.title.clone(),
            author: req.doc.author.clone(),
            format: req.doc.format.clone(),
            target_sha256: req.doc.file_sha256.clone(),
            state: DownloadState::Queued,
            progress_percent: 0.0,
            source_tier: None,
            error: None,
            completed_book: None,
            updated_at: now_unix_secs(),
        };
        self.record_job(&job);

        // 1. Instant local rolling-cache hit
        if let Some(ref target_sha) = req.doc.file_sha256 {
            if let Ok(existing) = self.cache.lock().unwrap().touch(target_sha) {
                job.state = DownloadState::Completed;
                job.progress_percent = 100.0;
                job.source_tier = Some("local-cache".to_owned());
                job.completed_book = Some(existing);
                job.updated_at = now_unix_secs();
                self.record_job(&job);
                return Ok(job);
            }
        }

        // 2. Acquire bytes via Hot BitTorrent v2 swarm or Cold v1 surgical piece slice
        let res = self.acquire_book_bytes(&req, &mut job);
        match res {
            Ok((bytes, tier_label)) => {
                job.state = DownloadState::Verifying;
                job.progress_percent = 90.0;
                job.updated_at = now_unix_secs();
                self.record_job(&job);

                let web_seeds: Vec<String> = req.doc.oa_pdf_url.clone().into_iter().collect();
                let session = Arc::clone(&self.session.lock().unwrap());
                let (entry, _) = self.cache.lock().unwrap().store_and_promote(
                    &bytes,
                    Some(req.doc.work_cluster_id.clone()),
                    req.doc.title.clone(),
                    req.doc.author.clone(),
                    req.doc.format.clone(),
                    req.doc.language.clone(),
                    req.doc.year,
                    tier_label.clone(),
                    web_seeds,
                    &session,
                )?;
                self.refresh_wifi_sync_catalog();

                job.state = DownloadState::Completed;
                job.progress_percent = 100.0;
                job.source_tier = Some(tier_label);
                job.completed_book = Some(entry);
                job.updated_at = now_unix_secs();
                self.record_job(&job);
                Ok(job)
            }
            Err(err) => {
                job.state = DownloadState::Failed;
                job.error = Some(err.to_string());
                job.updated_at = now_unix_secs();
                self.record_job(&job);
                Err(err)
            }
        }
    }

    fn acquire_book_bytes(
        &self,
        req: &DownloadRequest,
        job: &mut DownloadJob,
    ) -> Result<(Vec<u8>, String), ReaderCoreError> {
        let hot_peers: Vec<SocketAddr> = req
            .hot_peers
            .iter()
            .filter_map(|s| s.parse().ok())
            .collect();
        let cold_peers: Vec<SocketAddr> = req
            .cold_peers
            .iter()
            .filter_map(|s| s.parse().ok())
            .collect();

        // A. Direct Hot BitTorrent v2 swarm transfer when torrent file + peers/DHT are available
        if let Some(ref tp) = req.hot_v2_torrent_path {
            if tp.is_file() {
                job.state = DownloadState::FetchingHot;
                job.progress_percent = 25.0;
                job.updated_at = now_unix_secs();
                self.record_job(job);

                let tbytes = fs::read(tp)?;
                let dl_tmp = self.data_dir.join("tmp_downloads").join(&job.job_id);
                fs::create_dir_all(&dl_tmp)?;
                let session = Arc::clone(&self.session.lock().unwrap());
                let hid = session.add_torrent_bytes(&tbytes, &dl_tmp, false, false, false)?;
                if let Some(ref oa_url) = req.doc.oa_pdf_url {
                    let _ = session.add_url_seed(hid, oa_url);
                }
                for peer in &hot_peers {
                    let _ = session.connect_peer(hid, &peer.ip().to_string(), peer.port());
                }
                session.wait_for_seeding(hid, Duration::from_secs(15))?;
                let _ = session.remove_torrent(hid, false);

                let downloaded = find_first_regular_file(&dl_tmp)?;
                let bytes = fs::read(&downloaded)?;
                let _ = fs::remove_dir_all(&dl_tmp);
                return Ok((bytes, "hot-v2".to_owned()));
            }
        }

        // B. Phase 2 HybridArchiveClient (Cold v1 surgical piece slice -> Hot v2 promotion)
        if let Some(ref ret_json) = req.doc.retrieval_json {
            if let Ok(record) = serde_json::from_str::<ContainerOffsetRecord>(ret_json) {
                job.state = DownloadState::SlicingCold;
                job.progress_percent = 35.0;
                job.updated_at = now_unix_secs();
                self.record_job(job);

                let cas_dir = self.data_dir.join("slicer_cas");
                let cfg = build_session_config(&self.settings.lock().unwrap(), self.loopback_mode);
                let client = HybridArchiveClient::new(&cas_dir, &cfg)?;
                let mut fetch_req = FetchRequest::from_record(record);
                fetch_req.hot_peers = hot_peers;
                fetch_req.cold_peers = cold_peers;
                if let Some(ref cp) = req.cold_torrent_path {
                    if cp.is_file() {
                        fetch_req.cold_torrent_bytes = Some(fs::read(cp)?);
                    }
                }
                if let Some(ref oa_url) = req.doc.oa_pdf_url {
                    fetch_req.web_seeds.push(oa_url.clone());
                }
                fetch_req.hot_timeout = Duration::from_secs(8);
                fetch_req.cold_timeout = Duration::from_secs(15);

                let fetched = client.fetch_or_promote(&fetch_req)?;
                let bytes = fs::read(&fetched.saved_path)?;
                let tier = match fetched.tier {
                    FetchTier::LocalCache => "local-cache",
                    FetchTier::HotSwarmV2 => "hot-v2",
                    FetchTier::ColdSlicedAndPromoted => "cold-v1-promoted",
                };
                return Ok((bytes, tier.to_owned()));
            }
        }

        Err(ReaderCoreError::DownloadFailed(
            "no hot v2 torrent, cold container offset record, or cached copy available for this work".into(),
        ))
    }

    /// Imports a local `.epub` or `.pdf` file directly into the rolling cache & Hot v2 seeder.
    pub fn import_local_book(
        &self,
        source_path: &Path,
        title: Option<String>,
        author: Option<String>,
        language: Option<String>,
        year: Option<i64>,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        let bytes = fs::read(source_path)?;
        let ext = source_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("bin")
            .to_ascii_lowercase();

        let (resolved_title, resolved_author, resolved_lang) = if ext == "epub" {
            match crate::epub::parse_epub_bytes(&bytes) {
                Ok(parsed) => (
                    title.unwrap_or(parsed.title),
                    author.or(parsed.author),
                    language.or(parsed.language),
                ),
                Err(_) => (
                    title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                    author,
                    language,
                ),
            }
        } else {
            (
                title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                author,
                language,
            )
        };

        let session = Arc::clone(&self.session.lock().unwrap());
        let (entry, _) = self.cache.lock().unwrap().store_and_promote(
            &bytes,
            None,
            resolved_title,
            resolved_author,
            ext,
            resolved_lang,
            year,
            "local-import".to_owned(),
            vec![],
            &session,
        )?;
        self.refresh_wifi_sync_catalog();
        Ok(entry)
    }

    pub fn list_local_library(&self) -> Vec<CachedBookEntry> {
        let session = Arc::clone(&self.session.lock().unwrap());
        self.cache.lock().unwrap().list_books(&session)
    }

    pub fn list_downloads(&self) -> Vec<DownloadJob> {
        let mut jobs: Vec<DownloadJob> = self.downloads.lock().unwrap().values().cloned().collect();
        jobs.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        jobs
    }

    pub fn toggle_pin_book(
        &self,
        file_sha256: &str,
        pinned: bool,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        self.cache.lock().unwrap().set_pinned(file_sha256, pinned)
    }

    pub fn delete_local_book(&self, file_sha256: &str) -> Result<bool, ReaderCoreError> {
        let session = Arc::clone(&self.session.lock().unwrap());
        let removed = self
            .cache
            .lock()
            .unwrap()
            .delete_book(file_sha256, &session)?;
        self.refresh_wifi_sync_catalog();
        Ok(removed)
    }

    /// Opens a locally cached `.epub` book in the built-in native EPUB reader.
    pub fn open_epub_book(&self, file_sha256: &str) -> Result<ParsedEpubBook, ReaderCoreError> {
        let entry = self.cache.lock().unwrap().touch(file_sha256)?;
        parse_epub_file(&entry.file_path)
    }

    /// Returns Base64-encoded bytes of a locally cached `.pdf` for the built-in PDF.js canvas reader.
    pub fn read_pdf_base64(&self, file_sha256: &str) -> Result<String, ReaderCoreError> {
        let entry = self.cache.lock().unwrap().touch(file_sha256)?;
        let bytes = fs::read(&entry.file_path)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn save_reading_progress(
        &self,
        progress: ReadingProgress,
    ) -> Result<ReadingProgress, ReaderCoreError> {
        self.cache.lock().unwrap().save_progress(progress)
    }

    pub fn get_reading_progress(&self, file_sha256: &str) -> Option<ReadingProgress> {
        self.cache.lock().unwrap().get_progress(file_sha256)
    }

    /// Starts the local KOReader / OPDS 1.2 + E-Ink HTML Wi-Fi Sync server.
    pub fn start_wifi_sync(
        &self,
        port_override: Option<u16>,
        require_pin_override: Option<bool>,
    ) -> Result<WifiSyncStatus, ReaderCoreError> {
        let settings = self.settings.lock().unwrap().clone();
        let bind_ip = if self.loopback_mode {
            "127.0.0.1"
        } else {
            "0.0.0.0"
        };
        let port = port_override.unwrap_or(settings.wifi_sync_port);
        let require_pin = require_pin_override.unwrap_or(settings.wifi_sync_require_pin);
        let books = self.list_local_library();

        let mut guard = self.wifi_sync.lock().unwrap();
        if let Some(prev) = guard.take() {
            prev.stop();
        }
        let server = WifiSyncServer::start(bind_ip, port, require_pin, books)?;
        let status = server.status();
        *guard = Some(server);
        Ok(status)
    }

    pub fn stop_wifi_sync(&self) -> bool {
        let mut guard = self.wifi_sync.lock().unwrap();
        if let Some(server) = guard.take() {
            server.stop();
            true
        } else {
            false
        }
    }

    pub fn wifi_sync_status(&self) -> Option<WifiSyncStatus> {
        self.wifi_sync
            .lock()
            .unwrap()
            .as_ref()
            .map(WifiSyncServer::status)
    }

    fn refresh_wifi_sync_catalog(&self) {
        let books = self.list_local_library();
        if let Some(ref server) = *self.wifi_sync.lock().unwrap() {
            server.update_books(books);
        }
    }

    fn record_job(&self, job: &DownloadJob) {
        self.downloads
            .lock()
            .unwrap()
            .insert(job.job_id.clone(), job.clone());
    }
}

fn build_session_config(settings: &ReaderSettings, loopback_mode: bool) -> SessionConfig {
    let dl = i32::try_from(settings.download_rate_limit_kbps.saturating_mul(1024))
        .unwrap_or(i32::MAX);
    let ul = i32::try_from(settings.upload_rate_limit_kbps.saturating_mul(1024))
        .unwrap_or(i32::MAX);
    let mut cfg = settings.privacy_transport.to_session_config(dl, ul, "");
    if loopback_mode {
        cfg.listen_interfaces = "127.0.0.1:0".to_owned();
        cfg.allow_multiple_connections_per_ip = true;
    }
    cfg
}

fn fallback_title_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported Book")
        .replace(['_', '-'], " ")
}

fn find_first_regular_file(dir: &Path) -> Result<PathBuf, ReaderCoreError> {
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_file() {
            return Ok(p);
        }
        if p.is_dir() {
            if let Ok(found) = find_first_regular_file(&p) {
                return Ok(found);
            }
        }
    }
    Err(ReaderCoreError::DownloadFailed(format!(
        "no downloaded file found under {}",
        dir.display()
    )))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
    use libtorrent_bridge::{create_torrent, loopback_session_config};
    use manifest::CuratorKeypair;
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    use super::*;
    use crate::epub::build_minimal_epub_bytes;

    /// Full Phase 6 native `ReaderEngine` end-to-end test:
    /// 1. Origin seeder serves a genuine BitTorrent v2 `.epub` book.
    /// 2. Phase 3 Tantivy shard indexes the book.
    /// 3. `ReaderEngine` subscribes curator -> executes faceted search -> 1-click downloads over live
    ///    loopback `libtorrent-rasterbar` -> verifies rolling cache & Hot v2 promotion -> opens in
    ///    native EPUB reader -> persists reading progress -> serves exact book via KOReader OPDS Wi-Fi Sync!
    #[test]
    fn native_reader_engine_search_p2p_download_epub_read_and_koreader_sync() {
        let tmp = tempdir().unwrap();
        let origin_dir = tmp.path().join("origin_seed");
        let shard_dir = tmp.path().join("phase3_shard");
        let app_dir = tmp.path().join("reader_data");
        fs::create_dir_all(&origin_dir).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "The Elements of Euclid",
            "Euclid of Alexandria",
            &[
                ("Book I: Definitions", "<p>A point is that which has no part.</p>"),
                ("Book I: Postulates", "<p>To draw a straight line from any point to any point.</p>"),
            ],
        );
        let epub_sha = hex::encode(Sha256::digest(&epub_bytes));
        let epub_path = origin_dir.join("elements.epub");
        fs::write(&epub_path, &epub_bytes).unwrap();

        let created = create_torrent(&epub_path, 16_384, true, vec![], "euclid").unwrap();
        let v2_torrent_path = tmp.path().join("elements.v2.torrent");
        fs::write(&v2_torrent_path, &created.torrent_bytes).unwrap();

        // Live Hot-tier v2 seeder
        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let sh = seeder
            .add_torrent_bytes(&created.torrent_bytes, &origin_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(sh, Duration::from_secs(5)).unwrap();

        // Compile Phase 3 Tantivy shard containing Euclid's Elements
        let doc = CatalogDocument {
            work_cluster_id: "W-EUCLID-1".into(),
            title: "The Elements of Euclid".into(),
            author: Some("Euclid of Alexandria".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1847),
            is_stem: true,
            filesize: epub_bytes.len() as u64,
            demand_score: 98.0,
            file_sha256: Some(epub_sha.clone()),
            file_md5: None,
            bt2_merkle_root: Some(created.v2_infohash.clone()),
            v1_infohash: None,
            v2_infohash: Some(created.v2_infohash.clone()),
            collection_name: Some("core-mathematics-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        };
        compile_tantivy_shard(
            &[doc],
            &shard_dir,
            &ShardCompileOptions {
                shard_id: "math-base-v1".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        // Start native ReaderEngine in isolated loopback mode
        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        let kp = CuratorKeypair::generate().unwrap();
        engine
            .upsert_curator(
                "open-math-collective".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                90,
                Some(shard_dir),
                vec![],
                vec![],
                None,
            )
            .unwrap();

        // 1. Faceted federated search
        let search = engine
            .search(ReaderSearchRequest {
                text: "Euclid Elements".into(),
                format: Some("epub".into()),
                language: Some("en".into()),
                is_stem: Some(true),
                year_min: Some(1800),
                year_max: Some(1900),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.hits.len(), 1);
        let hit_doc = search.hits[0].doc.clone();
        assert_eq!(hit_doc.file_sha256.as_deref(), Some(epub_sha.as_str()));

        // 2. 1-click download over live BitTorrent v2 loopback peer
        let job = engine
            .download_book_blocking(DownloadRequest {
                doc: hit_doc,
                hot_v2_torrent_path: Some(v2_torrent_path),
                hot_peers: vec![format!("127.0.0.1:{}", seeder.listen_port())],
                cold_peers: vec![],
                cold_torrent_path: None,
            })
            .unwrap();
        assert_eq!(job.state, DownloadState::Completed);
        assert_eq!(job.source_tier.as_deref(), Some("hot-v2"));
        let book = job.completed_book.unwrap();
        assert_eq!(book.file_sha256, epub_sha);

        // 3. Open in native built-in EPUB reader & persist reading progress
        let parsed = engine.open_epub_book(&epub_sha).unwrap();
        assert_eq!(parsed.chapters.len(), 2);
        assert!(parsed.chapters[0].body_html.contains("no part"));
        engine
            .save_reading_progress(ReadingProgress {
                file_sha256: epub_sha.clone(),
                chapter_index: 1,
                pdf_page: 0,
                scroll_ratio: 0.42,
                updated_at: 0,
            })
            .unwrap();
        let prog = engine.get_reading_progress(&epub_sha).unwrap();
        assert_eq!(prog.chapter_index, 1);

        // 4. Start KOReader / OPDS Wi-Fi Sync and verify exact book download over HTTP!
        let sync = engine.start_wifi_sync(Some(0), Some(false)).unwrap();
        assert!(sync.running);
        assert_eq!(sync.books_available, 1);

        let mut stream = TcpStream::connect(&sync.bind_addr).unwrap();
        let req = format!(
            "GET /books/{epub_sha}/The_Elements_of_Euclid.epub HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        assert_eq!(&raw[split + 4..], epub_bytes.as_slice());

        assert!(engine.stop_wifi_sync());
    }
}
