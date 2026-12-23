//! Unified pure-native application engine (`ReaderEngine`) powering both Desktop and
//! Mobile Tauri v2 frontends, uniting:
//! - Phase 2: `libtorrent-rasterbar` 2.0 + Cold-to-Hot `HybridArchiveClient`
//! - Phase 3: `MultiShardSearcher` (128 KiB Tantivy VFS) + air-gapped `OfflineSqliteSearcher`
//! - Phase 4: `CuratorSubscriptionStore` + `FederatedCatalogSearcher` (deduplicated by `file_sha256`)
//! - Phase 6: 10 GiB rolling cache + gentle upload-capped Hot seeder, native EPUB/PDF reader,
//!   and KOReader/OPDS local Wi-Fi Sync server.


mod downloads;
mod library;
mod search;
mod seedbox;
mod sources;
mod sync;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use archive_schema::{CompressionFlag, ContainerOffsetRecord, ContainerType};
use base64::Engine as _;
use bt_slicer::{
    extract_and_verify_payload_with_codec_resolvers, CasStore, CodecHttpFetcher, FetchRequest,
    FetchTier, HybridArchiveClient, PinnedCodecHint,
};
use canonical_ir::{AssetKind, AssetRef, CanonicalBook, ExtractedAsset};
use corpus_pack::GlobalAssetPool;
use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
use libtorrent_bridge::{LibtorrentSession, SessionConfig};
use manifest::{
    fetch_curator_pack_from_url, fetch_url_bytes,
    fetch_url_bytes_with_progress, fetch_url_range_bytes, filter_swarm_tracker_entries, load_swarm_tracker_entries,
    parse_raivo_uri, CuratorInvite, CuratorKeypair, CuratorPack, CuratorSubscription,
    CuratorSubscriptionStore, DiscoveredCurator, FederatedCatalogSearcher, FederatedSearchHit,
    FederatedSearchResponse, GovernancePolicy, LibtorrentBep44Transport, MultiTransportResolver,
    NostrEnvelopeTransport, RaivoLink, SignedRootManifest, SwarmTrackerEntry, SwarmTrackerFilter,
    TorOnionHttpTransport, WorkMirrorSource, BEP44_DEFAULT_SALT,
};
use neural_codec::RnlmModel;
use pin_daemon::{pin_catalog_from_swarm_tracker_entries, PinCatalogFile, PrivacyTransport};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tantivy_p2p_vfs::{
    normalize_language_code, searcher::sort_facet_buckets, CatalogDocument, ChunkedVfsDirectory,
    HttpChunkFetcher, LocalChunkFetcher, MultiShardSearcher, OfflineSqliteSearcher, SearchQuery,
    SearchSort, ShardIndexManifest, TelemetrySnapshot,
};
use tracing::{info, warn};

use crate::annotations::{
    write_annotations_export_file, AnnotationsStore, BookAnnotation, ExportedAnnotationsResult,
    SaveAnnotationRequest,
};
use crate::canonical::{
    discover_adjacent_asset_pools, ext_candidates_for_mime, ext_for_asset_mime,
    extract_rbk_from_rpk, infer_asset_mime_and_kind, inspect_rpk_pack,
    install_codec_artifact_into_cas, is_rbk_bytes, list_installed_codecs_in_dirs,
    open_rpk_book_parsed, render_book_bytes_to_epub3, render_book_bytes_to_html,
    render_rbk_bytes_to_epub3, render_rbk_bytes_to_html, sanitize_export_stem, write_exported_book,
    ExportedBookFile, FetchedFacsimilePage, FetchedTier2Asset, InstalledCodecInfo, RpkPackOverview,
};
use crate::config::{normalize_ui_locale, ReaderSettings};
use crate::epub::ParsedEpubBook;
use crate::error::ReaderCoreError;
use crate::formats::{
    inspect_cbz_file, normalize_format_hint, parse_fb2_bytes,
    parse_readable_book_file_with_assets, read_cbz_page_bytes, read_cbz_page_file,
    ComicPagePayload, ParsedComicBook,
};
use crate::nostr::{
    builtin_nostr_relay_presets, discover_nostr_community_curators, make_nostr_relay_subscription,
    probe_nostr_relay, publish_book_to_nostr_nip35, publish_curator_to_nostr_directory,
    search_nostr_nip35_relay, NostrDirectoryRefreshReport, NostrIdentityStore, NostrIdentityView,
    NostrPublishReport, NostrRelayPreset, NostrRelayStore, NostrRelaySubscription,
};
use crate::opds::{
    builtin_opds_presets, make_opds_subscription, merge_multi_source_hits_sorted,
    probe_opds_catalog, resolve_opds_acquisition_url, search_opds_catalog, OpdsCatalogPreset,
    OpdsCatalogStore, OpdsCatalogView,
};
use crate::publisher::{
    attach_seeded_book_infohash, build_publish_preview, compile_sign_and_assemble_site_with_rpk,
    default_publish_trust_priority, distill_ingested_books_to_rpk, ingest_publish_sources,
    load_or_create_keypair, load_publisher_profiles, resolve_next_sequence, sanitize_curator_slug,
    save_publisher_profile, PublishPreview, PublishShardRequest, PublishShardResult,
    PublishedShardProfile,
};
use crate::seeder::{CacheSummary, CachedBookEntry, ReadingProgress, RollingCacheManager};
use crate::wifi_sync::{WifiSyncServer, WifiSyncStatus};

use crate::library_import::{
    compute_file_sha256_hex, scan_library_folder_or_calibre, BulkImportReport, BulkImportRequest,
};
use crate::seeder::UpdateBookMetadataRequest;
use crate::sync_backup::{
    build_nostr_sync_event, decode_nostr_sync_event, encrypt_backup_envelope, parse_backup_bytes,
    BackupExportResult, BackupImportReport, NostrSyncKeyBundle, NostrSyncPullReport,
    NostrSyncPushReport, OpdsSyncEntry, ReadingStateBackup, DEFAULT_PBKDF2_ITERATIONS,
    NOSTR_SYNC_D_TAG, NOSTR_SYNC_KIND, SYNC_BACKUP_SCHEMA_VERSION,
};

/// Acquires a mutex guard, recovering the inner value if a previous holder panicked.
pub(super) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Maximum allowed size (`32 MiB`) for a remote `index_manifest.json`.
const MAX_INDEX_MANIFEST_BYTES: usize = 32 * 1024 * 1024;
/// Maximum allowed size (`256 MiB`) for a direct open-access EPUB/PDF download.
const MAX_OPEN_ACCESS_BOOK_BYTES: usize = 256 * 1024 * 1024;
/// Maximum allowed size (`64 MiB`) for a single on-demand Tier 2 media asset.
const MAX_TIER2_ASSET_BYTES: usize = 64 * 1024 * 1024;
/// Maximum allowed size (`256 MiB`) for a Tier 3 original scan facsimile page or container.
const MAX_TIER3_FACSIMILE_BYTES: usize = 256 * 1024 * 1024;

/// Summary returned after importing one or more curators from a shareable [`CuratorPack`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackImportReport {
    pub pack_name: String,
    pub curators_imported: usize,
    pub subscriptions: Vec<CuratorSubscription>,
}

/// Preview summary of an external swarm tracker / magnet feed prior to importing or exporting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmTrackerPreview {
    pub total_parsed: usize,
    pub matched_count: usize,
    pub endangered_count: usize,
    pub total_bytes: u64,
    pub sample_entries: Vec<SwarmTrackerEntry>,
}

/// Result returned after compiling an imported swarm tracker feed into a local searchable Raivo shard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmTrackerImportReport {
    pub alias: String,
    pub entries_imported: usize,
    pub shard_dir: PathBuf,
    pub subscriptions: Vec<CuratorSubscription>,
}

/// Sync result for a single subscribed curator after manifest & index-manifest verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratorSyncStatus {
    pub alias: String,
    pub curator_id: String,
    pub synced: bool,
    pub sequence: u64,
    pub winning_transport: Option<String>,
    pub manifest_sha256: Option<String>,
    pub error: Option<String>,
}

/// Aggregated summary returned by [`ReaderEngine::sync_curators`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratorSyncSummary {
    pub synced_count: usize,
    pub failed_count: usize,
    pub results: Vec<CuratorSyncStatus>,
}

struct CachedCuratorSearcher {
    cache_key: String,
    searcher: Arc<MultiShardSearcher>,
}

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

/// Result returned after changing the default storage directory for downloaded books.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageLocationUpdate {
    pub effective_books_dir: PathBuf,
    pub is_custom: bool,
    pub books_moved: usize,
    pub status: AppStatusSnapshot,
}

/// High-level application snapshot rendered in the top bar / status panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppStatusSnapshot {
    pub app_version: String,
    pub data_dir: PathBuf,
    pub effective_books_dir: PathBuf,
    pub libtorrent_version: String,
    pub listen_port: u16,
    pub settings: ReaderSettings,
    pub cache: CacheSummary,
    pub subscribed_curators: usize,
    #[serde(default)]
    pub subscribed_opds_catalogs: usize,
    #[serde(default)]
    pub subscribed_nostr_relays: usize,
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
    #[serde(default)]
    pub min_filesize: Option<u64>,
    #[serde(default)]
    pub max_filesize: Option<u64>,
    #[serde(default)]
    pub sort_by: SearchSort,
    #[serde(default)]
    pub p2p_only: Option<bool>,
    /// Optional alias filter to restrict search to one subscribed curator, OPDS library, or Nostr relay.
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
    FetchingMagnet,
    SlicingCold,
    FetchingOpenAccess,
    Verifying,
    Paused,
    Cancelled,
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
    #[serde(default)]
    pub bytes_downloaded: u64,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub download_rate_bps: u64,
    #[serde(default)]
    pub upload_rate_bps: u64,
    #[serde(default)]
    pub active_peers: u32,
    #[serde(default)]
    pub active_seeds: u32,
    #[serde(default)]
    pub pieces_done: u32,
    #[serde(default)]
    pub pieces_total: u32,
    #[serde(default)]
    pub started_at: u64,
}

/// Aggregated live transfer telemetry across the download queue and background Hot-tier seeder.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SwarmTelemetrySnapshot {
    pub active_downloads: usize,
    pub paused_downloads: usize,
    pub completed_downloads: usize,
    pub failed_downloads: usize,
    pub total_download_rate_bps: u64,
    pub total_upload_rate_bps: u64,
    pub total_active_peers: u32,
    pub total_active_seeds: u32,
    pub seeding_books: usize,
    pub upload_limit_kbps: u32,
}

pub(super) struct DownloadControl {
    pub(super) paused: AtomicBool,
    pub(super) cancelled: AtomicBool,
    active_handle: Mutex<Option<(Arc<LibtorrentSession>, i64)>>,
    last_active_state: Mutex<DownloadState>,
}

impl DownloadControl {
    pub(super) fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            active_handle: Mutex::new(None),
            last_active_state: Mutex::new(DownloadState::Queued),
        }
    }

    pub(super) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(super) fn set_active_handle(&self, handle: Option<(Arc<LibtorrentSession>, i64)>) {
        *lock_unpoisoned(&self.active_handle) = handle;
    }

    pub(super) fn active_handle(&self) -> Option<(Arc<LibtorrentSession>, i64)> {
        lock_unpoisoned(&self.active_handle).clone()
    }

    pub(super) fn take_active_handle(&self) -> Option<(Arc<LibtorrentSession>, i64)> {
        lock_unpoisoned(&self.active_handle).take()
    }

    pub(super) fn set_last_active_state(&self, state: DownloadState) {
        if !matches!(
            state,
            DownloadState::Paused
                | DownloadState::Cancelled
                | DownloadState::Completed
                | DownloadState::Failed
        ) {
            *lock_unpoisoned(&self.last_active_state) = state;
        }
    }

    pub(super) fn last_active_state(&self) -> DownloadState {
        lock_unpoisoned(&self.last_active_state).clone()
    }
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
    /// Optional additional merged mirrors (curators, OPDS feeds & Nostr NIP-35 torrents) tried automatically if primary tiers fail.
    #[serde(default)]
    pub fallback_sources: Vec<WorkMirrorSource>,
}

/// Thread-safe native library engine managing search, downloads, rolling Hot-tier seeding,
/// reading state, Nostr Directory / NIP-35 feeds, and KOReader Wi-Fi Sync.
pub struct ReaderEngine {
    data_dir: PathBuf,
    settings_path: PathBuf,
    subs_path: PathBuf,
    opds_path: PathBuf,
    nostr_relays_path: PathBuf,
    nostr_identity_path: PathBuf,
    watermarks_path: PathBuf,
    seedbox_config_path: PathBuf,
    settings: Mutex<ReaderSettings>,
    session: Mutex<Arc<LibtorrentSession>>,
    cache: Mutex<RollingCacheManager>,
    annotations: Mutex<AnnotationsStore>,
    subscriptions: Mutex<CuratorSubscriptionStore>,
    opds_catalogs: Mutex<OpdsCatalogStore>,
    nostr_relays: Mutex<NostrRelayStore>,
    seedbox_config: Mutex<crate::seedbox::SeedboxConfig>,
    shard_cache: Mutex<HashMap<String, CachedCuratorSearcher>>,
    wifi_sync: Mutex<Option<WifiSyncServer>>,
    last_verified_update: Mutex<Option<crate::updater::UpdateCheckResult>>,
    downloads: Arc<Mutex<HashMap<String, DownloadJob>>>,
    download_controls: Arc<Mutex<HashMap<String, Arc<DownloadControl>>>>,
    loopback_mode: bool,
}


impl ReaderEngine {
    /// Opens or initializes a `ReaderEngine` rooted at `data_dir`.
    pub fn open(data_dir: &Path, loopback_mode: bool) -> Result<Self, ReaderCoreError> {
        fs::create_dir_all(data_dir)?;
        let settings_path = data_dir.join("reader_settings.json");
        let subs_path = data_dir.join("subscriptions.json");
        let opds_path = data_dir.join("opds_catalogs.json");
        let nostr_relays_path = data_dir.join("nostr_relays.json");
        let nostr_identity_path = data_dir.join("nostr_identity.json");
        let watermarks_path = data_dir.join("watermarks.json");
        let annotations_path = data_dir.join("annotations.json");
        let seedbox_config_path = data_dir.join("seedbox_config.json");

        let fallback = if loopback_mode {
            ReaderSettings::loopback_defaults()
        } else {
            ReaderSettings::default()
        };
        let settings = ReaderSettings::load_or_default(&settings_path, fallback)?;
        let session_cfg = build_session_config(&settings, loopback_mode);
        let session = Arc::new(LibtorrentSession::new(&session_cfg)?);

        let mut cache = RollingCacheManager::open_with_books_dir(
            data_dir,
            settings.books_storage_dir.as_deref(),
            settings.rolling_cache_budget_bytes,
            settings.background_seeding_enabled,
        )?;
        cache.restore_background_seeds(&session);

        let annotations = AnnotationsStore::open(annotations_path)?;
        let subscriptions = CuratorSubscriptionStore::load_or_default(&subs_path)?;
        let opds_catalogs = OpdsCatalogStore::load_or_default(&opds_path)?;
        let nostr_relays = NostrRelayStore::load_or_default(&nostr_relays_path)?;
        let seedbox_config = crate::seedbox::SeedboxConfig::load_or_default(&seedbox_config_path)?;

        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            settings_path,
            subs_path,
            opds_path,
            nostr_relays_path,
            nostr_identity_path,
            watermarks_path,
            seedbox_config_path,
            settings: Mutex::new(settings),
            session: Mutex::new(session),
            cache: Mutex::new(cache),
            annotations: Mutex::new(annotations),
            subscriptions: Mutex::new(subscriptions),
            opds_catalogs: Mutex::new(opds_catalogs),
            nostr_relays: Mutex::new(nostr_relays),
            seedbox_config: Mutex::new(seedbox_config),
            shard_cache: Mutex::new(HashMap::new()),
            wifi_sync: Mutex::new(None),
            last_verified_update: Mutex::new(None),
            downloads: Arc::new(Mutex::new(HashMap::new())),
            download_controls: Arc::new(Mutex::new(HashMap::new())),
            loopback_mode,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn tier2_assets_dir(&self) -> PathBuf {
        self.data_dir.join("tier2_assets")
    }

    pub fn tier3_facsimiles_dir(&self) -> PathBuf {
        self.data_dir.join("tier3_facsimiles")
    }

    pub fn codecs_dir(&self) -> PathBuf {
        self.data_dir.join("codecs")
    }

    pub fn slicer_cas_dir(&self) -> PathBuf {
        self.data_dir.join("slicer_cas")
    }

    pub fn exports_dir(&self) -> PathBuf {
        self.data_dir.join("exports")
    }

    pub fn effective_books_dir(&self) -> PathBuf {
        lock_unpoisoned(&self.cache).books_dir().to_path_buf()
    }

    pub fn listen_port(&self) -> u16 {
        lock_unpoisoned(&self.session).listen_port()
    }

    pub fn status_snapshot(&self) -> AppStatusSnapshot {
        let settings = lock_unpoisoned(&self.settings).redacted_for_ui();
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let (cache_summary, effective_books_dir) = {
            let mut c = lock_unpoisoned(&self.cache);
            let dir = c.books_dir().to_path_buf();
            let summary = c.summary(&session);
            (summary, dir)
        };
        let subscribed_curators = lock_unpoisoned(&self.subscriptions)
            .subscriptions
            .iter()
            .filter(|s| s.enabled)
            .count();
        let subscribed_opds_catalogs = lock_unpoisoned(&self.opds_catalogs)
            .catalogs
            .iter()
            .filter(|c| c.enabled)
            .count();
        let subscribed_nostr_relays = lock_unpoisoned(&self.nostr_relays)
            .relays
            .iter()
            .filter(|r| r.enabled)
            .count();
        let active_downloads = lock_unpoisoned(&self.downloads)
            .values()
            .filter(|j| {
                matches!(
                    j.state,
                    DownloadState::Queued
                        | DownloadState::FetchingHot
                        | DownloadState::FetchingMagnet
                        | DownloadState::SlicingCold
                        | DownloadState::FetchingOpenAccess
                        | DownloadState::Verifying
                )
            })
            .count();
        let wifi_sync = lock_unpoisoned(&self.wifi_sync)
            .as_ref()
            .map(WifiSyncServer::status);

        AppStatusSnapshot {
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            data_dir: self.data_dir.clone(),
            effective_books_dir,
            libtorrent_version: libtorrent_bridge::version(),
            listen_port: session.listen_port(),
            settings,
            cache: cache_summary,
            subscribed_curators,
            subscribed_opds_catalogs,
            subscribed_nostr_relays,
            active_downloads,
            wifi_sync,
        }
    }

    /// Updates rolling cache budget, upload rate cap, background seeding toggle, storage dir, locale, or privacy mode.
    pub fn update_settings(&self, mut new_settings: ReaderSettings) -> Result<AppStatusSnapshot, ReaderCoreError> {
        new_settings.books_storage_dir = normalize_optional_dir(new_settings.books_storage_dir);
        new_settings.ui_locale = normalize_ui_locale(&new_settings.ui_locale);
        let target_books_dir = new_settings
            .books_storage_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("books"));

        let (privacy_changed, need_session_rebuild, books_dir_changed) = {
            let settings_guard = lock_unpoisoned(&self.settings);
            if let PrivacyTransport::Socks5 {
                host,
                port,
                username,
                password,
                ..
            } = &mut new_settings.privacy_transport
            {
                let norm_user = username
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                *username = norm_user;
                match password {
                    Some(p) if p.is_empty() => {
                        // Explicit clear sentinel from UI/API.
                        *password = None;
                    }
                    Some(_) => {}
                    None => {
                        if let PrivacyTransport::Socks5 {
                            host: old_host,
                            port: old_port,
                            username: old_user,
                            password: old_pass,
                            ..
                        } = &settings_guard.privacy_transport
                        {
                            let old_user_norm = old_user
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if old_host.trim().eq_ignore_ascii_case(host.trim())
                                && *old_port == *port
                                && old_user_norm == username.as_deref()
                            {
                                *password = old_pass.clone();
                            }
                        }
                    }
                }
            }
            let privacy_changed = settings_guard.privacy_transport != new_settings.privacy_transport;
            let need_session_rebuild = settings_guard.upload_rate_limit_kbps
                != new_settings.upload_rate_limit_kbps
                || settings_guard.download_rate_limit_kbps != new_settings.download_rate_limit_kbps
                || privacy_changed;
            let books_dir_changed = settings_guard.books_storage_dir != new_settings.books_storage_dir;
            (privacy_changed, need_session_rebuild, books_dir_changed)
        };

        let fresh_session = if need_session_rebuild {
            let cfg = build_session_config(&new_settings, self.loopback_mode);
            Some(Arc::new(LibtorrentSession::new(&cfg)?))
        } else {
            None
        };

        let mut prev_books_dir = None;
        if books_dir_changed {
            let session = Arc::clone(&lock_unpoisoned(&self.session));
            let mut cache = lock_unpoisoned(&self.cache);
            prev_books_dir = Some(cache.books_dir().to_path_buf());
            cache.set_books_dir(&target_books_dir, false, &session)?;
        }

        let save_res = {
            let mut settings_guard = lock_unpoisoned(&self.settings);
            new_settings.save_atomic(&self.settings_path).map(|()| {
                *settings_guard = new_settings.clone();
            })
        };
        if let Err(err) = save_res {
            if let Some(prev) = prev_books_dir {
                let session = Arc::clone(&lock_unpoisoned(&self.session));
                let _ = lock_unpoisoned(&self.cache).set_books_dir(&prev, false, &session);
            }
            return Err(err);
        }

        if privacy_changed {
            lock_unpoisoned(&self.shard_cache).clear();
        }

        if let Some(fresh_session) = fresh_session {
            // Consistent lock ordering across engine: `self.session` -> `self.cache`.
            // Swapping the session and migrating seed handles together ensures no caller
            // observes `fresh_session` paired with stale handle IDs from `old_session`.
            let old_session = {
                let mut s_guard = lock_unpoisoned(&self.session);
                let old_session = std::mem::replace(&mut *s_guard, Arc::clone(&fresh_session));
                let mut c_guard = lock_unpoisoned(&self.cache);
                c_guard.detach_all_seeds(&old_session);
                c_guard.set_policy(
                    new_settings.rolling_cache_budget_bytes,
                    new_settings.background_seeding_enabled,
                    &fresh_session,
                )?;
                old_session
            };
            if privacy_changed {
                old_session.pause();
            }
        } else {
            let session = Arc::clone(&lock_unpoisoned(&self.session));
            lock_unpoisoned(&self.cache).set_policy(
                new_settings.rolling_cache_budget_bytes,
                new_settings.background_seeding_enabled,
                &session,
            )?;
        }

        self.refresh_wifi_sync_catalog();
        Ok(self.status_snapshot())
    }

    /// Persists the preferred UI display locale (`"auto"`, `"en"`, `"es"`, `"zh"`, `"ar"`, etc.)
    /// atomically without interrupting active downloads or Hot v2 seeding.
    pub fn set_ui_locale(&self, locale: &str) -> Result<AppStatusSnapshot, ReaderCoreError> {
        let normalized = normalize_ui_locale(locale);
        {
            let mut settings_guard = lock_unpoisoned(&self.settings);
            if settings_guard.ui_locale != normalized {
                settings_guard.ui_locale = normalized;
                settings_guard.save_atomic(&self.settings_path)?;
            }
        }
        Ok(self.status_snapshot())
    }

    /// Configures the default storage directory for downloaded books (`None` resets to `<data_dir>/books`)
    /// and optionally migrates all existing downloaded books into the new folder.
    pub fn set_books_storage_dir(
        &self,
        new_dir: Option<PathBuf>,
        migrate_existing: bool,
    ) -> Result<StorageLocationUpdate, ReaderCoreError> {
        let normalized = normalize_optional_dir(new_dir);
        let is_custom = normalized.is_some();
        let effective = normalized
            .clone()
            .unwrap_or_else(|| self.data_dir.join("books"));

        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let books_moved = lock_unpoisoned(&self.cache)
            .set_books_dir(&effective, migrate_existing, &session)?;

        {
            let mut settings_guard = lock_unpoisoned(&self.settings);
            settings_guard.books_storage_dir = normalized;
            settings_guard.save_atomic(&self.settings_path)?;
        }

        self.refresh_wifi_sync_catalog();
        Ok(StorageLocationUpdate {
            effective_books_dir: effective,
            is_custom,
            books_moved,
            status: self.status_snapshot(),
        })
    }

    /// Checks the latest GitHub Release against the running app version while honoring the user's
    /// configured privacy transport (`SOCKS5h` in SOCKS5 mode, fail-closed in I2P SAM mode).
    pub fn check_for_updates(
        &self,
        api_url_override: Option<&str>,
    ) -> Result<crate::updater::UpdateCheckResult, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let api_url = api_url_override.unwrap_or(crate::updater::DEFAULT_RELEASES_API_URL);
        let result = crate::updater::check_latest_github_release(
            env!("CARGO_PKG_VERSION"),
            api_url,
            socks5_proxy.as_deref(),
            Duration::from_secs(15),
        )?;
        if api_url_override.is_none() {
            *lock_unpoisoned(&self.last_verified_update) = Some(result.clone());
        }
        Ok(result)
    }

    /// Returns the most recently verified official GitHub Release check (if checked within the
    /// last hour), or fetches a fresh verified check directly from GitHub Releases.
    ///
    /// Used by native update installation so the installer URL, asset name, and checksums URL
    /// are never accepted from untrusted WebView IPC inputs.
    pub fn latest_verified_update_or_refresh(
        &self,
    ) -> Result<crate::updater::UpdateCheckResult, ReaderCoreError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(cached) = lock_unpoisoned(&self.last_verified_update).clone() {
            if now.saturating_sub(cached.checked_at) <= 3600 {
                return Ok(cached);
            }
        }
        self.check_for_updates(None)
    }

    /// Downloads and strictly SHA-256-verifies the platform installer for `check` into
    /// `<data_dir>/updates/`.
    pub fn download_update(
        &self,
        check: &crate::updater::UpdateCheckResult,
    ) -> Result<crate::updater::DownloadedUpdate, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let updates_dir = self.data_dir.join("updates");
        crate::updater::download_and_verify_update(
            check,
            &updates_dir,
            socks5_proxy.as_deref(),
            Duration::from_secs(180),
        )
    }

    /// Returns `Ok(Some(proxy_addr))` for SOCKS5/Tor, `Ok(None)` for Clearnet/WireGuard,
    /// or `Err` (fail-closed) when `I2pSam` is active and clearnet HTTP/HTTPS is prohibited.
    fn resolve_http_proxy_policy(&self) -> Result<Option<String>, ReaderCoreError> {
        let transport = &lock_unpoisoned(&self.settings).privacy_transport;
        match transport {
            PrivacyTransport::Clearnet { .. } | PrivacyTransport::WireGuardInterface { .. } => {
                Ok(None)
            }
            PrivacyTransport::Socks5 { .. } => transport
                .socks5h_proxy_url()
                .map(Some)
                .ok_or_else(|| ReaderCoreError::DownloadFailed("SOCKS5 proxy host cannot be empty".into())),
            PrivacyTransport::I2pSam { .. } => Err(ReaderCoreError::DownloadFailed(
                "clearnet HTTP/HTTPS requests are disabled while I2P SAM privacy isolation is active"
                    .into(),
            )),
        }
    }

    /// Starts the local KOReader / OPDS 1.2 + E-Ink HTML Wi-Fi Sync server (synthesizing EPUB 3.3
    /// and HTML5 on the fly for cached `.rbk` canonical books with local Tier 2 assets).
    pub fn start_wifi_sync(
        &self,
        port_override: Option<u16>,
        require_pin_override: Option<bool>,
    ) -> Result<WifiSyncStatus, ReaderCoreError> {
        let settings = lock_unpoisoned(&self.settings).clone();
        let bind_ip = if self.loopback_mode {
            "127.0.0.1"
        } else {
            "0.0.0.0"
        };
        let port = port_override.unwrap_or(settings.wifi_sync_port);
        let require_pin = require_pin_override.unwrap_or(settings.wifi_sync_require_pin);
        let books = self.list_local_library();

        let mut guard = lock_unpoisoned(&self.wifi_sync);
        if let Some(prev) = guard.take() {
            prev.stop();
        }
        let server = WifiSyncServer::start_with_assets(
            bind_ip,
            port,
            require_pin,
            books,
            Some(self.tier2_assets_dir()),
        )?;
        let status = server.status();
        *guard = Some(server);
        Ok(status)
    }

    pub fn stop_wifi_sync(&self) -> bool {
        let mut guard = lock_unpoisoned(&self.wifi_sync);
        if let Some(server) = guard.take() {
            server.stop();
            true
        } else {
            false
        }
    }

    pub fn wifi_sync_status(&self) -> Option<WifiSyncStatus> {
        lock_unpoisoned(&self.wifi_sync)
            .as_ref()
            .map(WifiSyncServer::status)
    }

    fn refresh_wifi_sync_catalog(&self) {
        let books = self.list_local_library();
        if let Some(ref server) = *lock_unpoisoned(&self.wifi_sync) {
            server.update_books(books);
        }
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

fn normalize_optional_dir(dir: Option<PathBuf>) -> Option<PathBuf> {
    dir.and_then(|p| {
        let trimmed = p.to_string_lossy().trim().to_owned();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    })
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

