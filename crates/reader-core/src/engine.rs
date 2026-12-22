//! Unified pure-native application engine (`ReaderEngine`) powering both Desktop and
//! Mobile Tauri v2 frontends, uniting:
//! - Phase 2: `libtorrent-rasterbar` 2.0 + Cold-to-Hot `HybridArchiveClient`
//! - Phase 3: `MultiShardSearcher` (128 KiB Tantivy VFS) + air-gapped `OfflineSqliteSearcher`
//! - Phase 4: `CuratorSubscriptionStore` + `FederatedCatalogSearcher` (deduplicated by `file_sha256`)
//! - Phase 6: 10 GiB rolling cache + gentle upload-capped Hot seeder, native EPUB/PDF reader,
//!   and KOReader/OPDS local Wi-Fi Sync server.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    fetch_curator_pack_from_url, fetch_url_bytes, fetch_url_bytes_with_auth,
    fetch_url_range_bytes, filter_swarm_tracker_entries, load_swarm_tracker_entries,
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
    settings: Mutex<ReaderSettings>,
    session: Mutex<Arc<LibtorrentSession>>,
    cache: Mutex<RollingCacheManager>,
    annotations: Mutex<AnnotationsStore>,
    subscriptions: Mutex<CuratorSubscriptionStore>,
    opds_catalogs: Mutex<OpdsCatalogStore>,
    nostr_relays: Mutex<NostrRelayStore>,
    shard_cache: Mutex<HashMap<String, CachedCuratorSearcher>>,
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
        let opds_path = data_dir.join("opds_catalogs.json");
        let nostr_relays_path = data_dir.join("nostr_relays.json");
        let nostr_identity_path = data_dir.join("nostr_identity.json");
        let watermarks_path = data_dir.join("watermarks.json");
        let annotations_path = data_dir.join("annotations.json");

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

        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            settings_path,
            subs_path,
            opds_path,
            nostr_relays_path,
            nostr_identity_path,
            watermarks_path,
            settings: Mutex::new(settings),
            session: Mutex::new(session),
            cache: Mutex::new(cache),
            annotations: Mutex::new(annotations),
            subscriptions: Mutex::new(subscriptions),
            opds_catalogs: Mutex::new(opds_catalogs),
            nostr_relays: Mutex::new(nostr_relays),
            shard_cache: Mutex::new(HashMap::new()),
            wifi_sync: Mutex::new(None),
            downloads: Arc::new(Mutex::new(HashMap::new())),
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
        self.cache.lock().unwrap().books_dir().to_path_buf()
    }

    pub fn listen_port(&self) -> u16 {
        self.session.lock().unwrap().listen_port()
    }

    pub fn status_snapshot(&self) -> AppStatusSnapshot {
        let settings = self.settings.lock().unwrap().clone();
        let session = Arc::clone(&self.session.lock().unwrap());
        let (cache_summary, effective_books_dir) = {
            let mut c = self.cache.lock().unwrap();
            let dir = c.books_dir().to_path_buf();
            let summary = c.summary(&session);
            (summary, dir)
        };
        let subscribed_curators = self
            .subscriptions
            .lock()
            .unwrap()
            .subscriptions
            .iter()
            .filter(|s| s.enabled)
            .count();
        let subscribed_opds_catalogs = self
            .opds_catalogs
            .lock()
            .unwrap()
            .catalogs
            .iter()
            .filter(|c| c.enabled)
            .count();
        let subscribed_nostr_relays = self
            .nostr_relays
            .lock()
            .unwrap()
            .relays
            .iter()
            .filter(|r| r.enabled)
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
                        | DownloadState::FetchingMagnet
                        | DownloadState::SlicingCold
                        | DownloadState::FetchingOpenAccess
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

    pub fn list_opds_catalogs(&self) -> Vec<OpdsCatalogView> {
        self.opds_catalogs.lock().unwrap().views()
    }

    pub fn list_opds_presets(&self) -> Vec<OpdsCatalogPreset> {
        let store = self.opds_catalogs.lock().unwrap();
        builtin_opds_presets(&store)
    }

    /// Probes (discovering OPDS 1.2 OpenSearch or OPDS 2.0 search templates) and subscribes
    /// to an external OPDS 1.2/2.0 library catalog.
    #[allow(clippy::too_many_arguments)]
    pub fn add_opds_catalog(
        &self,
        id: Option<String>,
        alias: Option<String>,
        url: String,
        search_template_hint: Option<String>,
        feed_format_hint: Option<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Vec<OpdsCatalogView>, ReaderCoreError> {
        let trimmed_url = url.trim().to_owned();
        if !trimmed_url.starts_with("http://") && !trimmed_url.starts_with("https://") {
            return Err(ReaderCoreError::InvalidRequest(
                "OPDS catalog URL must start with http:// or https://".into(),
            ));
        }
        let socks5_proxy = self.resolve_http_proxy_policy()?;

        let (resolved_title, resolved_format, resolved_template) = match probe_opds_catalog(
            &trimmed_url,
            username.as_deref(),
            password.as_deref(),
            socks5_proxy.as_deref(),
            Duration::from_secs(12),
        ) {
            Ok(probed) => (
                probed.detected_title,
                probed.feed_format,
                probed.search_template.or(search_template_hint),
            ),
            Err(err) => {
                // Allow pre-configured presets with a known search template only when no auth error
                let is_auth_err = err.to_string().contains("401") || err.to_string().contains("403");
                if !is_auth_err && search_template_hint.is_some() && id.is_some() {
                    warn!(url = %trimmed_url, %err, "OPDS probe failed for preset; saving with known search template");
                    (
                        None,
                        feed_format_hint.unwrap_or_else(|| "opds-1.2".to_owned()),
                        search_template_hint,
                    )
                } else {
                    return Err(err);
                }
            }
        };

        let final_alias = alias
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .or(resolved_title)
            .unwrap_or_else(|| {
                trimmed_url
                    .trim_start_matches("https://")
                    .trim_start_matches("http://")
                    .split('/')
                    .next()
                    .unwrap_or("OPDS Library")
                    .to_owned()
            });

        let sub = make_opds_subscription(
            id,
            final_alias,
            trimmed_url,
            resolved_template,
            resolved_format,
            username,
            password,
        );

        let mut store = self.opds_catalogs.lock().unwrap();
        store.upsert(sub);
        store.save_atomic(&self.opds_path)?;
        Ok(store.views())
    }

    pub fn toggle_opds_catalog(
        &self,
        id_or_alias: &str,
        enabled: bool,
    ) -> Result<Vec<OpdsCatalogView>, ReaderCoreError> {
        let mut store = self.opds_catalogs.lock().unwrap();
        let Some(cat) = store.find_mut(id_or_alias) else {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "OPDS catalog '{id_or_alias}' not found"
            )));
        };
        cat.enabled = enabled;
        store.save_atomic(&self.opds_path)?;
        Ok(store.views())
    }

    pub fn remove_opds_catalog(
        &self,
        id_or_alias: &str,
    ) -> Result<Vec<OpdsCatalogView>, ReaderCoreError> {
        let mut store = self.opds_catalogs.lock().unwrap();
        store.remove(id_or_alias);
        store.save_atomic(&self.opds_path)?;
        Ok(store.views())
    }

    pub fn list_nostr_relays(&self) -> Vec<NostrRelaySubscription> {
        self.nostr_relays.lock().unwrap().relays.clone()
    }

    pub fn list_nostr_relay_presets(&self) -> Vec<NostrRelayPreset> {
        let store = self.nostr_relays.lock().unwrap();
        builtin_nostr_relay_presets(&store)
    }

    /// Returns the public view of the local Nostr publisher identity (generating one lazily if needed).
    pub fn nostr_identity(&self) -> Result<NostrIdentityView, ReaderCoreError> {
        let id = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        Ok(id.view())
    }

    /// Probes (via NIP-11 / WebSocket) and subscribes to a Nostr relay (`wss://`, `ws://`, or `.onion` over `SOCKS5h`).
    #[allow(clippy::too_many_arguments)]
    pub fn add_nostr_relay(
        &self,
        id: Option<String>,
        alias: Option<String>,
        url: String,
        nip35_enabled: bool,
        directory_enabled: bool,
        books_only: bool,
        supports_nip50_hint: Option<bool>,
    ) -> Result<Vec<NostrRelaySubscription>, ReaderCoreError> {
        let trimmed_url = url.trim().to_owned();
        if !trimmed_url.starts_with("wss://") && !trimmed_url.starts_with("ws://") {
            return Err(ReaderCoreError::InvalidRequest(
                "Nostr relay URL must start with wss:// or ws://".into(),
            ));
        }
        let socks5_proxy = self.resolve_http_proxy_policy()?;

        let (detected_name, detected_nip50) = match probe_nostr_relay(
            &trimmed_url,
            socks5_proxy.as_deref(),
            Duration::from_secs(8),
        ) {
            Ok(probed) => (
                probed.detected_name,
                probed.supports_nip50 || supports_nip50_hint.unwrap_or(false),
            ),
            Err(err) => {
                // Allow curated presets to be saved even if temporarily unreachable
                if id.is_some() {
                    warn!(url = %trimmed_url, %err, "Nostr relay probe failed for preset; saving with hint");
                    (None, supports_nip50_hint.unwrap_or(false))
                } else {
                    return Err(err);
                }
            }
        };

        let final_alias = alias
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .or(detected_name)
            .unwrap_or_else(|| {
                trimmed_url
                    .trim_start_matches("wss://")
                    .trim_start_matches("ws://")
                    .split('/')
                    .next()
                    .unwrap_or("Nostr Relay")
                    .to_owned()
            });

        let sub = make_nostr_relay_subscription(
            id,
            final_alias,
            trimmed_url,
            nip35_enabled,
            directory_enabled,
            detected_nip50,
            books_only,
        );

        let mut store = self.nostr_relays.lock().unwrap();
        store.upsert(sub);
        store.save_atomic(&self.nostr_relays_path)?;
        Ok(store.relays.clone())
    }

    pub fn update_nostr_relay(
        &self,
        id: &str,
        enabled: Option<bool>,
        nip35_enabled: Option<bool>,
        directory_enabled: Option<bool>,
        books_only: Option<bool>,
    ) -> Result<Vec<NostrRelaySubscription>, ReaderCoreError> {
        let mut store = self.nostr_relays.lock().unwrap();
        if !store.update_options(id, enabled, nip35_enabled, directory_enabled, books_only) {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "Nostr relay '{id}' not found"
            )));
        }
        store.save_atomic(&self.nostr_relays_path)?;
        Ok(store.relays.clone())
    }

    pub fn remove_nostr_relay(
        &self,
        id_or_url: &str,
    ) -> Result<Vec<NostrRelaySubscription>, ReaderCoreError> {
        let mut store = self.nostr_relays.lock().unwrap();
        store.remove(id_or_url);
        store.save_atomic(&self.nostr_relays_path)?;
        Ok(store.relays.clone())
    }

    /// Queries all enabled Nostr directory relays for community-announced Raivo Curators (`kind: 30078`).
    pub fn discover_nostr_directory_curators(
        &self,
    ) -> Result<NostrDirectoryRefreshReport, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let relays = self.nostr_relays.lock().unwrap().relays.clone();
        let subscribed_ids: HashSet<String> = self
            .subscriptions
            .lock()
            .unwrap()
            .subscriptions
            .iter()
            .filter_map(|s| s.curator_id().ok())
            .collect();
        Ok(discover_nostr_community_curators(
            &relays,
            &subscribed_ids,
            socks5_proxy.as_deref(),
            Duration::from_secs(7),
        ))
    }

    /// Publishes one of the user's subscribed Raivo Curators to all enabled Nostr directory relays (`kind: 30078`).
    pub fn publish_curator_to_nostr(
        &self,
        alias_or_id: &str,
        description_override: Option<String>,
    ) -> Result<NostrPublishReport, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let mut invite = {
            let store = self.subscriptions.lock().unwrap();
            let sub = store
                .subscriptions
                .iter()
                .find(|s| {
                    s.alias == alias_or_id
                        || s.curator_id()
                            .map(|id| id == alias_or_id)
                            .unwrap_or(false)
                })
                .ok_or_else(|| {
                    ReaderCoreError::InvalidRequest(format!(
                        "subscribed curator '{alias_or_id}' not found"
                    ))
                })?;
            CuratorInvite::from_subscription(sub)?
        };
        if let Some(desc) = description_override.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
            invite.description = Some(desc);
        }
        let identity = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        let sk = identity.secret_key_bytes()?;
        let relays = self.nostr_relays.lock().unwrap().relays.clone();
        publish_curator_to_nostr_directory(
            &sk,
            &invite,
            &relays,
            socks5_proxy.as_deref(),
            Duration::from_secs(8),
        )
    }

    /// Publishes a locally cached Hot BitTorrent v2 book as a signed NIP-35 (`kind: 2003`) event
    /// to all enabled Nostr NIP-35 relays so other peers can discover and swarm-download it.
    pub fn publish_book_to_nostr(
        &self,
        file_sha256: &str,
    ) -> Result<NostrPublishReport, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let book = self
            .cache
            .lock()
            .unwrap()
            .get(file_sha256)
            .cloned()
            .ok_or_else(|| {
                ReaderCoreError::BookNotFound(format!("book '{file_sha256}' not found in local shelf"))
            })?;
        let identity = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        let sk = identity.secret_key_bytes()?;
        let relays = self.nostr_relays.lock().unwrap().relays.clone();
        publish_book_to_nostr_nip35(
            &sk,
            &book,
            &[],
            &relays,
            socks5_proxy.as_deref(),
            Duration::from_secs(8),
        )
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
            let settings_guard = self.settings.lock().unwrap();
            let privacy_changed = settings_guard.privacy_transport != new_settings.privacy_transport;
            let need_session_rebuild = settings_guard.upload_rate_limit_kbps
                != new_settings.upload_rate_limit_kbps
                || settings_guard.download_rate_limit_kbps != new_settings.download_rate_limit_kbps
                || privacy_changed;
            let books_dir_changed = settings_guard.books_storage_dir != new_settings.books_storage_dir;
            (privacy_changed, need_session_rebuild, books_dir_changed)
        };

        if books_dir_changed {
            let session = Arc::clone(&self.session.lock().unwrap());
            self.cache
                .lock()
                .unwrap()
                .set_books_dir(&target_books_dir, false, &session)?;
        }

        {
            let mut settings_guard = self.settings.lock().unwrap();
            new_settings.save_atomic(&self.settings_path)?;
            *settings_guard = new_settings.clone();
        }

        if privacy_changed {
            self.shard_cache.lock().unwrap().clear();
        }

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

    /// Persists the preferred UI display locale (`"auto"`, `"en"`, `"es"`, `"zh"`, `"ar"`, etc.)
    /// atomically without interrupting active downloads or Hot v2 seeding.
    pub fn set_ui_locale(&self, locale: &str) -> Result<AppStatusSnapshot, ReaderCoreError> {
        let normalized = normalize_ui_locale(locale);
        {
            let mut settings_guard = self.settings.lock().unwrap();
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

        let session = Arc::clone(&self.session.lock().unwrap());
        let books_moved = self
            .cache
            .lock()
            .unwrap()
            .set_books_dir(&effective, migrate_existing, &session)?;

        {
            let mut settings_guard = self.settings.lock().unwrap();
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
        crate::updater::check_latest_github_release(
            env!("CARGO_PKG_VERSION"),
            api_url,
            socks5_proxy.as_deref(),
            Duration::from_secs(15),
        )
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
        let cid = sub.curator_id()?;
        store.upsert(sub)?;
        if let Some(m) = verified_manifest {
            store.apply_verified_manifest(&alias, m)?;
        }
        store.save_atomic(&self.subs_path)?;
        self.shard_cache.lock().unwrap().remove(&cid);
        Ok(store.subscriptions.clone())
    }

    pub fn remove_curator(&self, alias_or_id: &str) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        let mut store = self.subscriptions.lock().unwrap();
        let cid = store
            .find(alias_or_id)
            .and_then(|s| s.curator_id().ok());
        store.remove(alias_or_id);
        store.save_atomic(&self.subs_path)?;
        if let Some(id) = cid {
            self.shard_cache.lock().unwrap().remove(&id);
        } else {
            self.shard_cache.lock().unwrap().clear();
        }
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
        let cid = sub.curator_id()?;
        let mut store = self.subscriptions.lock().unwrap();
        store.upsert(sub)?;
        store.save_atomic(&self.subs_path)?;
        self.shard_cache.lock().unwrap().remove(&cid);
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
        let mut invalidate_ids = Vec::new();
        for invite in &pack.curators {
            let cid = invite.canonical_id()?;
            if let Some(selected) = selected_canonical_ids {
                if !selected.iter().any(|s| s == &cid) {
                    continue;
                }
            }
            store.upsert(invite.to_subscription()?)?;
            invalidate_ids.push(cid);
            imported += 1;
        }
        store.save_atomic(&self.subs_path)?;
        let mut sc = self.shard_cache.lock().unwrap();
        for id in invalidate_ids {
            sc.remove(&id);
        }
        Ok(PackImportReport {
            pack_name: pack.pack_name,
            curators_imported: imported,
            subscriptions: store.subscriptions.clone(),
        })
    }

    /// Downloads and validates a remote [`CuratorPack`] JSON URL, respecting configured SOCKS5 proxy.
    pub fn fetch_curator_pack_url(&self, url: &str) -> Result<CuratorPack, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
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

    /// Synchronizes all enabled remote curator subscriptions (resolving Ed25519 / M-of-N signed
    /// manifests via HTTP/HTTPS/Tor mirrors, Nostr relays, and Mainline DHT `BEP 44`, enforcing
    /// persisted anti-rollback watermarks, and SHA-256-verifying remote `index_manifest.json`).
    pub fn sync_curators(&self) -> CuratorSyncSummary {
        let subs = self.subscriptions.lock().unwrap().subscriptions.clone();
        let mut results = Vec::new();
        let mut synced_count = 0usize;
        let mut failed_count = 0usize;

        for sub in subs {
            if !sub.enabled {
                continue;
            }
            if sub.local_shard_dir.as_ref().is_some_and(|d| d.join("index_manifest.json").is_file())
                && sub.mirror_urls.is_empty()
                && sub.nostr_relays.is_empty()
            {
                let cid = sub.curator_id().unwrap_or_else(|_| sub.alias.clone());
                results.push(CuratorSyncStatus {
                    alias: sub.alias,
                    curator_id: cid,
                    synced: true,
                    sequence: sub.last_seen_sequence,
                    winning_transport: Some("local-shard".to_owned()),
                    manifest_sha256: sub
                        .latest_manifest
                        .as_ref()
                        .map(|m| m.payload.base_manifest_sha256.clone()),
                    error: None,
                });
                synced_count += 1;
                continue;
            }

            match self.sync_curator(&sub.alias) {
                Ok(st) => {
                    synced_count += 1;
                    results.push(st);
                }
                Err(err) => {
                    failed_count += 1;
                    let cid = sub.curator_id().unwrap_or_else(|_| sub.alias.clone());
                    results.push(CuratorSyncStatus {
                        alias: sub.alias,
                        curator_id: cid,
                        synced: false,
                        sequence: sub.last_seen_sequence,
                        winning_transport: None,
                        manifest_sha256: None,
                        error: Some(err.to_string()),
                    });
                }
            }
        }

        CuratorSyncSummary {
            synced_count,
            failed_count,
            results,
        }
    }

    /// Synchronizes one subscribed curator by alias or canonical ID.
    pub fn sync_curator(&self, alias_or_id: &str) -> Result<CuratorSyncStatus, ReaderCoreError> {
        let sub = self
            .subscriptions
            .lock()
            .unwrap()
            .find(alias_or_id)
            .cloned()
            .ok_or_else(|| {
                ReaderCoreError::InvalidRequest(format!("curator '{alias_or_id}' not found"))
            })?;
        let curator_id = sub.curator_id()?;
        let socks5_proxy = self.resolve_http_proxy_policy()?;

        let mut resolver = MultiTransportResolver::new().with_watermark_store(&self.watermarks_path);

        let mut mirror_bases: Vec<String> = Vec::new();
        for raw_url in &sub.mirror_urls {
            let (manifest_url, base_url) = derive_manifest_and_mirror_base(raw_url);
            if !mirror_bases.iter().any(|u| u == &base_url) {
                mirror_bases.push(base_url);
            }
            let transport = match &socks5_proxy {
                Some(proxy) => {
                    TorOnionHttpTransport::via_socks5h(proxy, manifest_url, Duration::from_secs(15))
                }
                None => TorOnionHttpTransport::direct_http(manifest_url, Duration::from_secs(15)),
            };
            resolver = resolver.add_http_mirror(transport);
        }

        for relay_url in &sub.nostr_relays {
            let transport = match &socks5_proxy {
                Some(proxy) => NostrEnvelopeTransport::with_socks5_proxy(
                    relay_url,
                    proxy,
                    Duration::from_secs(10),
                ),
                None => NostrEnvelopeTransport::new(relay_url, Duration::from_secs(10)),
            };
            resolver = resolver.add_nostr_relay(transport);
        }

        // Attach BEP 44 Mainline DHT lookup when no mirrors/relays exist (or when non-loopback
        // and no fast static mirror is configured).
        let use_dht = !self.loopback_mode && sub.mirror_urls.is_empty();
        if use_dht {
            let session = Arc::clone(&self.session.lock().unwrap());
            let salt = if sub.dht_salt.trim().is_empty() {
                BEP44_DEFAULT_SALT.to_owned()
            } else {
                sub.dht_salt.clone()
            };
            resolver = resolver.with_dht(LibtorrentBep44Transport::new(
                session,
                salt,
                Duration::from_secs(6),
            ));
        }

        let min_seq = if sub.last_seen_sequence > 0 {
            Some(sub.last_seen_sequence)
        } else {
            None
        };

        let resolution = resolver.resolve(&sub.governance, min_seq)?;
        let Some(verified_manifest) = resolution.manifest else {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "curator '{}' resolved sequence {} over {} without a full signed root manifest",
                sub.alias, resolution.winning_sequence, resolution.winning_transport
            )));
        };

        let base_manifest_sha256 = verified_manifest.payload.base_manifest_sha256.clone();

        // Collect any additional HTTP/HTTPS mirror bases published inside the verified manifest
        for relay in &verified_manifest.payload.bootstrap_relays {
            let trimmed = relay.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let (_, base) = derive_manifest_and_mirror_base(trimmed);
                if !mirror_bases.iter().any(|u| u == &base) {
                    mirror_bases.push(base);
                }
            }
        }

        // Ensure base `index_manifest.json` (and any delta manifests) are cached & SHA-256 verified
        let cache_dir = self.remote_shard_cache_dir(&curator_id);
        if !mirror_bases.is_empty() {
            ensure_verified_index_manifest(
                &cache_dir.join("index_manifest.json"),
                &base_manifest_sha256,
                &mirror_bases,
                "index_manifest.json",
                socks5_proxy.as_deref(),
            )?;

            for delta in &verified_manifest.payload.delta_segments {
                let rel_path = format!("deltas/{}/index_manifest.json", delta.shard_id);
                let dest = cache_dir
                    .join("deltas")
                    .join(&delta.shard_id)
                    .join("index_manifest.json");
                if let Err(err) = ensure_verified_index_manifest(
                    &dest,
                    &delta.manifest_sha256,
                    &mirror_bases,
                    &rel_path,
                    socks5_proxy.as_deref(),
                ) {
                    warn!(
                        curator = %sub.alias,
                        delta_id = %delta.shard_id,
                        %err,
                        "failed to sync optional delta shard manifest"
                    );
                }
            }
        }

        {
            let mut store = self.subscriptions.lock().unwrap();
            store.apply_verified_manifest(&sub.alias, verified_manifest)?;
            store.save_atomic(&self.subs_path)?;
        }
        self.shard_cache.lock().unwrap().remove(&curator_id);

        info!(
            curator = %sub.alias,
            sequence = resolution.winning_sequence,
            transport = %resolution.winning_transport,
            "synchronized verified curator manifest"
        );

        Ok(CuratorSyncStatus {
            alias: sub.alias,
            curator_id,
            synced: true,
            sequence: resolution.winning_sequence,
            winning_transport: Some(resolution.winning_transport),
            manifest_sha256: Some(base_manifest_sha256),
            error: None,
        })
    }

    /// Executes a faceted search across all subscribed curators' Tantivy shards AND enabled
    /// external OPDS 1.2/2.0 catalogs, merging matching works across sources into unified
    /// multi-source work cards, or falling back to the configured offline SQLite FTS5 DB.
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
            min_filesize: req.min_filesize,
            max_filesize: req.max_filesize,
            sort_by: req.sort_by,
            p2p_only: req.p2p_only,
            limit: req.limit.clamp(1, 200),
            offset: req.offset.min(2_000),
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
                    match self.open_cached_local_searcher(sub, shard_dir) {
                        Ok(searcher) => {
                            fed.add_shared_curator(&sub.alias, sub.trust_priority, searcher);
                            continue;
                        }
                        Err(err) => {
                            warn!(curator = %sub.alias, %err, "failed opening local curator shard");
                        }
                    }
                }
            }

            if !sub.mirror_urls.is_empty()
                || sub.latest_manifest.is_some()
                || !sub.nostr_relays.is_empty()
            {
                match self.open_or_sync_remote_searcher(sub) {
                    Ok(searcher) => {
                        fed.add_shared_curator(&sub.alias, sub.trust_priority, searcher);
                    }
                    Err(err) => {
                        warn!(
                            curator = %sub.alias,
                            %err,
                            "skipping unreachable remote curator during search"
                        );
                    }
                }
            }
        }

        // Collect enabled external OPDS 1.2 / 2.0 catalogs matching the optional source filter
        // (skipped when `p2p_only` is active, since OPDS feeds carry HTTP links rather than P2P swarms)
        let enabled_opds: Vec<_> = if query.p2p_only == Some(true) {
            Vec::new()
        } else {
            self.opds_catalogs
                .lock()
                .unwrap()
                .catalogs
                .iter()
                .filter(|c| c.enabled)
                .filter(|c| match req.curator_alias.as_deref() {
                    Some(only) if !only.is_empty() => c.alias == only || c.id == only,
                    _ => true,
                })
                .cloned()
                .collect()
        };

        // Collect enabled Nostr relays with NIP-35 search active matching the optional source filter
        let enabled_nostr: Vec<_> = self
            .nostr_relays
            .lock()
            .unwrap()
            .relays
            .iter()
            .filter(|r| r.enabled && r.nip35_enabled)
            .filter(|r| match req.curator_alias.as_deref() {
                Some(only) if !only.is_empty() => r.alias == only || r.id == only,
                _ => true,
            })
            .cloned()
            .collect();

        let has_active_query = !query.text.trim().is_empty()
            || query.isbn13.as_deref().is_some_and(|s| !s.trim().is_empty())
            || query.doi.as_deref().is_some_and(|s| !s.trim().is_empty());

        let mut combined_hits: Vec<FederatedSearchHit> = Vec::new();
        let mut total_candidates = 0usize;
        let mut curator_has_more = false;
        let mut sources_queried = 0usize;
        let mut telemetry = TelemetrySnapshot::default();
        let mut combined_lang_facets: HashMap<String, u64> = HashMap::new();
        let mut combined_fmt_facets: HashMap<String, u64> = HashMap::new();

        if fed.curator_count() > 0 {
            let mut curator_query = query.clone();
            curator_query.offset = 0;
            curator_query.limit = (query.limit + query.offset + 1).saturating_mul(2).min(500);
            let resp = fed.search(&curator_query)?;
            sources_queried += resp.curators_queried;
            total_candidates += resp.total_candidates_matched;
            curator_has_more = resp.has_more;
            telemetry = resp.telemetry;
            for bucket in resp.language_facets {
                *combined_lang_facets.entry(bucket.value).or_insert(0) += bucket.count;
            }
            for bucket in resp.format_facets {
                *combined_fmt_facets.entry(bucket.value).or_insert(0) += bucket.count;
            }
            combined_hits.extend(resp.hits);
        }

        // Query external OPDS catalogs AND Nostr NIP-35 relays in parallel
        // (honoring SOCKS5h; skipped fail-closed under I2P SAM)
        let should_query_remote =
            (!enabled_opds.is_empty() || !enabled_nostr.is_empty())
                && (has_active_query || fed.curator_count() == 0);
        if should_query_remote {
            if let Ok(socks5_proxy) = self.resolve_http_proxy_policy() {
                type RemoteSourceHits =
                    Vec<(String, Result<Vec<FederatedSearchHit>, ReaderCoreError>)>;
                let (opds_results, nostr_results): (RemoteSourceHits, RemoteSourceHits) =
                    std::thread::scope(|scope| {
                    let opds_handles: Vec<_> = enabled_opds
                        .iter()
                        .map(|cat| {
                            let q = query.clone();
                            let proxy = socks5_proxy.clone();
                            scope.spawn(move || {
                                let res = search_opds_catalog(
                                    cat,
                                    &q,
                                    proxy.as_deref(),
                                    Duration::from_secs(6),
                                );
                                (cat.id.clone(), res)
                            })
                        })
                        .collect();

                    let nostr_handles: Vec<_> = enabled_nostr
                        .iter()
                        .map(|relay| {
                            let q = query.clone();
                            let proxy = socks5_proxy.clone();
                            scope.spawn(move || {
                                let res = search_nostr_nip35_relay(
                                    relay,
                                    &q,
                                    proxy.as_deref(),
                                    Duration::from_secs(6),
                                );
                                (relay.id.clone(), res)
                            })
                        })
                        .collect();

                    let opds_out = opds_handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect();
                    let nostr_out = nostr_handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect();
                    (opds_out, nostr_out)
                });

                if !opds_results.is_empty() {
                    let mut store = self.opds_catalogs.lock().unwrap();
                    let mut store_dirty = false;
                    for (cat_id, res) in opds_results {
                        sources_queried += 1;
                        match res {
                            Ok(hits) => {
                                total_candidates += hits.len();
                                for h in &hits {
                                    if let Some(norm) = h
                                        .doc
                                        .language
                                        .as_deref()
                                        .and_then(normalize_language_code)
                                    {
                                        *combined_lang_facets.entry(norm).or_insert(0) += 1;
                                    }
                                    let fmt = h.doc.format.trim().to_ascii_lowercase();
                                    if !fmt.is_empty() {
                                        *combined_fmt_facets.entry(fmt).or_insert(0) += 1;
                                    }
                                }
                                combined_hits.extend(hits);
                                if let Some(c) = store.find_mut(&cat_id) {
                                    if c.last_error.is_some() {
                                        c.last_error = None;
                                        store_dirty = true;
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(opds_id = %cat_id, %err, "OPDS catalog query failed; continuing");
                                if let Some(c) = store.find_mut(&cat_id) {
                                    c.last_error = Some(err.to_string());
                                    store_dirty = true;
                                }
                            }
                        }
                    }
                    if store_dirty {
                        let _ = store.save_atomic(&self.opds_path);
                    }
                }

                if !nostr_results.is_empty() {
                    let mut store = self.nostr_relays.lock().unwrap();
                    let mut store_dirty = false;
                    let checked_at = now_unix_secs();
                    for (relay_id, res) in nostr_results {
                        sources_queried += 1;
                        match res {
                            Ok(hits) => {
                                total_candidates += hits.len();
                                for h in &hits {
                                    if let Some(norm) = h
                                        .doc
                                        .language
                                        .as_deref()
                                        .and_then(normalize_language_code)
                                    {
                                        *combined_lang_facets.entry(norm).or_insert(0) += 1;
                                    }
                                    let fmt = h.doc.format.trim().to_ascii_lowercase();
                                    if !fmt.is_empty() {
                                        *combined_fmt_facets.entry(fmt).or_insert(0) += 1;
                                    }
                                }
                                combined_hits.extend(hits);
                                if let Some(r) = store.find_mut(&relay_id) {
                                    r.last_checked_at = Some(checked_at);
                                    if r.last_error.is_some() {
                                        r.last_error = None;
                                        store_dirty = true;
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(relay_id = %relay_id, %err, "Nostr NIP-35 relay query failed; continuing");
                                if let Some(r) = store.find_mut(&relay_id) {
                                    r.last_checked_at = Some(checked_at);
                                    r.last_error = Some(err.to_string());
                                    store_dirty = true;
                                }
                            }
                        }
                    }
                    if store_dirty {
                        let _ = store.save_atomic(&self.nostr_relays_path);
                    }
                }
            }
        }

        if sources_queried > 0 {
            let (merged, total_unique) = merge_multi_source_hits_sorted(
                combined_hits,
                query.sort_by,
                query.limit,
                query.offset,
            );
            let effective_total = if curator_has_more {
                total_candidates.max(total_unique)
            } else {
                total_unique
            };
            let has_more = total_unique > query.offset + query.limit
                || (curator_has_more && effective_total > query.offset + query.limit);
            return Ok(FederatedSearchResponse {
                hits: merged,
                curators_queried: sources_queried,
                total_candidates_matched: effective_total,
                has_more,
                telemetry,
                language_facets: sort_facet_buckets(combined_lang_facets, 64),
                format_facets: sort_facet_buckets(combined_fmt_facets, 32),
            });
        }

        // Air-gapped offline SQLite FTS5 fallback if configured
        let offline_path = self.settings.lock().unwrap().offline_sqlite_path.clone();
        if let Some(sqlite_path) = offline_path {
            if sqlite_path.is_file() {
                let sqlite = OfflineSqliteSearcher::open(&sqlite_path)?;
                let resp = sqlite.search(&query)?;
                let language_facets = resp.language_facets;
                let format_facets = resp.format_facets;
                let total_matched = resp.total_candidates_matched;
                let has_more = resp.has_more;
                let converted: Vec<FederatedSearchHit> = resp
                    .hits
                    .into_iter()
                    .map(|h| {
                        let mirror =
                            WorkMirrorSource::from_doc("offline-core-catalog", "offline", &h.doc);
                        FederatedSearchHit {
                            score: h.score,
                            primary_curator: "offline-core-catalog".to_owned(),
                            primary_shard_id: h.shard_id,
                            primary_trust_priority: 50,
                            curators_vouching: vec!["offline-core-catalog".to_owned()],
                            doc: h.doc,
                            sources: vec![mirror],
                        }
                    })
                    .collect();
                return Ok(FederatedSearchResponse {
                    hits: converted,
                    curators_queried: 1,
                    total_candidates_matched: total_matched,
                    has_more,
                    telemetry: TelemetrySnapshot::default(),
                    language_facets,
                    format_facets,
                });
            }
        }

        Ok(FederatedSearchResponse {
            hits: Vec::new(),
            curators_queried: 0,
            total_candidates_matched: 0,
            has_more: false,
            telemetry: TelemetrySnapshot::default(),
            language_facets: Vec::new(),
            format_facets: Vec::new(),
        })
    }

    fn open_cached_local_searcher(
        &self,
        sub: &CuratorSubscription,
        shard_dir: &Path,
    ) -> Result<Arc<MultiShardSearcher>, ReaderCoreError> {
        let curator_id = sub.curator_id()?;
        let manifest_path = shard_dir.join("index_manifest.json");
        let mtime = fs::metadata(&manifest_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let cache_key = format!("local:{}:{mtime}", shard_dir.display());

        if let Some(hit) = self.shard_cache.lock().unwrap().get(&curator_id) {
            if hit.cache_key == cache_key {
                return Ok(Arc::clone(&hit.searcher));
            }
        }

        let sm = ShardIndexManifest::from_file(&manifest_path)?;
        let fetcher = Arc::new(LocalChunkFetcher::new(shard_dir));
        let vfs = ChunkedVfsDirectory::new(sm, fetcher, 128, None);
        let searcher = Arc::new(MultiShardSearcher::open(vfs, vec![])?);
        self.shard_cache.lock().unwrap().insert(
            curator_id,
            CachedCuratorSearcher {
                cache_key,
                searcher: Arc::clone(&searcher),
            },
        );
        Ok(searcher)
    }

    fn open_or_sync_remote_searcher(
        &self,
        sub: &CuratorSubscription,
    ) -> Result<Arc<MultiShardSearcher>, ReaderCoreError> {
        let curator_id = sub.curator_id()?;
        let cache_dir = self.remote_shard_cache_dir(&curator_id);
        let manifest_path = cache_dir.join("index_manifest.json");

        // Auto-sync on first query if we have no verified root manifest or index_manifest yet
        let effective_sub = if sub.latest_manifest.is_none() || !manifest_path.is_file() {
            self.sync_curator(&sub.alias)?;
            self.subscriptions
                .lock()
                .unwrap()
                .find(&sub.alias)
                .cloned()
                .ok_or_else(|| {
                    ReaderCoreError::InvalidRequest(format!(
                        "curator '{}' disappeared during sync",
                        sub.alias
                    ))
                })?
        } else {
            sub.clone()
        };

        let Some(ref signed) = effective_sub.latest_manifest else {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "curator '{}' has no verified root manifest yet",
                effective_sub.alias
            )));
        };

        let delta_sig: String = signed
            .payload
            .delta_segments
            .iter()
            .map(|d| d.manifest_sha256.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let cache_key = format!(
            "remote:{}:{delta_sig}",
            signed.payload.base_manifest_sha256
        );

        if let Some(hit) = self.shard_cache.lock().unwrap().get(&curator_id) {
            if hit.cache_key == cache_key {
                return Ok(Arc::clone(&hit.searcher));
            }
        }

        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let mut mirror_bases: Vec<String> = Vec::new();
        for raw in &effective_sub.mirror_urls {
            let (_, base) = derive_manifest_and_mirror_base(raw);
            if !mirror_bases.iter().any(|u| u == &base) {
                mirror_bases.push(base);
            }
        }
        for relay in &signed.payload.bootstrap_relays {
            let trimmed = relay.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let (_, base) = derive_manifest_and_mirror_base(trimmed);
                if !mirror_bases.iter().any(|u| u == &base) {
                    mirror_bases.push(base);
                }
            }
        }

        if mirror_bases.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "curator '{}' has no HTTP/HTTPS/Tor chunk mirror URLs configured",
                effective_sub.alias
            )));
        }

        // Verify cached index_manifest.json matches the cryptographically signed root manifest
        ensure_verified_index_manifest(
            &manifest_path,
            &signed.payload.base_manifest_sha256,
            &mirror_bases,
            "index_manifest.json",
            socks5_proxy.as_deref(),
        )?;

        let base_manifest = ShardIndexManifest::from_file(&manifest_path)?;
        let base_fetcher = Arc::new(
            HttpChunkFetcher::with_mirrors(
                mirror_bases.clone(),
                socks5_proxy.as_deref(),
                Duration::from_secs(20),
            )
            .map_err(|e| ReaderCoreError::InvalidRequest(e.to_string()))?,
        );
        let base_vfs =
            ChunkedVfsDirectory::new(base_manifest, base_fetcher, 256, Some(cache_dir.clone()));

        let mut delta_dirs = Vec::new();
        for delta in &signed.payload.delta_segments {
            let delta_cache_dir = cache_dir.join("deltas").join(&delta.shard_id);
            let delta_manifest_path = delta_cache_dir.join("index_manifest.json");
            if delta_manifest_path.is_file() {
                if let Ok(dm) = ShardIndexManifest::from_file(&delta_manifest_path) {
                    let delta_bases: Vec<String> = mirror_bases
                        .iter()
                        .map(|b| format!("{b}/deltas/{}", delta.shard_id))
                        .collect();
                    if let Ok(df) = HttpChunkFetcher::with_mirrors(
                        delta_bases,
                        socks5_proxy.as_deref(),
                        Duration::from_secs(20),
                    ) {
                        delta_dirs.push(ChunkedVfsDirectory::new(
                            dm,
                            Arc::new(df),
                            64,
                            Some(delta_cache_dir),
                        ));
                    }
                }
            }
        }

        let searcher = Arc::new(MultiShardSearcher::open(base_vfs, delta_dirs)?);
        self.shard_cache.lock().unwrap().insert(
            curator_id,
            CachedCuratorSearcher {
                cache_key,
                searcher: Arc::clone(&searcher),
            },
        );
        Ok(searcher)
    }

    fn remote_shard_cache_dir(&self, curator_id: &str) -> PathBuf {
        let safe: String = curator_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.data_dir.join("shard_cache").join(safe)
    }

    /// Returns `Ok(Some(proxy_addr))` for SOCKS5/Tor, `Ok(None)` for Clearnet/WireGuard,
    /// or `Err` (fail-closed) when `I2pSam` is active and clearnet HTTP/HTTPS is prohibited.
    fn resolve_http_proxy_policy(&self) -> Result<Option<String>, ReaderCoreError> {
        match &self.settings.lock().unwrap().privacy_transport {
            PrivacyTransport::Clearnet { .. } | PrivacyTransport::WireGuardInterface { .. } => {
                Ok(None)
            }
            PrivacyTransport::Socks5 { host, port, .. } => Ok(Some(format!("{host}:{port}"))),
            PrivacyTransport::I2pSam { .. } => Err(ReaderCoreError::DownloadFailed(
                "clearnet HTTP/HTTPS requests are disabled while I2P SAM privacy isolation is active"
                    .into(),
            )),
        }
    }

    /// Executes a 1-click book acquisition synchronously across all available tiers:
    /// Local Rolling Cache -> Hot v2 `.torrent` -> Hot v2 Magnet (DHT) -> Cold v1 Surgical Piece
    /// Slice -> Legacy v1 Magnet (DHT) -> Direct Open-Access HTTPS/WebSeed -> automatic Hot v2
    /// promotion into the rolling cache.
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

        // 1. Instant local rolling-cache hit (by SHA-256 or work_cluster_id)
        let cached_hit = {
            let mut cache = self.cache.lock().unwrap();
            if let Some(ref target_sha) = req.doc.file_sha256 {
                cache
                    .touch(target_sha)
                    .ok()
                    .or_else(|| cache.touch_by_work_cluster_id(&req.doc.work_cluster_id).ok())
            } else {
                cache.touch_by_work_cluster_id(&req.doc.work_cluster_id).ok()
            }
        };
        if let Some(existing) = cached_hit {
            job.state = DownloadState::Completed;
            job.progress_percent = 100.0;
            job.source_tier = Some("local-cache".to_owned());
            job.target_sha256 = Some(existing.file_sha256.clone());
            job.completed_book = Some(existing);
            job.updated_at = now_unix_secs();
            self.record_job(&job);
            return Ok(job);
        }

        // 2. Acquire bytes via Hot BT v2, Cold v1 piece slice, legacy magnet, or open-access HTTPS
        let res = self.acquire_book_bytes(&req, &mut job);
        match res {
            Ok((bytes, tier_label)) => {
                job.state = DownloadState::Verifying;
                job.progress_percent = 90.0;
                job.updated_at = now_unix_secs();
                self.record_job(&job);

                let web_seeds: Vec<String> = req.doc.oa_pdf_url.clone().into_iter().collect();
                let canonicalize_enabled = self.settings.lock().unwrap().canonicalize_on_promote;
                let mut promote_bytes: Option<Vec<u8>> = None;
                let mut promote_format = req.doc.format.clone();
                let mut promote_tier = tier_label.clone();

                let fmt_low = req.doc.format.trim().trim_start_matches('.').to_ascii_lowercase();
                let is_deterministic_reflowable = matches!(
                    fmt_low.as_str(),
                    "epub" | "fb2" | "fb2.zip" | "txt" | "md" | "markdown"
                );
                if canonicalize_enabled && is_deterministic_reflowable {
                    match canonical_ir::ingest_book_bytes(&bytes, &fmt_low, &req.doc.title) {
                        Ok(mut ingested) if !ingested.book.provenance.needs_vlm_ocr => {
                            ingested.book.work_cluster_id = req.doc.work_cluster_id.clone();
                            let finalized = ingested
                                .book
                                .finalize_edition_id()
                                .map_err(ReaderCoreError::from)
                                .and_then(|_| {
                                    canonical_ir::encode_rbook(&ingested.book)
                                        .map_err(ReaderCoreError::from)
                                });
                            match finalized {
                                Ok(rbk_bytes) => {
                                    if !ingested.assets.is_empty() {
                                        let pool_dir = self.data_dir.join("tier2_assets");
                                        if let Ok(mut pool) = GlobalAssetPool::open(&pool_dir) {
                                            if let Err(err) = pool.put_all(&ingested.assets) {
                                                warn!(error = %err, "failed to store Tier 2 assets during canonical promote");
                                            } else {
                                                let _ = pool.flush();
                                            }
                                        }
                                    }
                                    promote_bytes = Some(rbk_bytes);
                                    promote_format = "rbk".to_owned();
                                    promote_tier = format!("{tier_label}-rbk");
                                }
                                Err(err) => {
                                    warn!(error = %err, format = %fmt_low, "canonical .rbk encoding failed on promote; keeping original bytes");
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(error = %err, format = %fmt_low, "canonical ingestion failed on promote; keeping original bytes");
                        }
                    }
                }

                let final_bytes = promote_bytes.as_deref().unwrap_or(&bytes);
                let session = Arc::clone(&self.session.lock().unwrap());
                let (entry, _) = self.cache.lock().unwrap().store_and_promote(
                    final_bytes,
                    Some(req.doc.work_cluster_id.clone()),
                    req.doc.title.clone(),
                    req.doc.author.clone(),
                    promote_format,
                    req.doc.language.clone(),
                    req.doc.year,
                    promote_tier.clone(),
                    web_seeds,
                    &session,
                )?;
                self.refresh_wifi_sync_catalog();

                job.state = DownloadState::Completed;
                job.progress_percent = 100.0;
                job.source_tier = Some(promote_tier);
                job.target_sha256 = Some(entry.file_sha256.clone());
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
        let mut errors: Vec<String> = Vec::new();

        let container_record = parse_retrieval_record(&req.doc);
        let is_container_member = container_record
            .as_ref()
            .is_some_and(|r| r.container_type != ContainerType::LooseFile);

        // Tier 1: Direct Hot BitTorrent v2 swarm transfer when local .torrent file is available
        if let Some(ref tp) = req.hot_v2_torrent_path {
            if tp.is_file() {
                job.state = DownloadState::FetchingHot;
                job.progress_percent = 20.0;
                job.updated_at = now_unix_secs();
                self.record_job(job);

                match self.download_via_local_torrent(tp, req, &hot_peers, &job.job_id) {
                    Ok(bytes) => return Ok((bytes, "hot-v2".to_owned())),
                    Err(err) => {
                        warn!(%err, "local Hot v2 torrent transfer failed; trying fallbacks");
                        errors.push(format!("hot-v2-torrent: {err}"));
                    }
                }
            }
        }

        // Tier 2: Live BitTorrent v2 Magnet over Mainline DHT (standalone files only; container/.rpk
        // members proceed straight to 1-piece surgical slicing in Tier 3 so we never fetch a whole pack).
        if !is_container_member {
            if let Some(ref v2_hash) = req.doc.v2_infohash {
                let matching_v2_trackers = collect_matching_trackers(
                    &req.fallback_sources,
                    req.doc.retrieval_json.as_deref(),
                    Some(v2_hash),
                    None,
                );
                let is_nostr_v2 = req.fallback_sources.iter().any(|m| {
                    m.source_kind == "nostr" && m.v2_infohash.as_deref() == Some(v2_hash.as_str())
                });
                if let Some(magnet) =
                    build_v2_magnet_uri(v2_hash, req.doc.oa_pdf_url.as_deref(), &matching_v2_trackers)
                {
                    let has_fallback = req.doc.retrieval_json.is_some()
                        || req.doc.v1_infohash.is_some()
                        || req.doc.oa_pdf_url.is_some();
                    let timeout = if has_fallback {
                        Duration::from_secs(12)
                    } else {
                        Duration::from_secs(30)
                    };

                    job.state = DownloadState::FetchingMagnet;
                    job.progress_percent = 30.0;
                    job.updated_at = now_unix_secs();
                    self.record_job(job);

                    match self.download_via_magnet_uri(
                        &magnet,
                        &hot_peers,
                        req.doc.file_sha256.as_deref(),
                        &req.doc.format,
                        &format!("{}-v2", job.job_id),
                        timeout,
                    ) {
                        Ok(bytes) => {
                            let tier = if is_nostr_v2 {
                                "nostr-bt-promoted"
                            } else {
                                "hot-v2-magnet"
                            };
                            return Ok((bytes, tier.to_owned()));
                        }
                        Err(err) => {
                            warn!(%err, "Hot v2 magnet transfer failed; trying fallbacks");
                            errors.push(format!("hot-v2-magnet: {err}"));
                        }
                    }
                }
            }
        }

        // Tier 3: Surgical 1-piece container / `.rpk` solid-pack slice -> Hot v2 promotion
        // (supports local shard `.rpk`, live BEP 3 P2P wire slicing, and HTTP `Range:` static mirror slicing).
        if let Some(record) = container_record {
            job.state = DownloadState::SlicingCold;
            job.progress_percent = 45.0;
            job.updated_at = now_unix_secs();
            self.record_job(job);

            // 3a. Fast-path local shard `.rpk` slice when curator shard is already on disk.
            if let Ok(Some(bytes)) = self.try_slice_container_from_local_shard(&record) {
                return Ok((bytes, "rpk-local-slice".to_owned()));
            }

            // 3b. Live P2P BEP 3 wire slicing / libtorrent selective piece download via HybridArchiveClient.
            let should_try_p2p = !cold_peers.is_empty()
                || !hot_peers.is_empty()
                || req.cold_torrent_path.as_ref().is_some_and(|p| p.is_file())
                || (!self.loopback_mode && record.v1_infohash.is_some());
            if should_try_p2p {
                let cas_dir = self.slicer_cas_dir();
                let cfg = build_session_config(&self.settings.lock().unwrap(), self.loopback_mode);
                match HybridArchiveClient::new(&cas_dir, &cfg) {
                    Ok(client) => {
                        let mut fetch_req = FetchRequest::from_record(record.clone());
                        fetch_req.hot_peers = hot_peers.clone();
                        fetch_req.cold_peers = cold_peers.clone();
                        let mut codec_peers = hot_peers.clone();
                        for p in &cold_peers {
                            if !codec_peers.contains(p) {
                                codec_peers.push(*p);
                            }
                        }
                        fetch_req.pinned_codecs = self.collect_pinned_codec_hints(&codec_peers);
                        fetch_req.codec_http_fetcher = Some(Arc::new(self.make_codec_http_fetcher()));
                        if let Some(ref cp) = req.cold_torrent_path {
                            if cp.is_file() {
                                fetch_req.cold_torrent_bytes = Some(fs::read(cp)?);
                            }
                        }
                        if let Some(ref oa_url) = req.doc.oa_pdf_url {
                            fetch_req.web_seeds.push(oa_url.clone());
                        }
                        let has_static_rpk_mirror = record.container_type == ContainerType::RaivoPack
                            && (req.doc.oa_pdf_url.is_some()
                                || !self.collect_curator_mirror_roots(&[]).is_empty());
                        if has_static_rpk_mirror && cold_peers.is_empty() && hot_peers.is_empty() {
                            fetch_req.hot_timeout = Duration::from_secs(3);
                            fetch_req.cold_timeout = Duration::from_secs(4);
                        } else {
                            fetch_req.hot_timeout = Duration::from_secs(6);
                            fetch_req.cold_timeout = Duration::from_secs(12);
                        }

                        match client.fetch_or_promote(&fetch_req) {
                            Ok(fetched) => {
                                let bytes = fs::read(&fetched.saved_path)?;
                                let tier = match fetched.tier {
                                    FetchTier::LocalCache => "local-cache",
                                    FetchTier::HotSwarmV2 => "hot-v2",
                                    FetchTier::ColdSlicedAndPromoted => "cold-v1-promoted",
                                };
                                return Ok((bytes, tier.to_owned()));
                            }
                            Err(err) => {
                                warn!(%err, "Cold P2P surgical slice failed; trying HTTP Range mirror slice");
                                errors.push(format!("cold-p2p-slice: {err}"));
                            }
                        }
                    }
                    Err(err) => {
                        errors.push(format!("cold-v1-client: {err}"));
                    }
                }
            }

            // 3c. Zero-backend 1-piece HTTP `Range:` slice from static curator mirror / WebSeed
            // (GitHub Pages, Cloudflare R2, Tor Onion) with strict SHA-1 piece & SHA-256 codec/book verification.
            match self.slice_container_from_http_range(&record, req) {
                Ok(bytes) => return Ok((bytes, "rpk-http-range-promoted".to_owned())),
                Err(err) => {
                    warn!(%err, "HTTP Range 1-piece container slice failed; trying remaining fallbacks");
                    errors.push(format!("rpk-http-range: {err}"));
                }
            }
        }

        // Tier 4: Existing Legacy BitTorrent v1 Magnet over Mainline DHT (auto-promoted to Hot v2!)
        if !is_container_member {
            if let Some(ref v1_hash) = req.doc.v1_infohash {
                let matching_v1_trackers = collect_matching_trackers(
                    &req.fallback_sources,
                    req.doc.retrieval_json.as_deref(),
                    None,
                    Some(v1_hash),
                );
                let is_nostr_v1 = req.fallback_sources.iter().any(|m| {
                    m.source_kind == "nostr" && m.v1_infohash.as_deref() == Some(v1_hash.as_str())
                });
                if let Some(magnet) =
                    build_v1_magnet_uri(v1_hash, req.doc.oa_pdf_url.as_deref(), &matching_v1_trackers)
                {
                    let has_fallback = req.doc.oa_pdf_url.is_some();
                    let timeout = if has_fallback {
                        Duration::from_secs(15)
                    } else {
                        Duration::from_secs(30)
                    };

                    job.state = DownloadState::FetchingMagnet;
                    job.progress_percent = 55.0;
                    job.updated_at = now_unix_secs();
                    self.record_job(job);

                    let mut magnet_peers = cold_peers.clone();
                    magnet_peers.extend_from_slice(&hot_peers);
                    match self.download_via_magnet_uri(
                        &magnet,
                        &magnet_peers,
                        req.doc.file_sha256.as_deref(),
                        &req.doc.format,
                        &format!("{}-v1", job.job_id),
                        timeout,
                    ) {
                        Ok(bytes) => {
                            let tier = if is_nostr_v1 {
                                "nostr-bt-promoted"
                            } else {
                                "legacy-v1-magnet"
                            };
                            return Ok((bytes, tier.to_owned()));
                        }
                        Err(err) => {
                            warn!(%err, "Legacy v1 magnet transfer failed; trying fallbacks");
                            errors.push(format!("legacy-v1-magnet: {err}"));
                        }
                    }
                }
            }
        }

        // Tier 5: Direct Open-Access HTTPS / WebSeed / OPDS download
        // Automatically promoted to a standalone BitTorrent v2 Hot swarm on completion!
        if let Some(ref oa_url) = req.doc.oa_pdf_url {
            let trimmed = oa_url.trim();
            let is_rpk_container_url = trimmed
                .split('?')
                .next()
                .unwrap_or(trimmed)
                .to_ascii_lowercase()
                .ends_with(".rpk");
            if !trimmed.is_empty() && !is_rpk_container_url {
                job.state = DownloadState::FetchingOpenAccess;
                job.progress_percent = 65.0;
                job.updated_at = now_unix_secs();
                self.record_job(job);

                let matching_opds_id = req
                    .fallback_sources
                    .iter()
                    .find(|m| m.oa_pdf_url.as_deref().map(str::trim) == Some(trimmed))
                    .and_then(|m| m.opds_catalog_id.as_deref());
                let (u, p) = self.opds_credentials_for(matching_opds_id);

                match self.download_via_open_access_url_with_auth(
                    trimmed,
                    req.doc.file_sha256.as_deref(),
                    &req.doc.format,
                    u.as_deref(),
                    p.as_deref(),
                ) {
                    Ok(bytes) => {
                        let tier = if matching_opds_id.is_some() {
                            "opds-promoted"
                        } else {
                            "open-access-promoted"
                        };
                        return Ok((bytes, tier.to_owned()));
                    }
                    Err(err) => {
                        warn!(url = %trimmed, %err, "Open-access HTTPS download failed");
                        errors.push(format!("open-access: {err}"));
                    }
                }
            }
        }

        // Tier 6: Multi-Source Mirror Cascade (alternate curators, Nostr NIP-35 torrents & external OPDS 1.2/2.0 mirrors,
        // including 1-hop OPDS entry link resolution such as Project Gutenberg `/ebooks/<id>.opds`).
        let mut all_peers = hot_peers;
        all_peers.extend(cold_peers);
        for (idx, mirror) in req.fallback_sources.iter().enumerate() {
            let expected_fmt = if mirror.format.trim().is_empty() {
                req.doc.format.as_str()
            } else {
                mirror.format.as_str()
            };
            let expected_sha = mirror
                .file_sha256
                .as_deref()
                .or(req.doc.file_sha256.as_deref());

            // 6a. Alternate BitTorrent v2 magnet
            if let Some(ref v2h) = mirror.v2_infohash {
                if req.doc.v2_infohash.as_deref() != Some(v2h.as_str()) {
                    if let Some(magnet) =
                        build_v2_magnet_uri(v2h, mirror.oa_pdf_url.as_deref(), &mirror.trackers)
                    {
                        job.state = DownloadState::FetchingMagnet;
                        job.progress_percent = 70.0;
                        job.updated_at = now_unix_secs();
                        self.record_job(job);
                        match self.download_via_magnet_uri(
                            &magnet,
                            &all_peers,
                            expected_sha,
                            expected_fmt,
                            &format!("{}-fb-v2-{idx}", job.job_id),
                            Duration::from_secs(12),
                        ) {
                            Ok(bytes) => {
                                let tier = if mirror.source_kind == "nostr" {
                                    "nostr-bt-promoted"
                                } else {
                                    "hot-v2-magnet"
                                };
                                return Ok((bytes, tier.to_owned()));
                            }
                            Err(err) => errors.push(format!("mirror({})-v2: {err}", mirror.source_label)),
                        }
                    }
                }
            }

            // 6b. Alternate Legacy BitTorrent v1 magnet
            if let Some(ref v1h) = mirror.v1_infohash {
                if req.doc.v1_infohash.as_deref() != Some(v1h.as_str()) {
                    if let Some(magnet) =
                        build_v1_magnet_uri(v1h, mirror.oa_pdf_url.as_deref(), &mirror.trackers)
                    {
                        job.state = DownloadState::FetchingMagnet;
                        job.progress_percent = 74.0;
                        job.updated_at = now_unix_secs();
                        self.record_job(job);
                        match self.download_via_magnet_uri(
                            &magnet,
                            &all_peers,
                            expected_sha,
                            expected_fmt,
                            &format!("{}-fb-v1-{idx}", job.job_id),
                            Duration::from_secs(12),
                        ) {
                            Ok(bytes) => {
                                let tier = if mirror.source_kind == "nostr" {
                                    "nostr-bt-promoted"
                                } else {
                                    "legacy-v1-magnet"
                                };
                                return Ok((bytes, tier.to_owned()));
                            }
                            Err(err) => errors.push(format!("mirror({})-v1: {err}", mirror.source_label)),
                        }
                    }
                }
            }

            let (auth_user, auth_pass) =
                self.opds_credentials_for(mirror.opds_catalog_id.as_deref());

            // 6c. Alternate direct open-access / OPDS acquisition URL
            if let Some(ref alt_url) = mirror.oa_pdf_url {
                let trimmed = alt_url.trim();
                if !trimmed.is_empty() && req.doc.oa_pdf_url.as_deref().map(str::trim) != Some(trimmed) {
                    job.state = DownloadState::FetchingOpenAccess;
                    job.progress_percent = 78.0;
                    job.updated_at = now_unix_secs();
                    self.record_job(job);
                    match self.download_via_open_access_url_with_auth(
                        trimmed,
                        expected_sha,
                        expected_fmt,
                        auth_user.as_deref(),
                        auth_pass.as_deref(),
                    ) {
                        Ok(bytes) => {
                            let tier = if mirror.source_kind == "opds" {
                                "opds-promoted"
                            } else {
                                "open-access-promoted"
                            };
                            return Ok((bytes, tier.to_owned()));
                        }
                        Err(err) => errors.push(format!("mirror({})-url: {err}", mirror.source_label)),
                    }
                }
            }

            // 6d. 1-hop OPDS entry acquisition resolution (e.g. Gutenberg `/ebooks/84.opds`)
            if let Some(ref entry_url) = mirror.opds_entry_url {
                let trimmed_entry = entry_url.trim();
                if !trimmed_entry.is_empty() {
                    job.state = DownloadState::FetchingOpenAccess;
                    job.progress_percent = 80.0;
                    job.updated_at = now_unix_secs();
                    self.record_job(job);
                    match self.resolve_http_proxy_policy().and_then(|proxy| {
                        resolve_opds_acquisition_url(
                            trimmed_entry,
                            expected_fmt,
                            auth_user.as_deref(),
                            auth_pass.as_deref(),
                            proxy.as_deref(),
                            Duration::from_secs(12),
                        )
                    }) {
                        Ok((resolved_url, resolved_fmt)) => {
                            match self.download_via_open_access_url_with_auth(
                                &resolved_url,
                                expected_sha,
                                &resolved_fmt,
                                auth_user.as_deref(),
                                auth_pass.as_deref(),
                            ) {
                                Ok(bytes) => return Ok((bytes, "opds-promoted".to_owned())),
                                Err(err) => {
                                    errors.push(format!("mirror({})-opds-dl: {err}", mirror.source_label))
                                }
                            }
                        }
                        Err(err) => {
                            errors.push(format!("mirror({})-opds-resolve: {err}", mirror.source_label))
                        }
                    }
                }
            }
        }

        let detail = if errors.is_empty() {
            "no hot v2 torrent, magnet infohash, cold container slice, open-access URL, or cached copy available for this work".to_owned()
        } else {
            format!("all download tiers failed ({})", errors.join("; "))
        };
        Err(ReaderCoreError::DownloadFailed(detail))
    }

    fn opds_credentials_for(&self, catalog_id: Option<&str>) -> (Option<String>, Option<String>) {
        let Some(cid) = catalog_id else {
            return (None, None);
        };
        let store = self.opds_catalogs.lock().unwrap();
        match store.find(cid) {
            Some(c) => (c.username.clone(), c.password.clone()),
            None => (None, None),
        }
    }

    fn download_via_local_torrent(
        &self,
        tp: &Path,
        req: &DownloadRequest,
        hot_peers: &[SocketAddr],
        job_id: &str,
    ) -> Result<Vec<u8>, ReaderCoreError> {
        let tbytes = fs::read(tp)?;
        let dl_tmp = self.data_dir.join("tmp_downloads").join(job_id);
        fs::create_dir_all(&dl_tmp)?;
        let session = Arc::clone(&self.session.lock().unwrap());
        let hid = session.add_torrent_bytes(&tbytes, &dl_tmp, false, false, false)?;
        if let Some(ref oa_url) = req.doc.oa_pdf_url {
            let _ = session.add_url_seed(hid, oa_url);
        }
        for peer in hot_peers {
            let _ = session.connect_peer(hid, &peer.ip().to_string(), peer.port());
        }
        let wait_res = session.wait_for_seeding(hid, Duration::from_secs(15));
        let _ = session.remove_torrent(hid, false);
        if let Err(err) = wait_res {
            let _ = fs::remove_dir_all(&dl_tmp);
            return Err(err.into());
        }
        let downloaded = find_best_downloaded_file(
            &dl_tmp,
            req.doc.file_sha256.as_deref(),
            &req.doc.format,
        );
        let bytes = match downloaded.and_then(|p| fs::read(&p).map_err(Into::into)) {
            Ok(b) => b,
            Err(err) => {
                let _ = fs::remove_dir_all(&dl_tmp);
                return Err(err);
            }
        };
        let _ = fs::remove_dir_all(&dl_tmp);
        verify_optional_sha256(&bytes, req.doc.file_sha256.as_deref())?;
        Ok(bytes)
    }

    fn download_via_magnet_uri(
        &self,
        magnet_uri: &str,
        peers: &[SocketAddr],
        expected_sha256: Option<&str>,
        expected_format: &str,
        sub_job_id: &str,
        timeout: Duration,
    ) -> Result<Vec<u8>, ReaderCoreError> {
        let dl_tmp = self.data_dir.join("tmp_downloads").join(sub_job_id);
        fs::create_dir_all(&dl_tmp)?;
        let session = Arc::clone(&self.session.lock().unwrap());
        let hid = session.add_magnet_uri(magnet_uri, &dl_tmp, false, false)?;
        for peer in peers {
            let _ = session.connect_peer(hid, &peer.ip().to_string(), peer.port());
        }
        let wait_res = session.wait_for_seeding(hid, timeout);
        let _ = session.remove_torrent(hid, false);
        if let Err(err) = wait_res {
            let _ = fs::remove_dir_all(&dl_tmp);
            return Err(err.into());
        }

        let downloaded = find_best_downloaded_file(&dl_tmp, expected_sha256, expected_format);
        let bytes = match downloaded.and_then(|p| fs::read(&p).map_err(Into::into)) {
            Ok(b) => b,
            Err(err) => {
                let _ = fs::remove_dir_all(&dl_tmp);
                return Err(err);
            }
        };
        let _ = fs::remove_dir_all(&dl_tmp);
        verify_optional_sha256(&bytes, expected_sha256)?;
        Ok(bytes)
    }

    fn download_via_open_access_url_with_auth(
        &self,
        url: &str,
        expected_sha256: Option<&str>,
        expected_format: &str,
        username: Option<&str>,
        password: Option<&str>,
    ) -> Result<Vec<u8>, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let auth = username
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|u| (u, password.filter(|s| !s.is_empty())));
        let bytes = fetch_url_bytes_with_auth(
            url,
            socks5_proxy.as_deref(),
            Duration::from_secs(45),
            MAX_OPEN_ACCESS_BOOK_BYTES,
            Some("*/*"),
            auth,
        )?;
        if bytes.is_empty() {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "open-access URL '{url}' returned an empty response"
            )));
        }
        verify_optional_sha256(&bytes, expected_sha256)?;
        validate_book_magic_header(&bytes, expected_format, url)?;
        Ok(bytes)
    }

    /// Imports a local book file (`.rbk`, `.rbook`, `.epub`, `.pdf`, `.fb2`, `.fb2.zip`, `.cbz`,
    /// `.cbr`, `.djvu`, `.mobi`, `.azw3`, `.txt`) directly into the rolling cache & Hot v2 seeder.
    pub fn import_local_book(
        &self,
        source_path: &Path,
        title: Option<String>,
        author: Option<String>,
        language: Option<String>,
        year: Option<i64>,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        let bytes = fs::read(source_path)?;
        let mut ext = normalize_format_hint("", source_path);
        if is_rbk_bytes(&bytes) {
            ext = "rbk".to_owned();
        }

        let (resolved_title, resolved_author, resolved_lang, resolved_year, work_cluster_id) =
            if ext == "rbk" {
                match canonical_ir::decode_rbook(&bytes) {
                    Ok(book) => {
                        let book_author = if book.metadata.authors.is_empty() {
                            None
                        } else {
                            Some(book.metadata.authors.join(", "))
                        };
                        let wcid = if book.work_cluster_id.trim().is_empty() {
                            None
                        } else {
                            Some(book.work_cluster_id)
                        };
                        (
                            title.unwrap_or(book.metadata.title),
                            author.or(book_author),
                            language.or(book.metadata.language),
                            year.or(book.metadata.year),
                            wcid,
                        )
                    }
                    Err(_) => (
                        title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                        author,
                        language,
                        year,
                        None,
                    ),
                }
            } else if ext == "epub" {
                match crate::epub::parse_epub_bytes(&bytes) {
                    Ok(parsed) => (
                        title.unwrap_or(parsed.title),
                        author.or(parsed.author),
                        language.or(parsed.language),
                        year,
                        None,
                    ),
                    Err(_) => (
                        title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                        author,
                        language,
                        year,
                        None,
                    ),
                }
            } else if ext == "fb2" {
                match parse_fb2_bytes(&bytes) {
                    Ok(parsed) => (
                        title.unwrap_or(parsed.title),
                        author.or(parsed.author),
                        language.or(parsed.language),
                        year,
                        None,
                    ),
                    Err(_) => (
                        title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                        author,
                        language,
                        year,
                        None,
                    ),
                }
            } else {
                (
                    title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                    author,
                    language,
                    year,
                    None,
                )
            };

        let session = Arc::clone(&self.session.lock().unwrap());
        let (entry, _) = self.cache.lock().unwrap().store_and_promote(
            &bytes,
            work_cluster_id,
            resolved_title,
            resolved_author,
            ext,
            resolved_lang,
            resolved_year,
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

    /// Opens a locally cached reflowable book (`.rbk`, `.epub`, `.fb2`, `.fb2.zip`, `.txt`, `.md`)
    /// in the built-in native chapter reader, automatically resolving local Tier 2 assets.
    pub fn open_readable_book(&self, file_sha256: &str) -> Result<ParsedEpubBook, ReaderCoreError> {
        let entry = self.cache.lock().unwrap().touch(file_sha256)?;
        let tier2_dir = self.tier2_assets_dir();
        parse_readable_book_file_with_assets(
            &entry.file_path,
            &entry.format,
            &entry.title,
            &[tier2_dir.as_path()],
        )
    }

    /// Backward-compatible alias for [`Self::open_readable_book`].
    pub fn open_epub_book(&self, file_sha256: &str) -> Result<ParsedEpubBook, ReaderCoreError> {
        self.open_readable_book(file_sha256)
    }

    /// Synthesizes and writes a spec-compliant **EPUB 3.3** file on the fly from a locally cached
    /// `.rbk` (or reflowable) book, embedding any resolved Tier 2 cover/figure assets.
    pub fn export_book_as_epub3(
        &self,
        file_sha256: &str,
        output_path: Option<&Path>,
    ) -> Result<ExportedBookFile, ReaderCoreError> {
        let entry = self.cache.lock().unwrap().touch(file_sha256)?;
        let bytes = fs::read(&entry.file_path)?;
        let tier2_dir = self.tier2_assets_dir();
        let adjacent = discover_adjacent_asset_pools(&entry.file_path);
        let mut pools: Vec<&Path> = vec![tier2_dir.as_path()];
        for adj in &adjacent {
            if !pools.contains(&adj.as_path()) {
                pools.push(adj.as_path());
            }
        }
        let (title, epub_bytes) =
            render_book_bytes_to_epub3(&bytes, &entry.format, &entry.title, &pools)?;
        let dest = output_path.map(Path::to_path_buf).unwrap_or_else(|| {
            self.exports_dir()
                .join(format!("{}.epub", sanitize_export_stem(&title)))
        });
        write_exported_book(&dest, "epub", &title, &epub_bytes)
    }

    /// Synthesizes and writes a self-contained, zero-JS **HTML5** document on the fly from a
    /// locally cached `.rbk` (or reflowable) book, with Tier 2 assets inlined as `data:` URIs.
    pub fn export_book_as_html(
        &self,
        file_sha256: &str,
        output_path: Option<&Path>,
    ) -> Result<ExportedBookFile, ReaderCoreError> {
        let entry = self.cache.lock().unwrap().touch(file_sha256)?;
        let bytes = fs::read(&entry.file_path)?;
        let tier2_dir = self.tier2_assets_dir();
        let adjacent = discover_adjacent_asset_pools(&entry.file_path);
        let mut pools: Vec<&Path> = vec![tier2_dir.as_path()];
        for adj in &adjacent {
            if !pools.contains(&adj.as_path()) {
                pools.push(adj.as_path());
            }
        }
        let (title, html) =
            render_book_bytes_to_html(&bytes, &entry.format, &entry.title, &pools)?;
        let dest = output_path.map(Path::to_path_buf).unwrap_or_else(|| {
            self.exports_dir()
                .join(format!("{}.html", sanitize_export_stem(&title)))
        });
        write_exported_book(&dest, "html", &title, html.as_bytes())
    }

    /// Performs an $O(1)$ tail scan of a local `.rpk` piece-aligned seekable solid pack and
    /// reports every indexed book, compression stage (`ZstdDict` / `NeuralAns`), and codec status.
    pub fn inspect_local_rpk(&self, rpk_path: &Path) -> Result<RpkPackOverview, ReaderCoreError> {
        let codecs_dir = self.codecs_dir();
        let cas_dir = self.slicer_cas_dir();
        inspect_rpk_pack(rpk_path, &[codecs_dir.as_path()], Some(cas_dir.as_path()))
    }

    /// Opens a single book straight out of a local `.rpk` pack into the built-in native reader
    /// in one frame seek (handling `FullRbk`, `EditionDelta`, Stage A `ZstdDict`, and Stage B `NeuralAns`),
    /// automatically fetching any missing pinned codec artifact from subscribed curators first.
    pub fn open_book_from_rpk(
        &self,
        rpk_path: &Path,
        edition_id_or_index: &str,
    ) -> Result<ParsedEpubBook, ReaderCoreError> {
        self.maybe_auto_fetch_codec_for_rpk(rpk_path);
        let codecs_dir = self.codecs_dir();
        let cas_dir = self.slicer_cas_dir();
        let tier2_dir = self.tier2_assets_dir();
        open_rpk_book_parsed(
            rpk_path,
            edition_id_or_index,
            &[codecs_dir.as_path()],
            Some(cas_dir.as_path()),
            &[tier2_dir.as_path()],
        )
    }

    /// Exports a single book directly from a local `.rpk` pack as `"epub"` (EPUB 3.3), `"html"`
    /// (standalone HTML5), or `"rbk"` (verified canonical `.rbk`), auto-fetching any missing pinned codec.
    pub fn export_book_from_rpk(
        &self,
        rpk_path: &Path,
        edition_id_or_index: &str,
        format: &str,
        output_path: Option<&Path>,
    ) -> Result<ExportedBookFile, ReaderCoreError> {
        self.maybe_auto_fetch_codec_for_rpk(rpk_path);
        let codecs_dir = self.codecs_dir();
        let cas_dir = self.slicer_cas_dir();
        let (rbk_bytes, book) = extract_rbk_from_rpk(
            rpk_path,
            edition_id_or_index,
            &[codecs_dir.as_path()],
            Some(cas_dir.as_path()),
        )?;

        let tier2_dir = self.tier2_assets_dir();
        let adjacent = discover_adjacent_asset_pools(rpk_path);
        let mut pools: Vec<&Path> = vec![tier2_dir.as_path()];
        for adj in &adjacent {
            if !pools.contains(&adj.as_path()) {
                pools.push(adj.as_path());
            }
        }

        let clean_fmt = format.trim().trim_start_matches('.').to_ascii_lowercase();
        let (ext, payload) = match clean_fmt.as_str() {
            "epub" | "epub3" => {
                let (_, epub) = render_rbk_bytes_to_epub3(&rbk_bytes, &pools)?;
                ("epub", epub)
            }
            "html" | "htm" => {
                let (_, html) = render_rbk_bytes_to_html(&rbk_bytes, &pools)?;
                ("html", html.into_bytes())
            }
            "rbk" | "rbook" => ("rbk", rbk_bytes),
            other => {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "unsupported export format '{other}'; expected 'epub', 'html', or 'rbk'"
                )));
            }
        };

        let dest = output_path.map(Path::to_path_buf).unwrap_or_else(|| {
            self.exports_dir()
                .join(format!("{}.{ext}", sanitize_export_stem(&book.metadata.title)))
        });
        write_exported_book(&dest, ext, &book.metadata.title, &payload)
    }

    /// Extracts a verified canonical `.rbk` book from a local `.rpk` pack in one frame seek and
    /// stores + promotes it into the user's rolling local library, Hot BT v2 seeder, and Wi-Fi Sync shelf.
    pub fn import_book_from_rpk(
        &self,
        rpk_path: &Path,
        edition_id_or_index: &str,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        self.maybe_auto_fetch_codec_for_rpk(rpk_path);
        let codecs_dir = self.codecs_dir();
        let cas_dir = self.slicer_cas_dir();
        let (rbk_bytes, book) = extract_rbk_from_rpk(
            rpk_path,
            edition_id_or_index,
            &[codecs_dir.as_path()],
            Some(cas_dir.as_path()),
        )?;

        let author = if book.metadata.authors.is_empty() {
            None
        } else {
            Some(book.metadata.authors.join(", "))
        };
        let wcid = if book.work_cluster_id.trim().is_empty() {
            None
        } else {
            Some(book.work_cluster_id)
        };

        let session = Arc::clone(&self.session.lock().unwrap());
        let (entry, _) = self.cache.lock().unwrap().store_and_promote(
            &rbk_bytes,
            wcid,
            book.metadata.title,
            author,
            "rbk".to_owned(),
            book.metadata.language,
            book.metadata.year,
            "rpk-extracted".to_owned(),
            vec![],
            &session,
        )?;
        self.refresh_wifi_sync_catalog();
        Ok(entry)
    }

    /// Installs and SHA-256-verifies a Stage A (`.zdict`) or Stage B (`.rnlm`) codec artifact into
    /// the engine's CAS cache (`slicer_cas`) for both P2P wire slicing and local `.rpk` opening.
    pub fn install_codec_artifact(
        &self,
        source_path: &Path,
        expected_sha256: Option<&str>,
    ) -> Result<InstalledCodecInfo, ReaderCoreError> {
        install_codec_artifact_into_cas(source_path, expected_sha256, &self.slicer_cas_dir())
    }

    /// Lists all locally cached & verified Stage A (`ZstdDict`) and Stage B (`NeuralAns`) codecs,
    /// enriching content-addressed SHA-256 filenames with human-readable `codec_id`s from
    /// subscribed curators' signed manifests when available.
    pub fn list_installed_codecs(&self) -> Vec<InstalledCodecInfo> {
        let codecs_dir = self.codecs_dir();
        let mut installed =
            list_installed_codecs_in_dirs(&self.slicer_cas_dir(), &[codecs_dir.as_path()]);
        let hints = self.collect_pinned_codec_hints(&[]);
        for info in &mut installed {
            if info.codec_id.eq_ignore_ascii_case(&info.artifact_sha256) {
                if let Some(pin) = hints
                    .iter()
                    .find(|h| h.artifact_sha256.eq_ignore_ascii_case(&info.artifact_sha256))
                {
                    info.codec_id = pin.codec_id.clone();
                }
            }
        }
        installed
    }

    /// Ensures the Stage A (`.zdict`) or Stage B (`.rnlm`) codec artifact matching `artifact_sha256`
    /// is installed and cryptographically verified in `slicer_cas`, auto-fetching on demand from
    /// subscribed curators' signed `CodecArtifactPin`s over **BitTorrent v2 (`bt2_infohash`)** and/or
    /// verified **HTTP(S)/Tor `mirror_urls`**.
    pub fn ensure_pinned_codec(
        &self,
        artifact_sha256: &str,
        peers: &[String],
    ) -> Result<InstalledCodecInfo, ReaderCoreError> {
        let norm_sha = normalize_sha256_hex(artifact_sha256, "artifact_sha256")?;
        if let Some(existing) = self
            .list_installed_codecs()
            .into_iter()
            .find(|c| c.artifact_sha256.eq_ignore_ascii_case(&norm_sha))
        {
            return Ok(existing);
        }

        let parsed_peers: Vec<SocketAddr> = peers.iter().filter_map(|s| s.parse().ok()).collect();
        let hints = self.collect_pinned_codec_hints(&parsed_peers);
        let Some(hint) = hints
            .into_iter()
            .find(|h| h.artifact_sha256.eq_ignore_ascii_case(&norm_sha))
        else {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "no subscribed curator pins codec artifact '{norm_sha}'; subscribe to the shard's curator or install the .zdict/.rnlm file manually"
            )));
        };

        let cfg = build_session_config(&self.settings.lock().unwrap(), self.loopback_mode);
        let client = HybridArchiveClient::new(self.slicer_cas_dir(), &cfg)?;
        let fetcher = self.make_codec_http_fetcher();
        let (cached_path, _, _) = client.fetch_and_cache_pinned_codec(
            &hint,
            &parsed_peers,
            Some(&fetcher),
            Duration::from_secs(30),
        )?;
        let byte_len = fs::metadata(&cached_path)
            .map(|m| m.len())
            .unwrap_or(hint.byte_len);
        Ok(InstalledCodecInfo {
            codec_id: hint.codec_id,
            codec: if hint.is_neural {
                "neural_ans".to_owned()
            } else {
                "zstd_dict".to_owned()
            },
            artifact_sha256: norm_sha,
            byte_len,
            cached_path,
        })
    }

    /// Downloads and strictly SHA-256-verifies any Stage A (`ZstdDict`) or Stage B (`NeuralAns`)
    /// codec artifacts pinned inside subscribed curators' verified `RootManifestPayload`s via
    /// **BitTorrent v2 (`bt2_infohash`)** and/or declared HTTP(S)/Tor `mirror_urls`, caching them
    /// into `slicer_cas`.
    pub fn sync_pinned_codecs(&self) -> Result<Vec<InstalledCodecInfo>, ReaderCoreError> {
        self.sync_pinned_codecs_with_peers(&[])
    }

    /// Same as [`Self::sync_pinned_codecs`], optionally supplying direct BitTorrent v2 peer endpoints.
    pub fn sync_pinned_codecs_with_peers(
        &self,
        peers: &[String],
    ) -> Result<Vec<InstalledCodecInfo>, ReaderCoreError> {
        let parsed_peers: Vec<SocketAddr> = peers.iter().filter_map(|s| s.parse().ok()).collect();
        let hints = self.collect_pinned_codec_hints(&parsed_peers);
        if hints.is_empty() {
            return Ok(Vec::new());
        }

        let cas = bt_slicer::CasStore::open(self.slicer_cas_dir())?;
        let fetcher = self.make_codec_http_fetcher();
        let mut client_opt: Option<HybridArchiveClient> = None;
        let mut synced = Vec::new();

        for hint in hints {
            let codec_label = if hint.is_neural {
                "neural_ans"
            } else {
                "zstd_dict"
            };
            let already_cached = if hint.is_neural {
                cas.get_neural_model_by_sha256(&hint.artifact_sha256)
                    .ok()
                    .flatten()
                    .is_some()
            } else {
                cas.get_rpk_dict_by_sha256(&hint.artifact_sha256)
                    .ok()
                    .flatten()
                    .is_some()
            };
            if already_cached {
                let path = if hint.is_neural {
                    cas.neural_model_sha256_path(&hint.artifact_sha256)?
                } else {
                    cas.rpk_dict_sha256_path(&hint.artifact_sha256)?
                };
                let byte_len = fs::metadata(&path).map(|m| m.len()).unwrap_or(hint.byte_len);
                synced.push(InstalledCodecInfo {
                    codec_id: hint.codec_id,
                    codec: codec_label.to_owned(),
                    artifact_sha256: hint.artifact_sha256,
                    byte_len,
                    cached_path: path,
                });
                continue;
            }

            if client_opt.is_none() {
                let cfg = build_session_config(&self.settings.lock().unwrap(), self.loopback_mode);
                client_opt = Some(HybridArchiveClient::new(self.slicer_cas_dir(), &cfg)?);
            }
            if let Some(ref client) = client_opt {
                match client.fetch_and_cache_pinned_codec(
                    &hint,
                    &parsed_peers,
                    Some(&fetcher),
                    Duration::from_secs(45),
                ) {
                    Ok((cached_path, _, _)) => {
                        let byte_len = fs::metadata(&cached_path)
                            .map(|m| m.len())
                            .unwrap_or(hint.byte_len);
                        synced.push(InstalledCodecInfo {
                            codec_id: hint.codec_id,
                            codec: codec_label.to_owned(),
                            artifact_sha256: hint.artifact_sha256,
                            byte_len,
                            cached_path,
                        });
                    }
                    Err(err) => {
                        warn!(
                            codec_id = %hint.codec_id,
                            sha256 = %hint.artifact_sha256,
                            %err,
                            "failed syncing pinned codec artifact via BT v2 and mirrors"
                        );
                    }
                }
            }
        }
        Ok(synced)
    }

    fn maybe_auto_fetch_codec_for_rpk(&self, rpk_path: &Path) {
        if let Ok(overview) = self.inspect_local_rpk(rpk_path) {
            if overview.external_codec_required && !overview.external_codec_installed {
                if let Some(ref sha) = overview.dict_sha256 {
                    if let Err(err) = self.ensure_pinned_codec(sha, &[]) {
                        warn!(
                            rpk = %rpk_path.display(),
                            codec_sha256 = %sha,
                            %err,
                            "could not auto-fetch missing pinned codec for local .rpk"
                        );
                    }
                }
            }
        }
    }

    /// Slices a single book directly from a locally stored curator `.rpk`/container file when
    /// one of the user's subscribed curators has a matching local shard on disk.
    fn try_slice_container_from_local_shard(
        &self,
        record: &ContainerOffsetRecord,
    ) -> Result<Option<Vec<u8>>, ReaderCoreError> {
        let pack_names = collect_container_rel_names(record);
        if pack_names.is_empty() {
            return Ok(None);
        }
        let subs = self.subscriptions.lock().unwrap().subscriptions.clone();
        let mut candidate_paths: Vec<PathBuf> = Vec::new();
        for sub in subs.into_iter().filter(|s| s.enabled) {
            if let Some(ref shard_dir) = sub.local_shard_dir {
                for pack_name in &pack_names {
                    for p in [
                        shard_dir.join("packs").join(pack_name),
                        shard_dir.join(pack_name),
                    ] {
                        if p.is_file() && !candidate_paths.contains(&p) {
                            candidate_paths.push(p);
                        }
                    }
                }
            }
        }
        if candidate_paths.is_empty() {
            return Ok(None);
        }

        let piece_len = u64::from(record.piece_length);
        if piece_len == 0 || record.end_piece < record.start_piece {
            return Ok(None);
        }
        let start_byte = u64::from(record.start_piece).saturating_mul(piece_len);
        let end_excl = u64::from(record.end_piece)
            .saturating_add(1)
            .saturating_mul(piece_len);

        for path in candidate_paths {
            let Ok(mut f) = fs::File::open(&path) else {
                continue;
            };
            let Ok(meta) = f.metadata() else { continue };
            let file_len = meta.len();
            if start_byte >= file_len {
                continue;
            }
            let clamped_end = end_excl.min(file_len);
            let want_len = (clamped_end - start_byte) as usize;
            if want_len == 0 || want_len > 64 * 1024 * 1024 {
                continue;
            }
            if f.seek(SeekFrom::Start(start_byte)).is_err() {
                continue;
            }
            let mut piece_bytes = vec![0u8; want_len];
            if f.read_exact(&mut piece_bytes).is_err() {
                continue;
            }
            // Optional inline Piece 0 fallback reader closure
            let p0_path = path.clone();
            let piece0_loader = move || -> Option<Vec<u8>> {
                let mut pf = fs::File::open(&p0_path).ok()?;
                let p0_len = (piece_len.min(file_len)) as usize;
                let mut buf = vec![0u8; p0_len];
                pf.read_exact(&mut buf).ok()?;
                Some(buf)
            };
            if let Ok(bytes) =
                self.extract_verified_container_from_pieces(record, &piece_bytes, &piece0_loader)
            {
                return Ok(Some(bytes));
            }
        }
        Ok(None)
    }

    /// Performs a surgical 1–2 piece HTTP `Range:` slice against static curator mirrors
    /// (GitHub Pages, Cloudflare R2, S3, Tor Onion), strictly verifying SHA-1 piece digests,
    /// auto-fetching pinned Stage A/B codecs (`root_manifest.json`), and verifying final SHA-256.
    fn slice_container_from_http_range(
        &self,
        record: &ContainerOffsetRecord,
        req: &DownloadRequest,
    ) -> Result<Vec<u8>, ReaderCoreError> {
        let piece_len = u64::from(record.piece_length);
        if piece_len == 0 || record.end_piece < record.start_piece {
            return Err(ReaderCoreError::InvalidRequest(
                "invalid container piece span for HTTP Range slice".into(),
            ));
        }
        let start_byte = u64::from(record.start_piece).saturating_mul(piece_len);
        let raw_end_excl = u64::from(record.end_piece)
            .saturating_add(1)
            .saturating_mul(piece_len);
        let clamped_end_excl = if record.torrent_total_length > 0 {
            raw_end_excl.min(record.torrent_total_length)
        } else {
            raw_end_excl
        };
        if clamped_end_excl <= start_byte {
            return Err(ReaderCoreError::InvalidRequest(
                "empty HTTP Range span for container slice".into(),
            ));
        }
        let range_end_incl = clamped_end_excl - 1;
        let max_slice_bytes = ((clamped_end_excl - start_byte) as usize)
            .saturating_add(4096)
            .min(64 * 1024 * 1024);

        let socks5_proxy = self.resolve_http_proxy_policy()?;

        let mut candidate_urls: Vec<String> = Vec::new();
        if let Some(ref oa_url) = req.doc.oa_pdf_url {
            let clean = oa_url.trim();
            if (clean.starts_with("http://") || clean.starts_with("https://"))
                && !candidate_urls.iter().any(|u| u == clean)
            {
                candidate_urls.push(clean.to_owned());
            }
        }
        let pack_names = collect_container_rel_names(record);
        if !pack_names.is_empty() {
            let mirror_roots = self.collect_curator_mirror_roots(&[]);
            for root in &mirror_roots {
                let base = root.trim_end_matches('/');
                for pack_name in &pack_names {
                    for rel in [format!("packs/{pack_name}"), pack_name.clone()] {
                        let cand = format!("{base}/{rel}");
                        if !candidate_urls.iter().any(|u| u == &cand) {
                            candidate_urls.push(cand);
                        }
                    }
                }
            }
        }
        if candidate_urls.is_empty() {
            return Err(ReaderCoreError::DownloadFailed(
                "no static HTTP/Tor mirror URL available for container Range slice".into(),
            ));
        }

        let mut last_err = String::new();
        for url in candidate_urls {
            match fetch_url_range_bytes(
                &url,
                start_byte,
                range_end_incl,
                socks5_proxy.as_deref(),
                Duration::from_secs(20),
                max_slice_bytes,
            ) {
                Ok(piece_bytes) => {
                    let p0_url = url.clone();
                    let p0_proxy = socks5_proxy.clone();
                    let p0_end = if record.torrent_total_length > 0 {
                        piece_len.min(record.torrent_total_length).saturating_sub(1)
                    } else {
                        piece_len.saturating_sub(1)
                    };
                    let piece0_loader = move || -> Option<Vec<u8>> {
                        fetch_url_range_bytes(
                            &p0_url,
                            0,
                            p0_end,
                            p0_proxy.as_deref(),
                            Duration::from_secs(15),
                            (piece_len as usize).saturating_add(4096),
                        )
                        .ok()
                    };
                    match self.extract_verified_container_from_pieces(
                        record,
                        &piece_bytes,
                        &piece0_loader,
                    ) {
                        Ok(book_bytes) => {
                            info!(
                                url = %url,
                                start_piece = record.start_piece,
                                end_piece = record.end_piece,
                                range_bytes = piece_bytes.len(),
                                extracted_bytes = book_bytes.len(),
                                "sliced canonical book via 1-piece HTTP Range from static .rpk mirror"
                            );
                            return Ok(book_bytes);
                        }
                        Err(err) => {
                            warn!(url = %url, %err, "rejected invalid HTTP Range slice");
                            last_err = format!("{url}: {err}");
                        }
                    }
                }
                Err(err) => {
                    last_err = format!("{url}: {err}");
                }
            }
        }

        Err(ReaderCoreError::DownloadFailed(format!(
            "HTTP Range container slice failed ({last_err})"
        )))
    }

    fn extract_verified_container_from_pieces<F>(
        &self,
        record: &ContainerOffsetRecord,
        combined_pieces: &[u8],
        piece0_loader: &F,
    ) -> Result<Vec<u8>, ReaderCoreError>
    where
        F: Fn() -> Option<Vec<u8>>,
    {
        let piece_len = record.piece_length as usize;
        if piece_len == 0 {
            return Err(ReaderCoreError::InvalidRequest("zero piece_length".into()));
        }

        // Strict per-piece SHA-1 verification against the signed catalog record.
        if !record.piece_sha1_list.is_empty() {
            for (idx, expected_sha1) in record.piece_sha1_list.iter().enumerate() {
                let start = idx * piece_len;
                let end = ((idx + 1) * piece_len).min(combined_pieces.len());
                if start >= combined_pieces.len() {
                    return Err(ReaderCoreError::DownloadFailed(format!(
                        "short piece buffer: missing piece index {} (got {} bytes)",
                        record.start_piece as usize + idx,
                        combined_pieces.len()
                    )));
                }
                let actual: [u8; 20] = Sha1::digest(&combined_pieces[start..end]).into();
                if actual != *expected_sha1 {
                    return Err(ReaderCoreError::DownloadFailed(format!(
                        "piece {} SHA-1 mismatch (expected {}, got {})",
                        record.start_piece as usize + idx,
                        hex::encode(expected_sha1),
                        hex::encode(actual)
                    )));
                }
            }
        }

        let cas = CasStore::open(self.slicer_cas_dir())
            .map_err(|e| ReaderCoreError::DownloadFailed(format!("open slicer CAS: {e}")))?;

        let attempted_codecs: Mutex<HashSet<[u8; 32]>> = Mutex::new(HashSet::new());

        let cas_dict_resolver = |dict_sha256: &[u8; 32]| -> Option<Vec<u8>> {
            let sha_hex = hex::encode(dict_sha256);
            if let Some(cached) = cas.get_rpk_dict_by_sha256(&sha_hex).ok().flatten() {
                return Some(cached);
            }
            // Fast path: check subscribed curators' local shard `codecs/` folder.
            if let Some(local_bytes) = self.find_local_shard_codec_bytes(&sha_hex, "zdict") {
                let _ = cas.put_rpk_dict(&local_bytes, record.v1_infohash.as_deref());
                return Some(local_bytes);
            }
            if !attempted_codecs.lock().unwrap().insert(*dict_sha256) {
                return None;
            }
            if self.ensure_pinned_codec(&sha_hex, &[]).is_ok() {
                return cas.get_rpk_dict_by_sha256(&sha_hex).ok().flatten();
            }
            None
        };

        let cas_neural_resolver = |model_sha256: &[u8; 32]| -> Option<Arc<RnlmModel>> {
            let sha_hex = hex::encode(model_sha256);
            if let Ok(path) = cas.neural_model_sha256_path(&sha_hex) {
                if path.is_file() {
                    if let Ok(bytes) = fs::read(&path) {
                        if hex::encode(Sha256::digest(&bytes)) == sha_hex {
                            if let Ok(model) = RnlmModel::from_bytes(&bytes) {
                                return Some(Arc::new(model));
                            }
                        }
                    }
                }
            }
            if let Some(local_bytes) = self.find_local_shard_codec_bytes(&sha_hex, "rnlm") {
                let _ = cas.put_verified_neural_model(
                    &sha_hex,
                    local_bytes.len() as u64,
                    &local_bytes,
                );
                if let Ok(model) = RnlmModel::from_bytes(&local_bytes) {
                    return Some(Arc::new(model));
                }
            }
            if !attempted_codecs.lock().unwrap().insert(*model_sha256) {
                return None;
            }
            if self.ensure_pinned_codec(&sha_hex, &[]).is_ok() {
                if let Ok(path) = cas.neural_model_sha256_path(&sha_hex) {
                    if let Ok(bytes) = fs::read(&path) {
                        if let Ok(model) = RnlmModel::from_bytes(&bytes) {
                            return Some(Arc::new(model));
                        }
                    }
                }
            }
            None
        };

        let cached_swarm_dict = record
            .v1_infohash
            .as_deref()
            .and_then(|ih| cas.get_rpk_dict_for_swarm(ih).ok().flatten());
        let pieces_count = (record.end_piece - record.start_piece + 1) as usize;
        let dummy_peer: SocketAddr = "127.0.0.1:0".parse().unwrap();

        match extract_and_verify_payload_with_codec_resolvers(
            record,
            combined_pieces,
            combined_pieces.len() as u64,
            pieces_count,
            dummy_peer,
            cached_swarm_dict.as_deref(),
            &cas_dict_resolver,
            &cas_neural_resolver,
        ) {
            Ok(outcome) => Ok(outcome.bytes),
            Err(first_err) => {
                // Lazy inline Piece 0 dictionary fallback for self-contained inline-dict `.rpk` files.
                let can_try_p0 = record.container_type == ContainerType::RaivoPack
                    && record.compression_flag == CompressionFlag::ZstdDict
                    && cached_swarm_dict.is_none()
                    && record.start_piece > 0;
                if !can_try_p0 {
                    return Err(ReaderCoreError::DownloadFailed(format!(
                        "container extraction failed: {first_err}"
                    )));
                }
                let Some(p0) = piece0_loader() else {
                    return Err(ReaderCoreError::DownloadFailed(format!(
                        "container extraction failed ({first_err}) and Piece 0 dictionary fetch failed"
                    )));
                };
                let fallback_dict =
                    if let Ok(Some((_, dict))) = container_index::parse_rpk_dictionary_from_piece0(&p0) {
                        let _ = cas.put_rpk_dict(&dict, record.v1_infohash.as_deref());
                        Some(dict)
                    } else {
                        None
                    };
                let outcome = extract_and_verify_payload_with_codec_resolvers(
                    record,
                    combined_pieces,
                    (combined_pieces.len() + p0.len()) as u64,
                    pieces_count,
                    dummy_peer,
                    fallback_dict.as_deref(),
                    &cas_dict_resolver,
                    &cas_neural_resolver,
                )
                .map_err(|e| ReaderCoreError::DownloadFailed(format!("container extraction failed: {e}")))?;
                Ok(outcome.bytes)
            }
        }
    }

    fn find_local_shard_codec_bytes(&self, sha_hex: &str, ext: &str) -> Option<Vec<u8>> {
        let subs = self.subscriptions.lock().unwrap().subscriptions.clone();
        for sub in subs.into_iter().filter(|s| s.enabled) {
            let Some(ref shard_dir) = sub.local_shard_dir else {
                continue;
            };
            let candidate = shard_dir.join("codecs").join(format!("{sha_hex}.{ext}"));
            if candidate.is_file() {
                if let Ok(bytes) = fs::read(&candidate) {
                    if hex::encode(Sha256::digest(&bytes)).eq_ignore_ascii_case(sha_hex) {
                        return Some(bytes);
                    }
                }
            }
        }
        None
    }

    fn make_codec_http_fetcher(&self) -> EngineCodecHttpFetcher {
        match self.resolve_http_proxy_policy() {
            Ok(proxy) => EngineCodecHttpFetcher {
                socks5_proxy: proxy,
                blocked_reason: None,
            },
            Err(err) => EngineCodecHttpFetcher {
                socks5_proxy: None,
                blocked_reason: Some(err.to_string()),
            },
        }
    }

    fn collect_pinned_codec_hints(&self, extra_peers: &[SocketAddr]) -> Vec<PinnedCodecHint> {
        let subs = self.subscriptions.lock().unwrap().subscriptions.clone();
        let mut by_sha: HashMap<String, PinnedCodecHint> = HashMap::new();

        for sub in subs.into_iter().filter(|s| s.enabled) {
            let verified_manifest = sub.latest_manifest.clone().or_else(|| {
                let shard_dir = sub.local_shard_dir.as_ref()?;
                let manifest_path = shard_dir.join("root_manifest.json");
                if !manifest_path.is_file() {
                    return None;
                }
                let signed = SignedRootManifest::load_json(&manifest_path).ok()?;
                signed.verify(&sub.governance, None).ok()?;
                Some(signed)
            });

            let Some(manifest) = verified_manifest else {
                continue;
            };

            let mut mirror_roots: Vec<String> = Vec::new();
            for raw in sub
                .mirror_urls
                .iter()
                .chain(manifest.payload.bootstrap_relays.iter())
            {
                let trimmed = raw.trim();
                if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                    let (_, base) = derive_manifest_and_mirror_base(trimmed);
                    push_mirror_root_variants(&mut mirror_roots, &base);
                }
            }

            for pin in manifest.payload.codec_artifacts {
                if pin.validate().is_err() {
                    continue;
                }
                let sha = pin.artifact_sha256.trim().to_ascii_lowercase();
                let is_neural = pin.codec == manifest::CodecKind::NeuralAns;
                let ext = if is_neural { "rnlm" } else { "zdict" };

                let mut urls: Vec<String> = Vec::new();
                for u in &pin.mirror_urls {
                    let clean = u.trim();
                    if !clean.is_empty() && !urls.iter().any(|e| e == clean) {
                        urls.push(clean.to_owned());
                    }
                }
                for root in &mirror_roots {
                    for rel in [
                        format!("codecs/{}.{ext}", pin.codec_id),
                        format!("codecs/{sha}.{ext}"),
                    ] {
                        let cand = format!("{}/{}", root.trim_end_matches('/'), rel);
                        if !urls.iter().any(|e| e == &cand) {
                            urls.push(cand);
                        }
                    }
                }

                if let Some(existing) = by_sha.get_mut(&sha) {
                    if existing.bt2_infohash.is_empty() && !pin.bt2_infohash.is_empty() {
                        existing.bt2_infohash = pin.bt2_infohash;
                    }
                    for u in urls {
                        if !existing.mirror_urls.iter().any(|e| e == &u) {
                            existing.mirror_urls.push(u);
                        }
                    }
                    for p in extra_peers {
                        if !existing.peers.contains(p) {
                            existing.peers.push(*p);
                        }
                    }
                } else {
                    by_sha.insert(
                        sha.clone(),
                        PinnedCodecHint {
                            codec_id: pin.codec_id,
                            is_neural,
                            artifact_sha256: sha,
                            bt2_infohash: pin.bt2_infohash,
                            byte_len: pin.byte_len,
                            mirror_urls: urls,
                            torrent_bytes: None,
                            peers: extra_peers.to_vec(),
                        },
                    );
                }
            }
        }

        let mut out: Vec<PinnedCodecHint> = by_sha.into_values().collect();
        out.sort_by(|a, b| a.codec_id.cmp(&b.codec_id));
        out
    }

    // =========================================================================
    // On-Demand Tier 2 Deduplicated Asset & Tier 3 Original Scan Facsimile Fetch
    // =========================================================================

    /// Fetches, strictly SHA-256-verifies, and caches a single Tier 2 deduplicated asset
    /// (figure, cover, inline image, or SVG diagram) on demand when clicked in `ReaderModal`.
    ///
    /// Resolution cascade:
    /// 1. Local [`GlobalAssetPool`] (`<data_dir>/tier2_assets` + adjacent pools) — instant offline.
    /// 2. **BitTorrent v2 P2P** (`magnet:?xt=urn:btmh:1220<asset_sha256>`) over `peers` / DHT.
    /// 3. **Curator & explicit HTTP(S)/Tor mirrors** (honoring `resolve_http_proxy_policy()` fail-closed
    ///    under I2P SAM), probing `<root>/tier2_assets/assets/<ab>/<sha>.<ext>`,
    ///    `<root>/assets/<ab>/<sha>.<ext>`, and `<root>/assets/<sha>.<ext>`.
    ///
    /// Verified blobs are atomically persisted into `<data_dir>/tier2_assets` so future offline opens,
    /// EPUB 3.3 / HTML5 exports, and KOReader Wi-Fi Sync immediately embed the asset.
    pub fn fetch_tier2_asset(
        &self,
        asset_sha256: &str,
        book_file_sha256: Option<&str>,
        rpk_path: Option<&Path>,
        edition_id: Option<&str>,
        peers: &[String],
        extra_mirror_urls: &[String],
    ) -> Result<FetchedTier2Asset, ReaderCoreError> {
        let norm_sha = normalize_sha256_hex(asset_sha256, "asset_sha256")?;

        // Load optional book context so we know exact MIME type, byte_len, and adjacent pools.
        let (asset_meta, adjacent_pools) = match self.load_canonical_book_context(
            book_file_sha256,
            rpk_path,
            edition_id,
        ) {
            Ok((book, book_path)) => {
                let meta = book
                    .assets
                    .iter()
                    .find(|a| a.sha256.eq_ignore_ascii_case(&norm_sha))
                    .cloned();
                let adj = book_path
                    .as_deref()
                    .map(discover_adjacent_asset_pools)
                    .unwrap_or_default();
                (meta, adj)
            }
            Err(_) => (None, Vec::new()),
        };

        let expected_len = asset_meta.as_ref().map(|a| a.byte_len).filter(|&l| l > 0);
        let fallback_mime = asset_meta.as_ref().map(|a| a.mime_type.as_str());
        let fallback_kind = asset_meta.as_ref().map(|a| a.kind);

        // 1. Local Tier 2 GlobalAssetPool fast path (+ adjacent pools + subscribed local shards).
        let primary_pool_dir = self.tier2_assets_dir();
        let mut candidate_pools: Vec<PathBuf> = vec![primary_pool_dir.clone()];
        for adj in adjacent_pools {
            if !candidate_pools.contains(&adj) {
                candidate_pools.push(adj);
            }
        }
        for sub in self.subscriptions.lock().unwrap().subscriptions.iter() {
            if sub.enabled {
                if let Some(ref shard_dir) = sub.local_shard_dir {
                    let t2 = shard_dir.join("tier2_assets");
                    if !candidate_pools.contains(&t2) {
                        candidate_pools.push(t2);
                    }
                }
            }
        }
        for (idx, pool_dir) in candidate_pools.iter().enumerate() {
            if !GlobalAssetPool::has_pool(pool_dir) {
                continue;
            }
            if let Ok(Some(blob)) =
                GlobalAssetPool::read_asset_direct(pool_dir, &norm_sha, fallback_mime)
            {
                if idx > 0 {
                    // Mirror adjacent hit into primary Tier 2 pool for permanent offline access.
                    let _ = self.store_tier2_blob_in_primary_pool(
                        &norm_sha,
                        &blob.mime_type,
                        fallback_kind.unwrap_or(AssetKind::FigureImage),
                        &blob.bytes,
                    );
                }
                return Ok(FetchedTier2Asset {
                    sha256: norm_sha,
                    mime_type: blob.mime_type,
                    byte_len: blob.bytes.len() as u64,
                    data_base64: base64::engine::general_purpose::STANDARD.encode(&blob.bytes),
                    source_tier: "local-tier2-pool".to_owned(),
                });
            }
        }

        let mut errors: Vec<String> = Vec::new();
        let parsed_peers: Vec<SocketAddr> = peers.iter().filter_map(|s| s.parse().ok()).collect();
        let mirror_roots = self.collect_curator_mirror_roots(extra_mirror_urls);

        // 2. BitTorrent v2 P2P attempt (`btmh:1220<asset_sha256>`).
        let can_try_bt2 = !parsed_peers.is_empty() || !self.loopback_mode;
        if can_try_bt2 {
            if let Some(magnet) = build_v2_magnet_uri(&norm_sha, None, &[]) {
                let p2p_timeout = if mirror_roots.is_empty() {
                    Duration::from_secs(15)
                } else {
                    Duration::from_secs(6)
                };
                let job_tag = format!("tier2-{}", JOB_SEQ.fetch_add(1, Ordering::SeqCst));
                match self.download_via_magnet_uri(
                    &magnet,
                    &parsed_peers,
                    Some(&norm_sha),
                    fallback_mime.map(ext_for_asset_mime).unwrap_or(""),
                    &job_tag,
                    p2p_timeout,
                ) {
                    Ok(bytes) => {
                        match self.verify_and_cache_tier2_blob(
                            &norm_sha,
                            expected_len,
                            fallback_mime,
                            fallback_kind,
                            &bytes,
                            "tier2-bt2-p2p",
                        ) {
                            Ok(asset) => return Ok(asset),
                            Err(err) => errors.push(format!("bt2-verify: {err}")),
                        }
                    }
                    Err(err) => {
                        errors.push(format!("bt2: {err}"));
                    }
                }
            }
        }

        // 3. Curator & explicit HTTP(S)/Tor mirrors (fail-closed under I2P SAM).
        if !mirror_roots.is_empty() || !extra_mirror_urls.is_empty() {
            match self.resolve_http_proxy_policy() {
                Ok(socks5_proxy) => {
                    let ab = &norm_sha[0..2];
                    let cd = &norm_sha[2..4];
                    let exts = ext_candidates_for_mime(fallback_mime);
                    let mut candidate_urls: Vec<String> = Vec::new();

                    // Direct blob URLs explicitly passed by caller (containing the asset digest).
                    for raw in extra_mirror_urls {
                        let clean = raw.trim();
                        if (clean.starts_with("http://") || clean.starts_with("https://"))
                            && clean.to_ascii_lowercase().contains(&norm_sha)
                            && !candidate_urls.iter().any(|u| u == clean)
                        {
                            candidate_urls.push(clean.to_owned());
                        }
                    }

                    for root in &mirror_roots {
                        let base = root.trim_end_matches('/');
                        for ext in &exts {
                            for rel in [
                                format!("tier2_assets/assets/{ab}/{cd}/{norm_sha}.{ext}"),
                                format!("assets/{ab}/{cd}/{norm_sha}.{ext}"),
                                format!("tier2_assets/assets/{ab}/{norm_sha}.{ext}"),
                                format!("assets/{ab}/{norm_sha}.{ext}"),
                                format!("assets/{norm_sha}.{ext}"),
                                format!("tier2_assets/{norm_sha}.{ext}"),
                            ] {
                                let url = format!("{base}/{rel}");
                                if !candidate_urls.iter().any(|u| u == &url) {
                                    candidate_urls.push(url);
                                }
                            }
                        }
                        let bare = format!("{base}/assets/{norm_sha}");
                        if !candidate_urls.iter().any(|u| u == &bare) {
                            candidate_urls.push(bare);
                        }
                    }

                    let max_bytes = expected_len
                        .map(|l| (l as usize).saturating_add(1024).min(MAX_TIER2_ASSET_BYTES))
                        .unwrap_or(MAX_TIER2_ASSET_BYTES);

                    for url in candidate_urls {
                        match fetch_url_bytes(
                            &url,
                            socks5_proxy.as_deref(),
                            Duration::from_secs(15),
                            max_bytes,
                            Some("image/*,application/octet-stream"),
                        ) {
                            Ok(bytes) => {
                                match self.verify_and_cache_tier2_blob(
                                    &norm_sha,
                                    expected_len,
                                    fallback_mime,
                                    fallback_kind,
                                    &bytes,
                                    "tier2-http-mirror",
                                ) {
                                    Ok(asset) => return Ok(asset),
                                    Err(err) => {
                                        warn!(
                                            url = %url,
                                            sha256 = %norm_sha,
                                            %err,
                                            "rejected invalid or tampered Tier 2 asset from mirror"
                                        );
                                        errors.push(format!("mirror({url})-verify: {err}"));
                                    }
                                }
                            }
                            Err(err) => {
                                errors.push(format!("mirror({url}): {err}"));
                            }
                        }
                    }
                }
                Err(err) => {
                    errors.push(err.to_string());
                }
            }
        }

        Err(ReaderCoreError::DownloadFailed(format!(
            "could not fetch verified Tier 2 asset '{norm_sha}' ({})",
            if errors.is_empty() {
                "no local Tier 2 pool, P2P peers, or curator mirrors configured".to_owned()
            } else {
                errors.into_iter().take(4).collect::<Vec<_>>().join("; ")
            }
        )))
    }

    /// Fetches and caches a single Tier 3 original scan facsimile page (`1`-indexed `facsimile_page`)
    /// for a low-OCR page break clicked inside `ReaderModal`.
    ///
    /// Resolution cascade:
    /// 1. Local Tier 3 facsimile cache (`<data_dir>/tier3_facsimiles/<book_key>/`) & local `GlobalAssetPool`.
    /// 2. Pinned single-page facsimile image (`FacsimilePageRef.facsimile_asset_sha256`) via
    ///    Tier 2/Tier 3 curator mirrors & BT v2 (strictly SHA-256 verified).
    /// 3. Local library shelf match for `provenance.source_sha256` or `provenance.tier3_facsimile_infohash`
    ///    (extracting the exact page from a CBZ or serving the PDF for PDF.js at `page_number`).
    /// 4. Curator HTTP(S)/Tor Tier 3 page mirror (`tier3_facsimiles/<source_id>/page-<N>.{png,jpg,webp,pdf}`).
    /// 5. Live BitTorrent v2/v1 swarm download of `provenance.tier3_facsimile_infohash` (CBZ/PDF/image).
    pub fn fetch_tier3_facsimile_page(
        &self,
        book_file_sha256: Option<&str>,
        rpk_path: Option<&Path>,
        edition_id: Option<&str>,
        facsimile_page: u32,
        peers: &[String],
        extra_mirror_urls: &[String],
    ) -> Result<FetchedFacsimilePage, ReaderCoreError> {
        if facsimile_page == 0 {
            return Err(ReaderCoreError::InvalidRequest(
                "facsimile_page must be >= 1 (1-indexed)".into(),
            ));
        }

        let (book, _book_path) =
            self.load_canonical_book_context(book_file_sha256, rpk_path, edition_id)?;
        let fallback_ref = book
            .facsimile_fallbacks
            .iter()
            .find(|f| f.page_number == facsimile_page);
        let print_label = fallback_ref.and_then(|f| f.print_label.clone());
        let confidence = fallback_ref.map(|f| f.confidence);
        let reason = fallback_ref
            .map(|f| f.reason.clone())
            .filter(|s| !s.trim().is_empty());
        let pinned_page_sha = fallback_ref
            .and_then(|f| f.facsimile_asset_sha256.as_deref())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));

        let book_cache_key = book
            .provenance
            .source_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| sanitize_export_stem(&book.edition_id));
        let book_t3_dir = self.tier3_facsimiles_dir().join(&book_cache_key);

        // 1. Local Tier 3 facsimile cache hit (single page image OR cached CBZ/PDF container).
        if book_t3_dir.is_dir() {
            for ext in ["png", "jpg", "webp", "gif", "svg", "pdf"] {
                let page_file = book_t3_dir.join(format!("page_{facsimile_page}.{ext}"));
                if page_file.is_file() {
                    if let Ok(bytes) = fs::read(&page_file) {
                        if verify_optional_sha256(&bytes, pinned_page_sha.as_deref()).is_ok() {
                            return build_facsimile_page_response(
                                facsimile_page,
                                print_label,
                                confidence,
                                reason,
                                &bytes,
                                "local-tier3-cache",
                            );
                        }
                    }
                }
            }
            let cached_cbz = book_t3_dir.join("source.cbz");
            if cached_cbz.is_file() {
                if let Ok(bytes) = fs::read(&cached_cbz) {
                    if let Ok(page) = read_cbz_page_bytes(&bytes, (facsimile_page - 1) as usize) {
                        return Ok(FetchedFacsimilePage {
                            page_number: facsimile_page,
                            print_label,
                            confidence,
                            reason,
                            kind: "image".to_owned(),
                            mime_type: page.mime_type,
                            byte_len: base64::engine::general_purpose::STANDARD
                                .decode(&page.data_base64)
                                .map(|b| b.len() as u64)
                                .unwrap_or(0),
                            data_base64: page.data_base64,
                            source_tier: "local-tier3-cache".to_owned(),
                        });
                    }
                }
            }
            let cached_pdf = book_t3_dir.join("source.pdf");
            if cached_pdf.is_file() {
                if let Ok(bytes) = fs::read(&cached_pdf) {
                    if bytes.starts_with(b"%PDF-") {
                        return Ok(FetchedFacsimilePage {
                            page_number: facsimile_page,
                            print_label,
                            confidence,
                            reason,
                            kind: "pdf".to_owned(),
                            mime_type: "application/pdf".to_owned(),
                            byte_len: bytes.len() as u64,
                            data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                            source_tier: "local-tier3-cache".to_owned(),
                        });
                    }
                }
            }
        }

        let mut errors: Vec<String> = Vec::new();
        let mirror_roots = self.collect_curator_mirror_roots(extra_mirror_urls);

        // 2. Pinned single-page facsimile asset (`FacsimilePageRef.facsimile_asset_sha256`).
        if let Some(ref page_sha) = pinned_page_sha {
            // 2a. Reuse Tier 2 pipeline (local GlobalAssetPool -> BT v2 -> `/tier2_assets/...` & `/assets/...`).
            match self.fetch_tier2_asset(
                page_sha,
                book_file_sha256,
                rpk_path,
                edition_id,
                peers,
                extra_mirror_urls,
            ) {
                Ok(asset) => {
                    let kind = if asset.mime_type == "application/pdf" {
                        "pdf"
                    } else {
                        "image"
                    };
                    let tier = if asset.source_tier == "local-tier2-pool" {
                        "local-tier3-cache"
                    } else {
                        "tier3-page-asset"
                    };
                    return Ok(FetchedFacsimilePage {
                        page_number: facsimile_page,
                        print_label,
                        confidence,
                        reason,
                        kind: kind.to_owned(),
                        mime_type: asset.mime_type,
                        data_base64: asset.data_base64,
                        byte_len: asset.byte_len,
                        source_tier: tier.to_owned(),
                    });
                }
                Err(err) => {
                    errors.push(format!("page-asset: {err}"));
                }
            }

            // 2b. Probe dedicated `/tier3_facsimiles/` mirror paths for this content-addressed scan blob.
            if !mirror_roots.is_empty() {
                match self.resolve_http_proxy_policy() {
                    Ok(socks5_proxy) => {
                        let ab = &page_sha[0..2];
                        let cd = &page_sha[2..4];
                        let mut urls: Vec<String> = Vec::new();
                        for root in &mirror_roots {
                            let base = root.trim_end_matches('/');
                            for ext in ["png", "jpg", "webp", "pdf"] {
                                for rel in [
                                    format!("tier3_facsimiles/assets/{ab}/{cd}/{page_sha}.{ext}"),
                                    format!("tier3_facsimiles/{ab}/{cd}/{page_sha}.{ext}"),
                                    format!("tier3_facsimiles/assets/{ab}/{page_sha}.{ext}"),
                                    format!("tier3_facsimiles/{ab}/{page_sha}.{ext}"),
                                    format!("tier3_facsimiles/{page_sha}.{ext}"),
                                ] {
                                    let url = format!("{base}/{rel}");
                                    if !urls.iter().any(|u| u == &url) {
                                        urls.push(url);
                                    }
                                }
                            }
                        }
                        for url in urls {
                            if let Ok(bytes) = fetch_url_bytes(
                                &url,
                                socks5_proxy.as_deref(),
                                Duration::from_secs(20),
                                MAX_TIER3_FACSIMILE_BYTES,
                                Some("image/*,application/pdf,application/octet-stream"),
                            ) {
                                if verify_optional_sha256(&bytes, Some(page_sha)).is_ok() {
                                    let (mime, kind) = infer_asset_mime_and_kind(
                                        &bytes,
                                        None,
                                        Some(AssetKind::Other),
                                    );
                                    let ext = ext_for_asset_mime(&mime);
                                    let _ = save_cached_tier3_file(
                                        &book_t3_dir,
                                        &format!("page_{facsimile_page}.{ext}"),
                                        &bytes,
                                    );
                                    let _ = self.store_tier2_blob_in_primary_pool(
                                        page_sha, &mime, kind, &bytes,
                                    );
                                    return build_facsimile_page_response(
                                        facsimile_page,
                                        print_label,
                                        confidence,
                                        reason,
                                        &bytes,
                                        "tier3-http-mirror",
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => errors.push(err.to_string()),
                }
            }
        }

        // 3. Check if the original Tier 3 PDF/CBZ facsimile is already on the user's local library shelf.
        let source_sha_norm = book
            .provenance
            .source_sha256
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64);
        let t3_ih_norm = book
            .provenance
            .tier3_facsimile_infohash
            .as_deref()
            .map(normalize_infohash_token)
            .filter(|s| !s.is_empty());

        let shelf_match = self.list_local_library().into_iter().find(|entry| {
            source_sha_norm
                .as_deref()
                .is_some_and(|s| entry.file_sha256.eq_ignore_ascii_case(s))
                || t3_ih_norm.as_deref().is_some_and(|ih| {
                    entry
                        .v2_infohash
                        .as_deref()
                        .is_some_and(|v| normalize_infohash_token(v) == ih)
                        || entry
                            .bt2_merkle_root
                            .as_deref()
                            .is_some_and(|v| normalize_infohash_token(v) == ih)
                })
        });
        if let Some(entry) = shelf_match {
            if entry.file_path.is_file() {
                if let Ok(bytes) = fs::read(&entry.file_path) {
                    if let Ok(resp) = extract_facsimile_from_container_bytes(
                        &bytes,
                        facsimile_page,
                        print_label.clone(),
                        confidence,
                        reason.clone(),
                        "local-library-facsimile",
                        None,
                    ) {
                        return Ok(resp);
                    }
                }
            }
        }

        // 4. Curator HTTP(S)/Tor Tier 3 page mirror (`tier3_facsimiles/<source_id>/page-<N>.<ext>`).
        if !mirror_roots.is_empty() {
            match self.resolve_http_proxy_policy() {
                Ok(socks5_proxy) => {
                    let mut source_ids: Vec<String> = Vec::new();
                    if let Some(ref s) = source_sha_norm {
                        source_ids.push(s.clone());
                    }
                    if let Some(ref ih) = t3_ih_norm {
                        if !source_ids.iter().any(|x| x == ih) {
                            source_ids.push(ih.clone());
                        }
                    }
                    let ed_key = sanitize_export_stem(&book.edition_id);
                    if !source_ids.iter().any(|x| x == &ed_key) {
                        source_ids.push(ed_key);
                    }

                    for root in &mirror_roots {
                        let base = root.trim_end_matches('/');
                        for sid in &source_ids {
                            for name in [
                                format!("page-{facsimile_page}"),
                                format!("page_{facsimile_page}"),
                            ] {
                                for ext in ["png", "jpg", "webp", "pdf"] {
                                    let url = format!("{base}/tier3_facsimiles/{sid}/{name}.{ext}");
                                    if let Ok(bytes) = fetch_url_bytes(
                                        &url,
                                        socks5_proxy.as_deref(),
                                        Duration::from_secs(15),
                                        MAX_TIER3_FACSIMILE_BYTES,
                                        Some("image/*,application/pdf"),
                                    ) {
                                        // Never downgrade a pinned page SHA-256 to unverified bytes.
                                        if verify_optional_sha256(&bytes, pinned_page_sha.as_deref())
                                            .is_err()
                                        {
                                            warn!(
                                                url = %url,
                                                page = facsimile_page,
                                                "rejected tampered Tier 3 facsimile page from mirror"
                                            );
                                            continue;
                                        }
                                        if let Ok(resp) = build_facsimile_page_response(
                                            facsimile_page,
                                            print_label.clone(),
                                            confidence,
                                            reason.clone(),
                                            &bytes,
                                            "tier3-http-mirror",
                                        ) {
                                            let save_ext = ext_for_asset_mime(&resp.mime_type);
                                            let _ = save_cached_tier3_file(
                                                &book_t3_dir,
                                                &format!("page_{facsimile_page}.{save_ext}"),
                                                &bytes,
                                            );
                                            return Ok(resp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Err(err) => errors.push(err.to_string()),
            }
        }

        // 5. Live BitTorrent v2/v1 Tier 3 original facsimile container (`provenance.tier3_facsimile_infohash`).
        let parsed_peers: Vec<SocketAddr> = peers.iter().filter_map(|s| s.parse().ok()).collect();
        if let Some(ref raw_ih) = book.provenance.tier3_facsimile_infohash {
            let can_try_bt = !parsed_peers.is_empty() || !self.loopback_mode;
            if can_try_bt {
                let magnet = build_v2_magnet_uri(raw_ih, None, &[])
                    .or_else(|| build_v1_magnet_uri(raw_ih, None, &[]));
                if let Some(magnet_uri) = magnet {
                    let job_tag = format!("tier3-{}", JOB_SEQ.fetch_add(1, Ordering::SeqCst));
                    match self.download_via_magnet_uri(
                        &magnet_uri,
                        &parsed_peers,
                        None,
                        &book.provenance.source_format,
                        &job_tag,
                        Duration::from_secs(20),
                    ) {
                        Ok(bytes) => {
                            let tier = if bytes.starts_with(b"PK\x03\x04") {
                                "tier3-cbz-p2p"
                            } else if bytes.starts_with(b"%PDF-") {
                                "tier3-pdf-p2p"
                            } else {
                                "tier3-image-p2p"
                            };
                            match extract_facsimile_from_container_bytes(
                                &bytes,
                                facsimile_page,
                                print_label,
                                confidence,
                                reason,
                                tier,
                                Some(&book_t3_dir),
                            ) {
                                Ok(resp) => return Ok(resp),
                                Err(err) => errors.push(format!("bt-facsimile-parse: {err}")),
                            }
                        }
                        Err(err) => errors.push(format!("bt-facsimile: {err}")),
                    }
                }
            }
        }

        Err(ReaderCoreError::DownloadFailed(format!(
            "Tier 3 original scan for page {facsimile_page} is not available locally or from any reachable peer/mirror ({})",
            if errors.is_empty() {
                "no facsimile_asset_sha256 or tier3_facsimile_infohash source found".to_owned()
            } else {
                errors.into_iter().take(4).collect::<Vec<_>>().join("; ")
            }
        )))
    }

    fn load_canonical_book_context(
        &self,
        book_file_sha256: Option<&str>,
        rpk_path: Option<&Path>,
        edition_id: Option<&str>,
    ) -> Result<(CanonicalBook, Option<PathBuf>), ReaderCoreError> {
        if let (Some(rpk), Some(ed)) = (rpk_path, edition_id) {
            if !ed.trim().is_empty() {
                self.maybe_auto_fetch_codec_for_rpk(rpk);
                let codecs_dir = self.codecs_dir();
                let cas_dir = self.slicer_cas_dir();
                let (_, book) = extract_rbk_from_rpk(
                    rpk,
                    ed,
                    &[codecs_dir.as_path()],
                    Some(cas_dir.as_path()),
                )?;
                return Ok((book, Some(rpk.to_path_buf())));
            }
        }
        if let Some(sha) = book_file_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            let entry = self.cache.lock().unwrap().touch(sha)?;
            let bytes = fs::read(&entry.file_path)?;
            if !is_rbk_bytes(&bytes) {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "book '{}' is not a canonical .rbk document",
                    entry.title
                )));
            }
            let book = canonical_ir::decode_rbook(&bytes)?;
            return Ok((book, Some(entry.file_path)));
        }
        Err(ReaderCoreError::InvalidRequest(
            "must specify either book_file_sha256 or (rpk_path, edition_id)".into(),
        ))
    }

    fn collect_curator_mirror_roots(&self, extra_mirror_urls: &[String]) -> Vec<String> {
        let mut roots: Vec<String> = Vec::new();
        for raw in extra_mirror_urls {
            let trimmed = raw.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let (_, base) = derive_manifest_and_mirror_base(trimmed);
                push_mirror_root_variants(&mut roots, &base);
            }
        }
        let subs = self.subscriptions.lock().unwrap().subscriptions.clone();
        for sub in subs.into_iter().filter(|s| s.enabled) {
            for raw in &sub.mirror_urls {
                let trimmed = raw.trim();
                if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                    let (_, base) = derive_manifest_and_mirror_base(trimmed);
                    push_mirror_root_variants(&mut roots, &base);
                }
            }
            if let Some(ref manifest) = sub.latest_manifest {
                for raw in &manifest.payload.bootstrap_relays {
                    let trimmed = raw.trim();
                    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                        let (_, base) = derive_manifest_and_mirror_base(trimmed);
                        push_mirror_root_variants(&mut roots, &base);
                    }
                }
            }
        }
        roots
    }

    fn verify_and_cache_tier2_blob(
        &self,
        expected_sha256: &str,
        expected_len: Option<u64>,
        fallback_mime: Option<&str>,
        fallback_kind: Option<AssetKind>,
        bytes: &[u8],
        source_tier: &str,
    ) -> Result<FetchedTier2Asset, ReaderCoreError> {
        if bytes.is_empty() {
            return Err(ReaderCoreError::DownloadFailed(
                "empty Tier 2 asset payload".into(),
            ));
        }
        if let Some(exp_len) = expected_len {
            if bytes.len() as u64 != exp_len {
                return Err(ReaderCoreError::DownloadFailed(format!(
                    "Tier 2 asset byte_len mismatch: expected {exp_len}, got {}",
                    bytes.len()
                )));
            }
        }
        let actual_sha = hex::encode(Sha256::digest(bytes));
        if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "Tier 2 asset SHA-256 mismatch: expected {expected_sha256}, got {actual_sha}"
            )));
        }

        let (mime_type, kind) = infer_asset_mime_and_kind(bytes, fallback_mime, fallback_kind);
        self.store_tier2_blob_in_primary_pool(&actual_sha, &mime_type, kind, bytes)?;
        Ok(FetchedTier2Asset {
            sha256: actual_sha,
            mime_type,
            byte_len: bytes.len() as u64,
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
            source_tier: source_tier.to_owned(),
        })
    }

    fn store_tier2_blob_in_primary_pool(
        &self,
        sha256: &str,
        mime_type: &str,
        kind: AssetKind,
        bytes: &[u8],
    ) -> Result<(), ReaderCoreError> {
        let mut pool = GlobalAssetPool::open(self.tier2_assets_dir())?;
        let extracted = ExtractedAsset {
            meta: AssetRef {
                sha256: sha256.to_ascii_lowercase(),
                mime_type: mime_type.to_owned(),
                kind,
                byte_len: bytes.len() as u64,
                width: None,
                height: None,
                original_name: None,
                font_family_token: None,
            },
            bytes: bytes.to_vec(),
        };
        pool.put_asset(&extracted)?;
        pool.flush()?;
        Ok(())
    }

    /// Inspects a locally cached `.cbz` comic/manga/scanned-book archive and returns its
    /// naturally ordered list of image pages.
    pub fn inspect_cbz_book(&self, file_sha256: &str) -> Result<ParsedComicBook, ReaderCoreError> {
        let entry = self.cache.lock().unwrap().touch(file_sha256)?;
        inspect_cbz_file(&entry.file_path, &entry.title)
    }

    /// Extracts a single `0`-indexed page from a locally cached `.cbz` archive as Base64.
    pub fn read_cbz_page_base64(
        &self,
        file_sha256: &str,
        page_index: usize,
    ) -> Result<ComicPagePayload, ReaderCoreError> {
        let entry = self.cache.lock().unwrap().touch(file_sha256)?;
        read_cbz_page_file(&entry.file_path, page_index)
    }

    /// Touches and returns the verified local filesystem path of a cached book so the desktop
    /// shell can launch external binary formats (`.djvu`, `.mobi`, `.azw3`, `.cbr`, etc.)
    /// in the user's preferred native system viewer.
    pub fn book_file_path(&self, file_sha256: &str) -> Result<PathBuf, ReaderCoreError> {
        let entry = self.cache.lock().unwrap().touch(file_sha256)?;
        if !entry.file_path.is_file() {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "local book file '{}' is missing from disk",
                entry.file_path.display()
            )));
        }
        Ok(entry.file_path)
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

    /// Returns all saved per-book reading progress bookmarks keyed by lowercase `file_sha256`.
    pub fn list_reading_progress(&self) -> HashMap<String, ReadingProgress> {
        self.cache.lock().unwrap().list_progress()
    }

    /// Returns all saved passage highlights and notes for `file_sha256`, sorted by chapter order.
    pub fn list_book_annotations(&self, file_sha256: &str) -> Vec<BookAnnotation> {
        self.annotations.lock().unwrap().list_for_book(file_sha256)
    }

    /// Returns per-book highlight/note counts keyed by lowercase `file_sha256` for Library cards.
    pub fn list_annotation_counts(&self) -> HashMap<String, usize> {
        self.annotations.lock().unwrap().counts_by_book()
    }

    /// Creates a new highlight/annotation or updates an existing one by `id`.
    pub fn save_book_annotation(
        &self,
        req: SaveAnnotationRequest,
    ) -> Result<BookAnnotation, ReaderCoreError> {
        self.annotations.lock().unwrap().upsert(req)
    }

    /// Deletes a single annotation by `(file_sha256, annotation_id)`.
    pub fn delete_book_annotation(
        &self,
        file_sha256: &str,
        annotation_id: &str,
    ) -> Result<bool, ReaderCoreError> {
        self.annotations
            .lock()
            .unwrap()
            .delete(file_sha256, annotation_id)
    }

    /// Exports all highlights and notes for a book as Markdown (`.md`) or structured JSON (`.json`).
    pub fn export_book_annotations(
        &self,
        file_sha256: &str,
        format: &str,
        output_path: Option<&Path>,
        title_override: Option<&str>,
        author_override: Option<&str>,
    ) -> Result<ExportedAnnotationsResult, ReaderCoreError> {
        let cached = self.cache.lock().unwrap().get(file_sha256).cloned();
        let title = title_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| cached.as_ref().map(|b| b.title.clone()))
            .unwrap_or_else(|| "Untitled Book".to_owned());
        let author = author_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| cached.and_then(|b| b.author));

        let annotations = self.annotations.lock().unwrap().list_for_book(file_sha256);
        let norm_ext = match format.trim().to_ascii_lowercase().as_str() {
            "json" => "json",
            "md" | "markdown" => "md",
            other => {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "unsupported annotations export format '{other}' (expected 'md' or 'json')"
                )));
            }
        };
        let target_path = match output_path {
            Some(p) => p.to_path_buf(),
            None => {
                let stem = sanitize_export_stem(&title);
                self.exports_dir().join(format!("{stem}_notes.{norm_ext}"))
            }
        };

        write_annotations_export_file(
            file_sha256,
            &title,
            author.as_deref(),
            &annotations,
            norm_ext,
            &target_path,
        )
    }

    /// Starts the local KOReader / OPDS 1.2 + E-Ink HTML Wi-Fi Sync server (synthesizing EPUB 3.3
    /// and HTML5 on the fly for cached `.rbk` canonical books with local Tier 2 assets).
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

    fn load_and_filter_swarm_tracker(
        &self,
        input: &str,
        filter: &SwarmTrackerFilter,
    ) -> Result<(usize, Vec<SwarmTrackerEntry>), ReaderCoreError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "Paste a swarm tracker URL, JSON/NDJSON/CSV export, or magnet list.".into(),
            ));
        }
        let proxy = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            self.resolve_http_proxy_policy()?
        } else {
            None
        };
        let all = load_swarm_tracker_entries(trimmed, proxy.as_deref(), Duration::from_secs(20))?;
        let total_parsed = all.len();
        let matched = filter_swarm_tracker_entries(&all, filter);
        Ok((total_parsed, matched))
    }

    /// Parses and filters a swarm tracker feed (URL, local file, or pasted JSON/NDJSON/CSV/magnets)
    /// and returns a lightweight preview for the desktop Sources tab.
    pub fn preview_swarm_tracker_input(
        &self,
        input: &str,
        filter: &SwarmTrackerFilter,
    ) -> Result<SwarmTrackerPreview, ReaderCoreError> {
        let (total_parsed, matched) = self.load_and_filter_swarm_tracker(input, filter)?;
        let endangered_count = matched
            .iter()
            .filter(|e| e.seeders.is_some_and(|s| s <= 3))
            .count();
        let total_bytes = matched.iter().fold(0u64, |acc, e| acc.saturating_add(e.size_bytes));
        let sample_entries = matched.iter().take(25).cloned().collect();
        Ok(SwarmTrackerPreview {
            total_parsed,
            matched_count: matched.len(),
            endangered_count,
            total_bytes,
            sample_entries,
        })
    }

    /// Compiles a filtered swarm tracker feed into a local Phase 3 Tantivy search shard and
    /// attaches it as a local curator subscription so every torrent is immediately searchable
    /// in Discover and 1-click downloadable via BitTorrent + Hot v2 auto-promotion.
    pub fn import_swarm_tracker_as_curator(
        &self,
        alias: String,
        input: &str,
        filter: &SwarmTrackerFilter,
    ) -> Result<SwarmTrackerImportReport, ReaderCoreError> {
        let clean_alias = alias.trim();
        let final_alias = if clean_alias.is_empty() {
            "Imported Swarm Tracker".to_owned()
        } else {
            clean_alias.to_owned()
        };

        let (_, matched) = self.load_and_filter_swarm_tracker(input, filter)?;
        if matched.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "Zero swarm entries matched your filters; broaden filters and try again.".into(),
            ));
        }

        let docs: Vec<CatalogDocument> = matched
            .iter()
            .filter_map(|entry| swarm_entry_to_catalog_doc(entry, &final_alias))
            .collect();
        if docs.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "No valid torrent infohashes were found in the filtered swarm feed.".into(),
            ));
        }

        let slug = sanitize_shard_slug(&final_alias);
        let shard_dir = self.data_dir.join("imported_trackers").join(&slug);
        if shard_dir.exists() {
            let _ = fs::remove_dir_all(&shard_dir);
        }
        fs::create_dir_all(&shard_dir)?;

        compile_tantivy_shard(
            &docs,
            &shard_dir,
            &ShardCompileOptions {
                shard_id: format!("tracker-{slug}"),
                build_torrent: false,
                ..Default::default()
            },
        )
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("failed compiling tracker shard: {e}")))?;

        let kp = CuratorKeypair::generate()?;
        let subscriptions = self.upsert_curator(
            final_alias.clone(),
            GovernancePolicy::single_key(&kp.public_key_bytes()),
            65,
            Some(shard_dir.clone()),
            vec![],
            vec![],
            None,
        )?;
        self.shard_cache.lock().unwrap().clear();

        info!(
            alias = %final_alias,
            entries = docs.len(),
            shard_dir = %shard_dir.display(),
            "imported swarm tracker feed as searchable local shard"
        );

        Ok(SwarmTrackerImportReport {
            alias: final_alias,
            entries_imported: docs.len(),
            shard_dir,
            subscriptions,
        })
    }

    /// Converts a filtered swarm tracker feed into a `library-pin --catalog` [`PinCatalogFile`].
    pub fn export_swarm_tracker_pin_catalog(
        &self,
        input: &str,
        filter: &SwarmTrackerFilter,
    ) -> Result<PinCatalogFile, ReaderCoreError> {
        let (_, matched) = self.load_and_filter_swarm_tracker(input, filter)?;
        if matched.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "Zero swarm entries matched your filters; nothing to export.".into(),
            ));
        }
        Ok(pin_catalog_from_swarm_tracker_entries(&matched))
    }

    // =========================================================================
    // Turnkey Curator Publishing ("Publish a Shard in 5 Minutes")
    // =========================================================================

    /// Returns all saved local curator publisher identities/profiles, newest first.
    pub fn list_published_shards(&self) -> Vec<PublishedShardProfile> {
        load_publisher_profiles(&self.data_dir)
    }

    /// Dry-run ingests every configured source (Raivo Library, Calibre/book folders,
    /// CSV/TSV/JSON/NDJSON/Parquet/magnets, `.torrent` directories) and returns format,
    /// language, deduplication, and sample previews without signing or writing any output.
    pub fn preview_publish_shard(
        &self,
        req: &PublishShardRequest,
    ) -> Result<PublishPreview, ReaderCoreError> {
        let local_library = if req.include_local_library {
            self.list_local_library()
        } else {
            Vec::new()
        };
        let collection = ingest_publish_sources(req, &local_library)?;
        Ok(build_publish_preview(&collection))
    }

    /// Compiles, signs, self-verifies, and assembles a complete zero-CDN static curator shard
    /// site (`index.html`, `.nojekyll`, `catalog/*`, `curator-pack.json`, `raivo://subscribe?...`).
    ///
    /// - Reuses the persisted Ed25519 keypair and increments `sequence` monotonically whenever an
    ///   existing curator `slug` is re-published.
    /// - Optionally promotes local folder/Calibre books into live Hot BitTorrent v2 seeds
    ///   (`seed_local_books`) and embeds their live infohashes into the compiled search index.
    /// - Optionally subscribes this app locally (`subscribe_locally`) so Discover immediately
    ///   indexes the newly published shard, and optionally broadcasts to Nostr (`announce_nostr`).
    pub fn publish_curator_shard(
        &self,
        req: PublishShardRequest,
    ) -> Result<PublishShardResult, ReaderCoreError> {
        let clean_name = req.name.trim().to_owned();
        if clean_name.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "Curator / shard name cannot be empty.".into(),
            ));
        }

        let slug = req
            .slug
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sanitize_curator_slug)
            .unwrap_or_else(|| sanitize_curator_slug(&clean_name));

        let existing_profile = load_publisher_profiles(&self.data_dir)
            .into_iter()
            .find(|p| p.slug == slug);

        let key_path = req
            .key_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| existing_profile.as_ref().map(|p| p.key_path.clone()))
            .unwrap_or_else(|| {
                self.data_dir
                    .join("publisher")
                    .join("identities")
                    .join(format!("{slug}.key.json"))
            });

        let site_dir = req
            .output_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| existing_profile.as_ref().map(|p| p.output_dir.clone()))
            .unwrap_or_else(|| self.data_dir.join("published_shards").join(&slug));

        let keypair = load_or_create_keypair(&key_path, &clean_name)?;

        let local_library = if req.include_local_library {
            self.list_local_library()
        } else {
            Vec::new()
        };
        let mut ingested = ingest_publish_sources(&req, &local_library)?;
        if ingested.books.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "No books were found in the selected sources. Add a folder, catalog file, torrents folder, pasted list, or enable your local Raivo Library."
                    .into(),
            ));
        }

        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let normalized_mirror = req
            .mirror_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_owned());

        let rpk_staging_dir = site_dir.join(".rpk_staging");
        let rpk_bundle = if req.distill_rpk {
            let bundle = distill_ingested_books_to_rpk(
                &mut ingested,
                &req,
                &slug,
                normalized_mirror.as_deref(),
                &rpk_staging_dir,
            )?;
            if let Some(ref b) = bundle {
                ingested.warnings.extend(b.warnings.clone());
            }
            bundle
        } else {
            None
        };

        let mut local_books_seeded = 0usize;
        if req.seed_local_books {
            for item in &mut ingested.books {
                let Some(ref local_path) = item.local_file_path else {
                    continue;
                };
                if !local_path.is_file() {
                    continue;
                }
                if item.doc.v2_infohash.is_some() {
                    continue;
                }
                match self.import_local_book(
                    local_path,
                    Some(item.doc.title.clone()),
                    item.doc.author.clone(),
                    item.doc.language.clone(),
                    item.doc.year,
                ) {
                    Ok(entry) => {
                        attach_seeded_book_infohash(&mut item.doc, &entry);
                        local_books_seeded += 1;
                    }
                    Err(err) => {
                        ingested.warnings.push(format!(
                            "Could not promote '{}' to Hot v2 seeder: {err}",
                            local_path.display()
                        ));
                    }
                }
            }
        }

        let sequence = resolve_next_sequence(
            req.sequence_override,
            existing_profile.as_ref().map(|p| p.last_sequence).unwrap_or(0),
            &site_dir,
            normalized_mirror.as_deref(),
            socks5_proxy.as_deref(),
        );

        let mut nostr_relays: Vec<String> = req
            .nostr_relays
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if req.announce_nostr && nostr_relays.is_empty() {
            nostr_relays = self
                .nostr_relays
                .lock()
                .unwrap()
                .relays
                .iter()
                .filter(|r| r.enabled && r.directory_enabled)
                .map(|r| r.url.clone())
                .collect();
        }

        let trust_priority = req
            .trust_priority
            .unwrap_or_else(default_publish_trust_priority)
            .clamp(1, 100);

        let docs: Vec<CatalogDocument> = ingested.books.iter().map(|b| b.doc.clone()).collect();
        let assembled_res = compile_sign_and_assemble_site_with_rpk(
            &docs,
            &keypair,
            &clean_name,
            req.description.as_deref(),
            req.maintainer.as_deref(),
            &slug,
            sequence,
            trust_priority,
            normalized_mirror.as_deref(),
            &nostr_relays,
            &req.recommend_invites,
            req.build_torrent,
            req.build_offline_sqlite,
            &site_dir,
            rpk_bundle.as_ref(),
        );
        if rpk_staging_dir.exists() {
            let _ = fs::remove_dir_all(&rpk_staging_dir);
        }
        let assembled = assembled_res?;

        let profile = PublishedShardProfile {
            slug: slug.clone(),
            name: clean_name.clone(),
            description: req
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            maintainer: req
                .maintainer
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            pkarr_uri: assembled.pkarr_uri.clone(),
            key_path: key_path.clone(),
            last_sequence: sequence,
            mirror_url: normalized_mirror.clone(),
            output_dir: assembled.site_dir.clone(),
            last_invite_uri: assembled.invite_uri.clone(),
            last_published_at: assembled.published_at,
            last_doc_count: docs.len(),
            last_chunk_count: assembled.chunk_count,
            last_index_bytes: assembled.total_index_bytes,
        };
        save_publisher_profile(&self.data_dir, &profile)?;

        let mut subscribed_locally = false;
        if req.subscribe_locally {
            let mirror_urls = normalized_mirror.clone().into_iter().collect::<Vec<_>>();
            self.upsert_curator(
                clean_name.clone(),
                assembled.policy.clone(),
                trust_priority,
                Some(assembled.catalog_dir.clone()),
                nostr_relays.clone(),
                mirror_urls,
                Some(assembled.signed_manifest.clone()),
            )?;
            self.shard_cache.lock().unwrap().clear();
            subscribed_locally = true;
        }

        let mut nostr_publish = None;
        if req.announce_nostr {
            let publish_outcome = if subscribed_locally {
                self.publish_curator_to_nostr(&clean_name, profile.description.clone())
            } else {
                let invite = CuratorInvite {
                    alias: clean_name.clone(),
                    governance: assembled.policy.clone(),
                    description: profile.description.clone(),
                    trust_priority,
                    dht_salt: BEP44_DEFAULT_SALT.to_owned(),
                    nostr_relays: nostr_relays.clone(),
                    mirror_urls: normalized_mirror.clone().into_iter().collect(),
                    local_shard_dir: None,
                };
                NostrIdentityStore::load_or_generate(&self.nostr_identity_path)
                    .and_then(|id| id.secret_key_bytes())
                    .and_then(|sk| {
                        let relays = self.nostr_relays.lock().unwrap().relays.clone();
                        publish_curator_to_nostr_directory(
                            &sk,
                            &invite,
                            &relays,
                            socks5_proxy.as_deref(),
                            Duration::from_secs(8),
                        )
                    })
            };
            match publish_outcome {
                Ok(report) => nostr_publish = Some(report),
                Err(err) => {
                    ingested
                        .warnings
                        .push(format!("Nostr announcement skipped/failed: {err}"));
                }
            }
        }

        info!(
            slug = %slug,
            curator = %clean_name,
            sequence = sequence,
            docs = docs.len(),
            seeded = local_books_seeded,
            site_dir = %assembled.site_dir.display(),
            "published signed curator shard"
        );

        Ok(PublishShardResult {
            profile,
            sequence,
            pkarr_uri: assembled.pkarr_uri,
            invite_uri: assembled.invite_uri,
            base_manifest_sha256: assembled.base_manifest_sha256,
            shard_bt2_uri: assembled.shard_bt2_uri,
            total_documents: docs.len(),
            duplicates_merged: ingested.duplicates_merged,
            chunk_count: assembled.chunk_count,
            total_index_bytes: assembled.total_index_bytes,
            site_dir: assembled.site_dir,
            catalog_dir: assembled.catalog_dir,
            index_html_path: assembled.index_html_path,
            root_manifest_path: assembled.root_manifest_path,
            pack_path: assembled.pack_path,
            shard_torrent_path: assembled.shard_torrent_path,
            offline_sqlite_path: assembled.offline_sqlite_path,
            library_pin_command: assembled.library_pin_command,
            local_books_seeded,
            subscribed_locally,
            nostr_publish,
            rpk_summary: assembled.rpk_summary,
            warnings: ingested.warnings,
        })
    }
}

fn sanitize_shard_slug(alias: &str) -> String {
    let mut out = String::new();
    for ch in alias.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "swarm-feed".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn infer_format_from_swarm_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".fb2.zip") {
        return "fb2".to_owned();
    }
    if lower.ends_with(".rbook") {
        return "rbk".to_owned();
    }
    for ext in [
        "rbk", "rpk", "epub", "pdf", "fb2", "djvu", "mobi", "azw3", "cbz", "cbr", "txt", "zip",
        "tar",
    ] {
        if lower.ends_with(&format!(".{ext}")) {
            return ext.to_owned();
        }
    }
    "torrent".to_owned()
}

fn swarm_entry_to_catalog_doc(
    entry: &SwarmTrackerEntry,
    source_alias: &str,
) -> Option<CatalogDocument> {
    let primary_ih = entry.primary_infohash()?;
    let format = infer_format_from_swarm_name(&entry.name);
    let retrieval_json = if !entry.trackers.is_empty() || entry.seeders.is_some() {
        Some(
            serde_json::json!({
                "kind": "swarm_tracker_hint",
                "trackers": entry.trackers,
                "seeders": entry.seeders,
                "leechers": entry.leechers,
                "group": entry.group,
            })
            .to_string(),
        )
    } else {
        None
    };

    let demand_score = match entry.seeders {
        Some(s) => (100.0 / (1.0 + s as f64)).max(1.0),
        None => 20.0,
    };

    Some(CatalogDocument {
        work_cluster_id: format!("swarm:{primary_ih}"),
        title: entry.name.clone(),
        author: entry.group.clone().or_else(|| Some(source_alias.to_owned())),
        isbn13: None,
        doi: None,
        language: None,
        format,
        year: None,
        is_stem: false,
        filesize: entry.size_bytes,
        demand_score,
        file_sha256: None,
        file_md5: None,
        bt2_merkle_root: None,
        v1_infohash: entry.infohash_v1.clone(),
        v2_infohash: entry.infohash_v2.clone(),
        collection_name: entry.group.clone().or_else(|| Some(source_alias.to_owned())),
        oa_pdf_url: entry.web_seeds.first().cloned(),
        retrieval_json,
    })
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

fn fallback_title_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported Book")
        .replace(['_', '-'], " ")
}

fn derive_manifest_and_mirror_base(raw_url: &str) -> (String, String) {
    let trimmed = raw_url.trim().trim_end_matches('/');
    if trimmed.to_ascii_lowercase().ends_with(".json") {
        let base = trimmed
            .rsplit_once('/')
            .map(|(prefix, _)| prefix.to_owned())
            .unwrap_or_else(|| trimmed.to_owned());
        (trimmed.to_owned(), base)
    } else {
        (format!("{trimmed}/root_manifest.json"), trimmed.to_owned())
    }
}

fn ensure_verified_index_manifest(
    dest_path: &Path,
    expected_sha256: &str,
    mirror_bases: &[String],
    rel_path: &str,
    socks5_proxy: Option<&str>,
) -> Result<(), ReaderCoreError> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if dest_path.is_file() {
        if let Ok(existing) = fs::read(dest_path) {
            let actual = hex::encode(Sha256::digest(&existing));
            if actual == expected {
                return Ok(());
            }
        }
    }

    let mut last_err = None;
    for base in mirror_bases {
        let url = format!("{}/{}", base.trim_end_matches('/'), rel_path.trim_start_matches('/'));
        match fetch_url_bytes(
            &url,
            socks5_proxy,
            Duration::from_secs(20),
            MAX_INDEX_MANIFEST_BYTES,
            Some("application/json"),
        ) {
            Ok(bytes) => {
                let actual = hex::encode(Sha256::digest(&bytes));
                if actual != expected {
                    warn!(
                        url = %url,
                        expected = %expected,
                        actual = %actual,
                        "mirror served index_manifest.json with mismatched SHA-256; rejecting"
                    );
                    last_err = Some(ReaderCoreError::InvalidRequest(format!(
                        "index_manifest.json SHA-256 mismatch from '{url}': expected {expected}, got {actual}"
                    )));
                    continue;
                }
                if let Some(parent) = dest_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let tmp = dest_path.with_extension("json.tmp");
                fs::write(&tmp, &bytes)?;
                fs::rename(&tmp, dest_path)?;
                return Ok(());
            }
            Err(err) => {
                warn!(url = %url, %err, "failed downloading remote index_manifest.json");
                last_err = Some(err.into());
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        ReaderCoreError::InvalidRequest(format!(
            "could not download verified '{rel_path}' from any mirror"
        ))
    }))
}

fn collect_matching_trackers(
    sources: &[WorkMirrorSource],
    retrieval_json: Option<&str>,
    v2_infohash: Option<&str>,
    v1_infohash: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    for m in sources {
        let matches = (v2_infohash.is_some() && m.v2_infohash.as_deref() == v2_infohash)
            || (v1_infohash.is_some() && m.v1_infohash.as_deref() == v1_infohash);
        if matches {
            for tr in &m.trackers {
                let clean = tr.trim();
                if !clean.is_empty() && !out.iter().any(|existing| existing == clean) {
                    out.push(clean.to_owned());
                }
            }
        }
    }
    if let Some(raw) = retrieval_json {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
            if let Some(arr) = val.get("trackers").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(clean) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if !out.iter().any(|existing| existing == clean) {
                            out.push(clean.to_owned());
                        }
                    }
                }
            }
        }
    }
    out
}

fn build_v2_magnet_uri(raw: &str, oa_web_seed: Option<&str>, trackers: &[String]) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut uri = if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        trimmed.to_owned()
    } else {
        let hex_hash = trimmed
            .strip_prefix("urn:btmh:1220")
            .or_else(|| trimmed.strip_prefix("btmh:1220"))
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        if hex_hash.len() != 64 || !hex_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        format!("magnet:?xt=urn:btmh:1220{hex_hash}")
    };
    if let Some(ws) = oa_web_seed.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&ws=");
        uri.push_str(&percent_encode_query_value(ws));
    }
    for tr in trackers.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).take(12) {
        uri.push_str("&tr=");
        uri.push_str(&percent_encode_query_value(tr));
    }
    Some(uri)
}

fn build_v1_magnet_uri(raw: &str, oa_web_seed: Option<&str>, trackers: &[String]) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut uri = if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        trimmed.to_owned()
    } else {
        let hex_hash = trimmed
            .strip_prefix("urn:btih:")
            .or_else(|| trimmed.strip_prefix("btih:"))
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        if hex_hash.len() != 40 || !hex_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        format!("magnet:?xt=urn:btih:{hex_hash}")
    };
    if let Some(ws) = oa_web_seed.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&ws=");
        uri.push_str(&percent_encode_query_value(ws));
    }
    for tr in trackers.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).take(12) {
        uri.push_str("&tr=");
        uri.push_str(&percent_encode_query_value(tr));
    }
    Some(uri)
}

fn percent_encode_query_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn verify_optional_sha256(bytes: &[u8], expected_sha256: Option<&str>) -> Result<(), ReaderCoreError> {
    if let Some(expected) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        let actual = hex::encode(Sha256::digest(bytes));
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "SHA-256 verification failed: expected {expected}, got {actual}"
            )));
        }
    }
    Ok(())
}

fn validate_book_magic_header(
    bytes: &[u8],
    expected_format: &str,
    url: &str,
) -> Result<(), ReaderCoreError> {
    let fmt = expected_format.trim().to_ascii_lowercase();
    if (fmt == "rbk" || fmt == "rbook") && !is_rbk_bytes(bytes) {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid canonical Raivo Book (.rbk) document"
        )));
    }
    if fmt == "pdf" && !bytes.starts_with(b"%PDF-") {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid PDF document"
        )));
    }
    if (fmt == "epub" || fmt == "cbz") && !bytes.starts_with(b"PK\x03\x04") {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid {} archive",
            fmt.to_uppercase()
        )));
    }
    if fmt == "djvu" && !bytes.starts_with(b"AT&TFORM") {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid DjVu document"
        )));
    }
    if fmt == "cbr" && !bytes.starts_with(b"Rar!") {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid CBR (RAR) archive"
        )));
    }
    if (fmt == "fb2" || fmt == "fb2.zip") && !bytes.starts_with(b"PK\x03\x04") {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
        if !head.contains("<fictionbook") && !head.contains("<?xml") {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "open-access URL '{url}' did not return a valid FictionBook (.fb2) document"
            )));
        }
    }
    if (fmt == "mobi" || fmt == "azw3") && bytes.len() >= 68 {
        let ident = &bytes[60..68];
        if ident != b"BOOKMOBI" && ident != b"TEXtREAd" {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(128)]).to_ascii_lowercase();
            if head.contains("<html") || head.contains("<!doctype html") {
                return Err(ReaderCoreError::DownloadFailed(format!(
                    "open-access URL '{url}' returned an HTML page instead of a {} ebook",
                    fmt.to_uppercase()
                )));
            }
        }
    }
    Ok(())
}

fn collect_regular_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ReaderCoreError> {
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_file() {
            out.push(p);
        } else if p.is_dir() {
            collect_regular_files(&p, out)?;
        }
    }
    Ok(())
}

fn find_best_downloaded_file(
    dir: &Path,
    expected_sha256: Option<&str>,
    expected_format: &str,
) -> Result<PathBuf, ReaderCoreError> {
    let mut files = Vec::new();
    collect_regular_files(dir, &mut files)?;
    if files.is_empty() {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "no downloaded file found under {}",
            dir.display()
        )));
    }
    if files.len() == 1 {
        return Ok(files.remove(0));
    }

    if let Some(target_sha) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        for p in &files {
            if let Ok(bytes) = fs::read(p) {
                let actual = hex::encode(Sha256::digest(&bytes));
                if actual.eq_ignore_ascii_case(target_sha) {
                    return Ok(p.clone());
                }
            }
        }
    }

    let wanted_ext = expected_format.trim().trim_start_matches('.').to_ascii_lowercase();
    if !wanted_ext.is_empty() {
        let mut ext_matches: Vec<(u64, PathBuf)> = files
            .iter()
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case(&wanted_ext))
                    .unwrap_or(false)
            })
            .map(|p| (fs::metadata(p).map(|m| m.len()).unwrap_or(0), p.clone()))
            .collect();
        ext_matches.sort_by_key(|a| std::cmp::Reverse(a.0));
        if let Some((_, best)) = ext_matches.into_iter().next() {
            return Ok(best);
        }
    }

    files.sort_by(|a, b| {
        let la = fs::metadata(a).map(|m| m.len()).unwrap_or(0);
        let lb = fs::metadata(b).map(|m| m.len()).unwrap_or(0);
        lb.cmp(&la)
    });
    Ok(files.remove(0))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug)]
struct EngineCodecHttpFetcher {
    socks5_proxy: Option<String>,
    blocked_reason: Option<String>,
}

impl CodecHttpFetcher for EngineCodecHttpFetcher {
    fn fetch_url(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        if let Some(ref reason) = self.blocked_reason {
            return Err(reason.clone());
        }
        fetch_url_bytes(
            url,
            self.socks5_proxy.as_deref(),
            Duration::from_secs(60),
            max_bytes,
            Some("application/octet-stream"),
        )
        .map_err(|e| e.to_string())
    }
}

fn normalize_sha256_hex(raw: &str, field: &str) -> Result<String, ReaderCoreError> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.len() != 64 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "{field} must be a 64-character hex SHA-256 digest"
        )));
    }
    Ok(clean)
}

fn push_mirror_root_variants(out: &mut Vec<String>, base: &str) {
    let clean = base.trim().trim_end_matches('/').to_owned();
    if clean.is_empty() {
        return;
    }
    if !out.iter().any(|u| u == &clean) {
        out.push(clean.clone());
    }
    if let Some(parent) = clean.strip_suffix("/catalog") {
        if (parent.starts_with("http://") || parent.starts_with("https://"))
            && parent.len() > "https://".len()
            && !out.iter().any(|u| u == parent)
        {
            out.push(parent.to_owned());
        }
    }
}

fn normalize_infohash_token(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    trimmed
        .strip_prefix("urn:btmh:1220")
        .or_else(|| trimmed.strip_prefix("btmh:1220"))
        .or_else(|| trimmed.strip_prefix("urn:btih:"))
        .or_else(|| trimmed.strip_prefix("btih:"))
        .unwrap_or(&trimmed)
        .to_owned()
}

fn save_cached_tier3_file(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
) -> Result<PathBuf, ReaderCoreError> {
    fs::create_dir_all(dir)?;
    let dest = dir.join(filename);
    let tmp = dir.join(format!("{filename}.tmp"));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

fn build_facsimile_page_response(
    page_number: u32,
    print_label: Option<String>,
    confidence: Option<u8>,
    reason: Option<String>,
    bytes: &[u8],
    source_tier: &str,
) -> Result<FetchedFacsimilePage, ReaderCoreError> {
    if bytes.is_empty() {
        return Err(ReaderCoreError::DownloadFailed(
            "empty Tier 3 facsimile payload".into(),
        ));
    }
    let (mime_type, _) =
        infer_asset_mime_and_kind(bytes, None, Some(AssetKind::Other));
    let kind = if mime_type == "application/pdf" {
        "pdf"
    } else if mime_type.starts_with("image/") {
        "image"
    } else {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "unrecognized Tier 3 facsimile content type '{mime_type}'"
        )));
    };
    Ok(FetchedFacsimilePage {
        page_number,
        print_label,
        confidence,
        reason,
        kind: kind.to_owned(),
        mime_type,
        byte_len: bytes.len() as u64,
        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        source_tier: source_tier.to_owned(),
    })
}

fn extract_facsimile_from_container_bytes(
    bytes: &[u8],
    page_number: u32,
    print_label: Option<String>,
    confidence: Option<u8>,
    reason: Option<String>,
    source_tier: &str,
    cache_dir: Option<&Path>,
) -> Result<FetchedFacsimilePage, ReaderCoreError> {
    if bytes.starts_with(b"PK\x03\x04") {
        if let Some(dir) = cache_dir {
            let _ = save_cached_tier3_file(dir, "source.cbz", bytes);
        }
        let page = read_cbz_page_bytes(bytes, (page_number - 1) as usize)?;
        let decoded_len = base64::engine::general_purpose::STANDARD
            .decode(&page.data_base64)
            .map(|b| b.len() as u64)
            .unwrap_or(0);
        return Ok(FetchedFacsimilePage {
            page_number,
            print_label,
            confidence,
            reason,
            kind: "image".to_owned(),
            mime_type: page.mime_type,
            data_base64: page.data_base64,
            byte_len: decoded_len,
            source_tier: source_tier.to_owned(),
        });
    }
    if bytes.starts_with(b"%PDF-") {
        if let Some(dir) = cache_dir {
            let _ = save_cached_tier3_file(dir, "source.pdf", bytes);
        }
        return build_facsimile_page_response(
            page_number,
            print_label,
            confidence,
            reason,
            bytes,
            source_tier,
        );
    }
    let resp = build_facsimile_page_response(
        page_number,
        print_label,
        confidence,
        reason,
        bytes,
        source_tier,
    )?;
    if let Some(dir) = cache_dir {
        let ext = ext_for_asset_mime(&resp.mime_type);
        let _ = save_cached_tier3_file(dir, &format!("page_{page_number}.{ext}"), bytes);
    }
    Ok(resp)
}

/// Extracts sanitized candidate relative pack filenames from a [`ContainerOffsetRecord`]
/// (preferring `torrent_file_path`, its basename, and `torrent_name`) while rejecting path traversal.
fn collect_container_rel_names(record: &ContainerOffsetRecord) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_clean = |raw: &str| {
        let trimmed = raw.trim().trim_start_matches('/').replace('\\', "/");
        if trimmed.is_empty()
            || trimmed.contains("..")
            || trimmed.starts_with('/')
            || trimmed.contains(':')
        {
            return;
        }
        if !out.iter().any(|existing| existing == &trimmed) {
            out.push(trimmed);
        }
    };

    push_clean(&record.torrent_file_path);
    if let Some(base) = Path::new(&record.torrent_file_path)
        .file_name()
        .and_then(|s| s.to_str())
    {
        push_clean(base);
    }
    push_clean(&record.torrent_name);
    out
}

/// Deserializes a `CatalogDocument.retrieval_json` payload into a full [`ContainerOffsetRecord`],
/// supporting BOTH:
/// 1. Full serialized `ContainerOffsetRecord` JSON (emitted directly by Publisher Studio & `core-distiller`), AND
/// 2. Compact Parquet-compiled JSON emitted by `index-compiler`'s `load_documents_from_parquet`
///    (integer `container_type` / `compression_flag`, `piece_sha1_hex`, inheriting digests from `doc`).
fn parse_retrieval_record(doc: &CatalogDocument) -> Option<ContainerOffsetRecord> {
    let raw = doc.retrieval_json.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(full) = serde_json::from_str::<ContainerOffsetRecord>(raw) {
        return Some(full);
    }

    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let ctype_code = obj.get("container_type").and_then(|v| v.as_u64())? as u8;
    let container_type = ContainerType::try_from_u8(ctype_code).ok()?;
    let cflag_code = obj
        .get("compression_flag")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u8;
    let compression_flag = CompressionFlag::try_from_u8(cflag_code).ok()?;

    let piece_length = obj.get("piece_length").and_then(|v| v.as_u64())? as u32;
    let start_piece = obj.get("start_piece").and_then(|v| v.as_u64())? as u32;
    let end_piece = obj.get("end_piece").and_then(|v| v.as_u64())? as u32;
    let global_byte_offset = obj.get("global_byte_offset").and_then(|v| v.as_u64())?;
    let byte_length = obj.get("byte_length").and_then(|v| v.as_u64())?;
    if piece_length == 0 || byte_length == 0 {
        return None;
    }
    let intra_piece_offset = obj
        .get("intra_piece_offset")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| global_byte_offset % u64::from(piece_length)) as u32;
    let uncompressed_length = obj
        .get("uncompressed_length")
        .and_then(|v| v.as_u64())
        .unwrap_or(doc.filesize);
    let torrent_total_length = obj
        .get("torrent_total_length")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let raw_compression_method = obj
        .get("raw_compression_method")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u16;
    let crc32 = obj.get("crc32").and_then(|v| v.as_u64()).map(|n| n as u32);
    let container_byte_offset = obj
        .get("container_byte_offset")
        .and_then(|v| v.as_u64())
        .unwrap_or(global_byte_offset);
    let local_header_offset = obj.get("local_header_offset").and_then(|v| v.as_u64());

    let mut piece_sha1_list: Vec<[u8; 20]> = Vec::new();
    if let Some(hex_str) = obj.get("piece_sha1_hex").and_then(|v| v.as_str()) {
        if let Ok(raw_bytes) = hex::decode(hex_str.trim()) {
            let (chunks, _) = raw_bytes.as_chunks::<20>();
            piece_sha1_list.extend_from_slice(chunks);
        }
    }

    let file_sha256 = obj
        .get("file_sha256")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| doc.file_sha256.clone());

    Some(ContainerOffsetRecord {
        v1_infohash: obj
            .get("v1_infohash")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| doc.v1_infohash.clone()),
        v2_infohash: obj
            .get("v2_infohash")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| doc.v2_infohash.clone()),
        torrent_name: obj
            .get("torrent_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned(),
        torrent_file_index: obj
            .get("torrent_file_index")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0),
        torrent_file_path: obj
            .get("torrent_file_path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned(),
        inner_path: obj
            .get("inner_path")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        container_type,
        file_sha256,
        file_md5: obj
            .get("file_md5")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| doc.file_md5.clone()),
        bt2_merkle_root: obj
            .get("bt2_merkle_root")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| doc.bt2_merkle_root.clone()),
        piece_length,
        torrent_total_length,
        start_piece,
        end_piece,
        piece_sha1_list,
        global_byte_offset,
        intra_piece_offset,
        container_byte_offset,
        byte_length,
        uncompressed_length,
        compression_flag,
        raw_compression_method,
        crc32,
        local_header_offset,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
    use libtorrent_bridge::{create_torrent, loopback_session_config};
    use manifest::{CuratorKeypair, RecommendedCurator, RootManifestPayload, MANIFEST_SCHEMA_VERSION};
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
                fallback_sources: vec![],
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
                total_chapters: Some(2),
                total_pages: None,
                progress_percent: None,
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

    /// Proves zero-backend remote curator search & 1-click open-access book promotion:
    /// 1. Compiles a chunked Tantivy shard + signs `root_manifest.json` (with a Web-of-Trust rec).
    /// 2. Serves static `/catalog/` + open-access `/ebooks/pride.epub` over loopback HTTP.
    /// 3. Subscribes `ReaderEngine` with ONLY the curator public key + mirror URL (no local shard).
    /// 4. Verifies Ed25519 signature, SHA-256 index verification, cached LRU repeat queries,
    ///    persistent disk cache on engine restart, Web-of-Trust discovery, and 1-click open-access
    ///    download -> automatic Hot BT v2 promotion -> instant work_cluster_id cache hit!
    #[test]
    fn remote_http_curator_sync_search_and_open_access_download_promotes_to_hot_v2() {
        let tmp = tempdir().unwrap();
        let mirror_root = tmp.path().join("static_mirror");
        let catalog_dir = mirror_root.join("catalog");
        let ebooks_dir = mirror_root.join("ebooks");
        let app_dir = tmp.path().join("reader_remote_app");
        fs::create_dir_all(&catalog_dir).unwrap();
        fs::create_dir_all(&ebooks_dir).unwrap();

        // Bind ephemeral HTTP server first so we know exact port for oa_pdf_url
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "Pride and Prejudice",
            "Jane Austen",
            &[(
                "Chapter 1",
                "<p>It is a truth universally acknowledged, that a single man in possession of a good fortune, must be in want of a wife.</p>",
            )],
        );
        let expected_sha = hex::encode(Sha256::digest(&epub_bytes));
        fs::write(ebooks_dir.join("1342.epub"), &epub_bytes).unwrap();

        let oa_url = format!("http://{addr}/ebooks/1342.epub");
        let doc = CatalogDocument {
            work_cluster_id: "pg:1342".into(),
            title: "Pride and Prejudice".into(),
            author: Some("Jane Austen".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1813),
            is_stem: false,
            filesize: epub_bytes.len() as u64,
            demand_score: 120.0,
            file_sha256: None, // Open-access upstream catalog doesn't pre-know file SHA-256
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("project-gutenberg".into()),
            oa_pdf_url: Some(oa_url),
            retrieval_json: None,
        };

        compile_tantivy_shard(
            &[doc],
            &catalog_dir,
            &ShardCompileOptions {
                shard_id: "starter-pd-v1".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        let idx_bytes = fs::read(catalog_dir.join("index_manifest.json")).unwrap();
        let idx_sha = hex::encode(Sha256::digest(&idx_bytes));

        let kp = CuratorKeypair::generate().unwrap();
        let sibling_kp = CuratorKeypair::generate().unwrap();
        let payload = RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey: kp.pkarr_uri(),
            curator_name: "Public-Domain Starter".into(),
            sequence: 1,
            timestamp: 1_797_724_800,
            base_index_bt2: format!("btmh:1220{}", "1".repeat(64)),
            base_manifest_sha256: idx_sha.clone(),
            delta_segments: vec![],
            offline_sqlite_bt2: None,
            bootstrap_relays: vec![format!("http://{addr}/catalog")],
            key_rotation: None,
            recommended_curators: vec![RecommendedCurator {
                alias: "Open Physics Preprints".into(),
                governance: GovernancePolicy::single_key(&sibling_kp.public_key_bytes()),
                description: Some("Vouched open-access STEM preprints".into()),
                suggested_priority: 80,
                nostr_relays: vec![],
                mirror_urls: vec![],
                local_shard_dir: None,
            }],
            codec_artifacts: vec![],
        };
        let signed = SignedRootManifest::sign_new(payload, &kp).unwrap();
        signed.save_json(&catalog_dir.join("root_manifest.json")).unwrap();

        // Spawn tiny static file server serving mirror_root
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let root_clone = mirror_root.clone();
        let server = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .trim_start_matches('/');
                            let target = root_clone.join(path);
                            if target.is_file() {
                                let body = fs::read(&target).unwrap_or_default();
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(&body);
                            } else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        // Subscribe with ONLY public key + remote mirror URL (no local_shard_dir!)
        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        engine
            .upsert_curator(
                "Public-Domain Starter".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                75,
                None,
                vec![],
                vec![format!("http://{addr}/catalog")],
                None,
            )
            .unwrap();

        // 1. Remote search auto-syncs signed manifest, verifies SHA-256, and fetches chunks over HTTP
        let first = engine
            .search(ReaderSearchRequest {
                text: "Pride Prejudice".into(),
                format: Some("epub".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(first.curators_queried, 1);
        assert_eq!(first.hits.len(), 1);
        assert_eq!(first.hits[0].doc.work_cluster_id, "pg:1342");
        assert!(first.telemetry.remote_fetches > 0);

        // 2. Web-of-Trust recommendation from verified remote manifest is now populated!
        let recs = engine.list_recommended_curators();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].alias, "Open Physics Preprints");

        // 3. Repeat search served 100% from in-memory LRU cache (0 extra remote fetches)
        let second = engine
            .search(ReaderSearchRequest {
                text: "Austen".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(second.hits.len(), 1);
        assert_eq!(
            second.telemetry.remote_fetches,
            first.telemetry.remote_fetches
        );

        // 4. 1-click download fetches open-access EPUB and promotes to Hot BT v2!
        let hit_doc = first.hits[0].doc.clone();
        let dl = engine
            .download_book_blocking(DownloadRequest {
                doc: hit_doc.clone(),
                hot_v2_torrent_path: None,
                hot_peers: vec![],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: vec![],
            })
            .unwrap();
        assert_eq!(dl.state, DownloadState::Completed);
        assert_eq!(dl.source_tier.as_deref(), Some("open-access-promoted"));
        let book = dl.completed_book.unwrap();
        assert_eq!(book.file_sha256, expected_sha);
        assert!(book.v2_infohash.is_some());

        // 5. Re-clicking download hits local rolling cache immediately by work_cluster_id!
        let cached_dl = engine
            .download_book_blocking(DownloadRequest {
                doc: hit_doc,
                hot_v2_torrent_path: None,
                hot_peers: vec![],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: vec![],
            })
            .unwrap();
        assert_eq!(cached_dl.source_tier.as_deref(), Some("local-cache"));

        // 6. Native EPUB reader parses the promoted open-access EPUB cleanly
        let parsed = engine.open_epub_book(&expected_sha).unwrap();
        assert_eq!(parsed.title, "Pride and Prejudice");
        assert!(parsed.chapters[0].body_html.contains("universally acknowledged"));

        // 7. Stop HTTP mirror completely and restart ReaderEngine -> persistent disk chunk cache works offline!
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        drop(engine);

        let offline_engine = ReaderEngine::open(&app_dir, true).unwrap();
        let offline_resp = offline_engine
            .search(ReaderSearchRequest {
                text: "Pride Prejudice".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(offline_resp.hits.len(), 1);
        assert_eq!(offline_resp.telemetry.remote_fetches, 0);
        assert!(offline_resp.telemetry.disk_cache_hits > 0);
    }

    /// Proves connecting an existing legacy BitTorrent v1 torrent purely via its 40-char `v1_infohash`
    /// magnet link (no `.torrent` file, no `retrieval_json`, no HTTPS URL) and auto-promoting it into
    /// a standalone Hot BitTorrent v2 swarm!
    #[test]
    fn existing_legacy_v1_magnet_download_and_hot_v2_promotion() {
        let tmp = tempdir().unwrap();
        let origin_dir = tmp.path().join("legacy_v1_seed");
        let app_dir = tmp.path().join("reader_magnet_app");
        fs::create_dir_all(&origin_dir).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "On the Origin of Species",
            "Charles Darwin",
            &[("Chapter 1", "<p>Variation under domestication.</p>")],
        );
        let epub_sha = hex::encode(Sha256::digest(&epub_bytes));
        let epub_path = origin_dir.join("origin.epub");
        fs::write(&epub_path, &epub_bytes).unwrap();

        // Create a hybrid (v1+v2) torrent so libtorrent serves an authentic 40-hex v1_infohash!
        let created = create_torrent(&epub_path, 16_384, false, vec![], "legacy-v1-book").unwrap();
        assert_eq!(created.v1_infohash.len(), 40);

        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let sh = seeder
            .add_torrent_bytes(&created.torrent_bytes, &origin_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(sh, Duration::from_secs(5)).unwrap();

        let doc = CatalogDocument {
            work_cluster_id: "legacy:darwin-1859".into(),
            title: "On the Origin of Species".into(),
            author: Some("Charles Darwin".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1859),
            is_stem: false,
            filesize: epub_bytes.len() as u64,
            demand_score: 99.0,
            file_sha256: Some(epub_sha.clone()),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: Some(created.v1_infohash.clone()),
            v2_infohash: None,
            collection_name: Some("legacy-community-torrents".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        };

        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        let dl = engine
            .download_book_blocking(DownloadRequest {
                doc,
                hot_v2_torrent_path: None,
                hot_peers: vec![],
                cold_peers: vec![format!("127.0.0.1:{}", seeder.listen_port())],
                cold_torrent_path: None,
                fallback_sources: vec![],
            })
            .unwrap();

        assert_eq!(dl.state, DownloadState::Completed);
        assert_eq!(dl.source_tier.as_deref(), Some("legacy-v1-magnet"));
        let book = dl.completed_book.unwrap();
        assert_eq!(book.file_sha256, epub_sha);
        assert!(book.v2_infohash.is_some());
        assert!(book.v2_torrent_path.as_ref().is_some_and(|p| p.is_file()));
    }

    /// Proves end-to-end external OPDS 1.2 subscription + multi-source work merging across a
    /// signed local Curator shard and an external OPDS library, plus automatic Tier 6 fallback
    /// (including 1-hop OPDS entry link resolution + Basic Auth) promoting into Hot BT v2!
    #[test]
    fn opds_and_curator_multi_source_merge_and_fallback_download_promotes_to_hot_v2() {
        let tmp = tempdir().unwrap();
        let shard_dir = tmp.path().join("curator_shard");
        let app_dir = tmp.path().join("reader_opds_app");
        fs::create_dir_all(&shard_dir).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "Frankenstein",
            "Mary Wollstonecraft Shelley",
            &[("Letter 1", "<p>You will rejoice to hear that no disaster has accompanied the commencement of an enterprise.</p>")],
        );
        let expected_sha = hex::encode(Sha256::digest(&epub_bytes));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        // Curator record intentionally points at a dead 404 primary URL so download MUST cascade to the OPDS mirror!
        let curator_doc = CatalogDocument {
            work_cluster_id: "pg:84".into(),
            title: "Frankenstein; or, The Modern Prometheus".into(),
            author: Some("Shelley, Mary Wollstonecraft, 1797-1851".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1818),
            is_stem: false,
            filesize: epub_bytes.len() as u64,
            demand_score: 110.0,
            file_sha256: None,
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("project-gutenberg".into()),
            oa_pdf_url: Some(format!("http://{addr}/dead-mirror-404.epub")),
            retrieval_json: None,
        };
        compile_tantivy_shard(
            &[curator_doc],
            &shard_dir,
            &ShardCompileOptions {
                shard_id: "curator-pd".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let epub_clone = epub_bytes.clone();
        let server = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let authed = req.lines().any(|l| {
                                l.split_once(':')
                                    .map(|(k, v)| {
                                        k.eq_ignore_ascii_case("authorization")
                                            && v.trim() == "Basic cGF0cm9uOnBhc3M="
                                    })
                                    .unwrap_or(false)
                            });
                            let (status, ct, body): (&str, &str, Vec<u8>) = match path {
                                "/opds" if authed => (
                                    "200 OK",
                                    "application/atom+xml",
                                    br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><title>Community OPDS Mirror</title><link rel="search" type="application/atom+xml" href="/opds/search?q={searchTerms}"/></feed>"#.to_vec(),
                                ),
                                p if p.starts_with("/opds/search") && authed => (
                                    "200 OK",
                                    "application/atom+xml",
                                    br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom" xmlns:dc="http://purl.org/dc/terms/"><entry><id>opds:frankenstein</id><title>Frankenstein</title><author><name>Mary Shelley</name></author><dc:language>en</dc:language><dc:issued>1818</dc:issued><link rel="subsection" type="application/atom+xml;profile=opds-catalog" href="/ebooks/84.opds"/></entry></feed>"#.to_vec(),
                                ),
                                "/ebooks/84.opds" if authed => (
                                    "200 OK",
                                    "application/atom+xml",
                                    br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><link rel="http://opds-spec.org/acquisition/open-access" type="application/epub+zip" href="/files/frankenstein.epub"/></feed>"#.to_vec(),
                                ),
                                "/files/frankenstein.epub" if authed => (
                                    "200 OK",
                                    "application/epub+zip",
                                    epub_clone.clone(),
                                ),
                                "/dead-mirror-404.epub" => (
                                    "404 Not Found",
                                    "text/plain",
                                    b"gone".to_vec(),
                                ),
                                _ => ("401 Unauthorized", "text/plain", b"auth required".to_vec()),
                            };
                            let hdr = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(&body);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        let kp = CuratorKeypair::generate().unwrap();
        engine
            .upsert_curator(
                "Raivo Starter".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                75,
                Some(shard_dir),
                vec![],
                vec![],
                None,
            )
            .unwrap();

        let catalogs = engine
            .add_opds_catalog(
                None,
                None,
                format!("http://{addr}/opds"),
                None,
                None,
                Some("patron".into()),
                Some("pass".into()),
            )
            .unwrap();
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0].alias, "Community OPDS Mirror");
        assert!(catalogs[0].has_credentials);

        let search = engine
            .search(ReaderSearchRequest {
                text: "Frankenstein".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.curators_queried, 2);
        assert_eq!(search.hits.len(), 1, "Curator + OPDS must merge into 1 work card");
        let merged_hit = &search.hits[0];
        assert_eq!(merged_hit.sources.len(), 2);
        assert!(merged_hit.curators_vouching.contains(&"Raivo Starter".to_owned()));
        assert!(merged_hit.curators_vouching.contains(&"Community OPDS Mirror".to_owned()));

        // Primary URL is 404 -> cascades to Tier 6d (1-hop OPDS + Basic Auth) and promotes to Hot BT v2!
        let dl = engine
            .download_book_blocking(DownloadRequest {
                doc: merged_hit.doc.clone(),
                hot_v2_torrent_path: None,
                hot_peers: vec![],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: merged_hit.sources.clone(),
            })
            .unwrap();
        assert_eq!(dl.state, DownloadState::Completed);
        assert_eq!(dl.source_tier.as_deref(), Some("opds-promoted"));
        let book = dl.completed_book.unwrap();
        assert_eq!(book.file_sha256, expected_sha);
        assert!(book.v2_infohash.is_some());

        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn nostr_community_directory_nip35_merge_and_p2p_download_promotes_to_hot_v2() {
        use std::io::{BufRead, BufReader};
        use manifest::NostrEvent;
        use sha1::{Digest as _, Sha1};

        fn test_ws_accept(key: &str) -> String {
            let mut s = Sha1::new();
            s.update(key.as_bytes());
            s.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            base64::engine::general_purpose::STANDARD.encode(s.finalize())
        }

        fn send_ws(stream: &mut TcpStream, txt: &str) {
            let payload = txt.as_bytes();
            let mut frame = vec![0x81];
            if payload.len() < 126 {
                frame.push(payload.len() as u8);
            } else if payload.len() <= u16::MAX as usize {
                frame.push(126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            } else {
                frame.push(127);
                frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            }
            frame.extend_from_slice(payload);
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }

        fn read_ws(reader: &mut BufReader<TcpStream>) -> Option<(u8, Vec<u8>)> {
            let mut h2 = [0u8; 2];
            reader.read_exact(&mut h2).ok()?;
            let op = h2[0] & 0x0f;
            let masked = (h2[1] & 0x80) != 0;
            let lc = h2[1] & 0x7f;
            let len = match lc {
                0..=125 => usize::from(lc),
                126 => {
                    let mut b = [0u8; 2];
                    reader.read_exact(&mut b).ok()?;
                    usize::from(u16::from_be_bytes(b))
                }
                127 => {
                    let mut b = [0u8; 8];
                    reader.read_exact(&mut b).ok()?;
                    u64::from_be_bytes(b) as usize
                }
                _ => return None,
            };
            let mask = if masked {
                let mut m = [0u8; 4];
                reader.read_exact(&mut m).ok()?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len];
            reader.read_exact(&mut payload).ok()?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            Some((op, payload))
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let relay_store: Arc<Mutex<Vec<NostrEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let store_clone = Arc::clone(&relay_store);
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let st = Arc::clone(&store_clone);
                thread::spawn(move || {
                    let mut reader = BufReader::new(conn);
                    let mut first = String::new();
                    if reader.read_line(&mut first).is_err() {
                        return;
                    }
                    let mut key = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0
                            || line == "\r\n"
                            || line == "\n"
                        {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                                key = Some(v.trim().to_owned());
                            }
                        }
                    }
                    let Some(ws_key) = key else {
                        let body = r#"{"name":"Loopback Community Relay","supported_nips":[1,11,35,50,78]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/nostr+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes());
                        return;
                    };
                    let accept = test_ws_accept(&ws_key);
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if reader.get_mut().write_all(resp.as_bytes()).is_err() {
                        return;
                    }
                    while let Some((op, pl)) = read_ws(&mut reader) {
                        if op == 0x8 {
                            break;
                        }
                        if op != 0x1 {
                            continue;
                        }
                        let Ok(txt) = String::from_utf8(pl) else { continue };
                        let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&txt) else { continue };
                        match arr.first().and_then(|v| v.as_str()) {
                            Some("EVENT") => {
                                if let Some(ev) = arr.get(1).and_then(|v| serde_json::from_value::<NostrEvent>(v.clone()).ok()) {
                                    let id = ev.id.clone();
                                    st.lock().unwrap().push(ev);
                                    send_ws(reader.get_mut(), &serde_json::json!(["OK", id, true, ""]).to_string());
                                }
                            }
                            Some("REQ") => {
                                let sub = arr.get(1).and_then(|v| v.as_str()).unwrap_or("s");
                                let kinds: Vec<u32> = arr
                                    .get(2)
                                    .and_then(|f| f.get("kinds"))
                                    .and_then(|v| v.as_array())
                                    .map(|ks| ks.iter().filter_map(|x| x.as_u64().map(|n| n as u32)).collect())
                                    .unwrap_or_default();
                                let snap = st.lock().unwrap().clone();
                                for ev in snap {
                                    if !kinds.is_empty() && !kinds.contains(&ev.kind) {
                                        continue;
                                    }
                                    send_ws(reader.get_mut(), &serde_json::json!(["EVENT", sub, ev]).to_string());
                                }
                                send_ws(reader.get_mut(), &serde_json::json!(["EOSE", sub]).to_string());
                            }
                            Some("CLOSE") => break,
                            _ => {}
                        }
                    }
                });
            }
        });
        let relay_url = format!("ws://127.0.0.1:{port}/");

        let tmp = tempdir().unwrap();
        let pub_dir = tmp.path().join("publisher_app");
        let reader_dir = tmp.path().join("reader_app");

        // 1. Publisher imports an EPUB (auto-seeding Hot BitTorrent v2!) + subscribes a curator
        let epub_bytes = build_minimal_epub_bytes(
            "On the Origin of Species",
            "Charles Darwin",
            &[("Chapter I", "<p>Variation under domestication.</p>")],
        );
        let expected_sha = hex::encode(Sha256::digest(&epub_bytes));
        let epub_src = tmp.path().join("origin_of_species.epub");
        fs::write(&epub_src, &epub_bytes).unwrap();

        let publisher = ReaderEngine::open(&pub_dir, true).unwrap();
        let pub_port = publisher.listen_port();
        let imported = publisher
            .import_local_book(
                &epub_src,
                Some("On the Origin of Species".into()),
                Some("Charles Darwin".into()),
                Some("en".into()),
                Some(1859),
            )
            .unwrap();
        assert!(imported.v2_infohash.is_some());

        let kp = CuratorKeypair::generate().unwrap();
        publisher
            .upsert_curator(
                "Darwin Biology Guild".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                82,
                None,
                vec![],
                vec!["https://biology.example.org/catalog".into()],
                None,
            )
            .unwrap();
        publisher
            .add_nostr_relay(None, None, relay_url.clone(), true, true, true, None)
            .unwrap();

        // Publish both the Curator Directory listing (kind: 30078) and the book NIP-35 torrent (kind: 2003)
        let dir_pub = publisher
            .publish_curator_to_nostr("Darwin Biology Guild", Some("Open evolutionary biology library".into()))
            .unwrap();
        assert_eq!(dir_pub.accepted_relays, vec!["Loopback Community Relay"]);

        let book_pub = publisher.publish_book_to_nostr(&imported.file_sha256).unwrap();
        assert_eq!(book_pub.accepted_relays, vec!["Loopback Community Relay"]);

        // 2. Fresh ReaderEngine connects to the same Nostr relay
        let reader = ReaderEngine::open(&reader_dir, true).unwrap();
        let relays = reader
            .add_nostr_relay(None, None, relay_url, true, true, true, None)
            .unwrap();
        assert_eq!(relays.len(), 1);
        assert_eq!(relays[0].alias, "Loopback Community Relay");
        assert!(relays[0].supports_nip50);

        // 3. Discover Community Curator Directory -> verify & subscribe!
        let dir_rep = reader.discover_nostr_directory_curators().unwrap();
        assert_eq!(dir_rep.relays_succeeded, 1);
        assert_eq!(dir_rep.curators.len(), 1);
        assert_eq!(dir_rep.curators[0].invite.alias, "Darwin Biology Guild");
        assert_eq!(dir_rep.curators[0].announced_by_pubkeys, vec![dir_pub.publisher_pubkey]);
        assert!(!dir_rep.curators[0].already_subscribed);

        reader.subscribe_invite(dir_rep.curators[0].invite.clone()).unwrap();
        let dir_rep_after = reader.discover_nostr_directory_curators().unwrap();
        assert!(dir_rep_after.curators[0].already_subscribed);

        // 4. Search in Discover -> finds the NIP-35 book torrent via Nostr relay
        let search = reader
            .search(ReaderSearchRequest {
                text: "Origin of Species".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.hits.len(), 1);
        let hit = &search.hits[0];
        assert_eq!(hit.doc.title, "On the Origin of Species");
        assert_eq!(hit.doc.author.as_deref(), Some("Charles Darwin"));
        assert_eq!(hit.sources[0].source_kind, "nostr");
        assert_eq!(hit.doc.v2_infohash, imported.v2_infohash);

        // 5. 1-Click download over live loopback BitTorrent from publisher -> auto-promoted to Hot v2!
        let dl = reader
            .download_book_blocking(DownloadRequest {
                doc: hit.doc.clone(),
                hot_v2_torrent_path: None,
                hot_peers: vec![format!("127.0.0.1:{pub_port}")],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: hit.sources.clone(),
            })
            .unwrap();
        assert_eq!(dl.state, DownloadState::Completed);
        assert_eq!(dl.source_tier.as_deref(), Some("nostr-bt-promoted"));
        let downloaded_book = dl.completed_book.unwrap();
        assert_eq!(downloaded_book.file_sha256, expected_sha);
        assert!(downloaded_book.seeding_active);
    }

    #[test]
    fn swarm_tracker_preview_import_search_and_pin_catalog_export() {
        let tmp = tempdir().unwrap();
        let engine = ReaderEngine::open(tmp.path(), true).unwrap();

        let feed_json = r#"{
            "torrents": [
                {
                    "name": "quantum_electrodynamics_monograph.pdf",
                    "infohash": "0123456789abcdef0123456789abcdef01234567",
                    "size": "42 MB",
                    "seeders": 2,
                    "group": "open_physics",
                    "trackers": ["udp://tracker.opentrackr.org:1337/announce"]
                },
                {
                    "name": "popular_fiction_pack.zip",
                    "infohash": "fedcba9876543210fedcba9876543210fedcba98",
                    "size": "5 GB",
                    "seeders": 120,
                    "group": "fiction"
                }
            ]
        }"#;

        let filter = SwarmTrackerFilter {
            max_seeders: Some(5),
            sort_rarest_first: true,
            ..Default::default()
        };

        let preview = engine
            .preview_swarm_tracker_input(feed_json, &filter)
            .unwrap();
        assert_eq!(preview.total_parsed, 2);
        assert_eq!(preview.matched_count, 1);
        assert_eq!(preview.endangered_count, 1);
        assert_eq!(preview.total_bytes, 42_000_000);
        assert_eq!(
            preview.sample_entries[0].name,
            "quantum_electrodynamics_monograph.pdf"
        );

        let imported = engine
            .import_swarm_tracker_as_curator(
                "ATor Endangered Physics".into(),
                feed_json,
                &filter,
            )
            .unwrap();
        assert_eq!(imported.entries_imported, 1);
        assert!(imported.shard_dir.join("index_manifest.json").is_file());

        // Immediately searchable in Discover!
        let search = engine
            .search(ReaderSearchRequest {
                text: "quantum electrodynamics".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.hits.len(), 1);
        assert_eq!(
            search.hits[0].doc.v1_infohash.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(search.hits[0].doc.format, "pdf");

        // Export ready-to-run library-pin catalog JSON
        let pin_catalog = engine
            .export_swarm_tracker_pin_catalog(feed_json, &filter)
            .unwrap();
        assert_eq!(pin_catalog.schema_version, 1);
        assert_eq!(pin_catalog.candidates.len(), 1);
        assert_eq!(
            pin_catalog.candidates[0].infohash,
            "0123456789abcdef0123456789abcdef01234567"
        );
    }

    #[test]
    fn ui_locale_persists_and_search_returns_multilingual_dynamic_facets() {
        let tmp = tempdir().unwrap();

        // Persist UI locale atomically and verify it survives engine restart
        {
            let engine = ReaderEngine::open(tmp.path(), true).unwrap();
            assert_eq!(engine.status_snapshot().settings.ui_locale, "auto");
            let updated = engine.set_ui_locale("AR").unwrap();
            assert_eq!(updated.settings.ui_locale, "ar");
        }
        let engine = ReaderEngine::open(tmp.path(), true).unwrap();
        assert_eq!(engine.status_snapshot().settings.ui_locale, "ar");

        // Build a small multilingual local shard and subscribe to it
        let shard_dir = tmp.path().join("intl_curator_shard");
        let docs = vec![
            CatalogDocument {
                work_cluster_id: "intl-es".into(),
                title: "Cien años de soledad".into(),
                author: Some("Gabriel García Márquez".into()),
                isbn13: None,
                doi: None,
                language: Some("spa".into()),
                format: "epub".into(),
                year: Some(1967),
                is_stem: false,
                filesize: 420_000,
                demand_score: 90.0,
                file_sha256: Some("11".repeat(32)),
                file_md5: None,
                bt2_merkle_root: None,
                v1_infohash: None,
                v2_infohash: None,
                collection_name: Some("intl".into()),
                oa_pdf_url: None,
                retrieval_json: None,
            },
            CatalogDocument {
                work_cluster_id: "intl-zh".into(),
                title: "三体全集".into(),
                author: Some("刘慈欣".into()),
                isbn13: None,
                doi: None,
                language: Some("zh-Hans".into()),
                format: "pdf".into(),
                year: Some(2008),
                is_stem: true,
                filesize: 1_200_000,
                demand_score: 95.0,
                file_sha256: Some("22".repeat(32)),
                file_md5: None,
                bt2_merkle_root: None,
                v1_infohash: None,
                v2_infohash: None,
                collection_name: Some("intl".into()),
                oa_pdf_url: None,
                retrieval_json: None,
            },
        ];
        compile_tantivy_shard(
            &docs,
            &shard_dir,
            &ShardCompileOptions {
                shard_id: "intl-base".into(),
                chunk_size: 16_384,
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        let kp = CuratorKeypair::generate().unwrap();
        engine
            .upsert_curator(
                "World Literature".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                90,
                Some(shard_dir),
                vec![],
                vec![],
                None,
            )
            .unwrap();

        // Diacritic-stripped Spanish search succeeds
        let es_res = engine
            .search(ReaderSearchRequest {
                text: "Garcia Marquez".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(es_res.hits.len(), 1);
        assert_eq!(es_res.hits[0].doc.work_cluster_id, "intl-es");
        assert!(es_res.language_facets.iter().any(|b| b.value == "es" && b.count == 1));

        // CJK bigram search succeeds
        let zh_res = engine
            .search(ReaderSearchRequest {
                text: "三体".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(zh_res.hits.len(), 1);
        assert_eq!(zh_res.hits[0].doc.work_cluster_id, "intl-zh");
        assert!(zh_res.language_facets.iter().any(|b| b.value == "zh" && b.count == 1));
        assert!(zh_res.format_facets.iter().any(|b| b.value == "pdf" && b.count == 1));

        // Empty query filtered by language="es" still returns both sibling language facets
        let all_es = engine
            .search(ReaderSearchRequest {
                language: Some("es".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all_es.hits.len(), 1);
        assert_eq!(all_es.language_facets.len(), 2);
    }

    #[test]
    fn turnkey_publish_curator_shard_seeds_subscribes_searches_and_increments_sequence() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("app-data");
        let engine = ReaderEngine::open(&data_dir, true).unwrap();

        // Prepare a folder with a real EPUB book plus a rich inline CSV entry
        let books_dir = tmp.path().join("MyBooks");
        fs::create_dir_all(&books_dir).unwrap();
        let epub_bytes = crate::epub::build_minimal_epub_bytes(
            "The Decentralized Library Handbook",
            "Ada Lovelace",
            &[("Chapter 1", "<p>Every reader can curate and share knowledge.</p>")],
        );
        fs::write(books_dir.join("handbook.epub"), &epub_bytes).unwrap();

        let req = PublishShardRequest {
            name: "Community Science Press".to_owned(),
            description: Some("Open science manuals and handbooks".to_owned()),
            maintainer: Some("Volunteer Editors".to_owned()),
            books_dirs: vec![books_dir.to_string_lossy().into_owned()],
            inline_catalog_text: Some(
                "title,author,year,language,format,url\n\
                 Open Physics Notes,Marie Curie,1911,fr,pdf,https://example.org/physics.pdf\n"
                    .to_owned(),
            ),
            seed_local_books: true,
            build_torrent: true,
            build_offline_sqlite: false,
            subscribe_locally: true,
            announce_nostr: false,
            ..Default::default()
        };

        // 1. Dry-run preview
        let preview = engine.preview_publish_shard(&req).unwrap();
        assert_eq!(preview.total_documents, 2);
        assert_eq!(preview.local_files_count, 1);

        // 2. Publish sequence #1 (seeds local EPUB into Hot v2, signs manifest, subscribes locally)
        let res1 = engine.publish_curator_shard(req.clone()).unwrap();
        assert_eq!(res1.sequence, 1);
        assert_eq!(res1.total_documents, 2);
        assert_eq!(res1.local_books_seeded, 1);
        assert!(res1.subscribed_locally);
        assert!(res1.index_html_path.is_file());
        assert!(res1.root_manifest_path.is_file());
        assert!(res1.pack_path.is_file());
        assert!(res1.shard_torrent_path.as_ref().unwrap().is_file());

        // Discover search finds the published EPUB with its live Hot v2 infohash attached!
        let hits = engine
            .search(ReaderSearchRequest {
                text: "Decentralized Library Handbook".to_owned(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert!(
            hits.hits[0].doc.v2_infohash.is_some(),
            "local EPUB should carry live Hot v2 infohash when seed_local_books is enabled"
        );

        // 3. Re-publish with same curator name: reuses exact Ed25519 keypair & bumps sequence #1 -> #2
        let mut req2 = req;
        req2.inline_catalog_text = Some(
            "title,author,year,language,format,url\n\
             Open Physics Notes,Marie Curie,1911,fr,pdf,https://example.org/physics.pdf\n\
             Principia Mathematica,Isaac Newton,1687,la,pdf,https://example.org/principia.pdf\n"
                .to_owned(),
        );
        let res2 = engine.publish_curator_shard(req2).unwrap();
        assert_eq!(res2.sequence, 2);
        assert_eq!(res2.pkarr_uri, res1.pkarr_uri);
        assert_eq!(res2.total_documents, 3);

        // Saved profile list reflects sequence #2
        let profiles = engine.list_published_shards();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].last_sequence, 2);
        assert_eq!(profiles[0].pkarr_uri, res1.pkarr_uri);
    }

    #[test]
    fn reading_progress_and_annotations_persist_across_reopen_and_export_cleanly() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("app-data");
        let sha = "ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

        {
            let engine = ReaderEngine::open(&data_dir, true).unwrap();
            engine
                .save_reading_progress(ReadingProgress {
                    file_sha256: sha.to_owned(),
                    chapter_index: 2,
                    pdf_page: 1,
                    scroll_ratio: 0.5,
                    total_chapters: Some(5),
                    total_pages: None,
                    progress_percent: None,
                    updated_at: 1700000100,
                })
                .unwrap();

            let all_prog = engine.list_reading_progress();
            let prog = all_prog.get(&sha.to_lowercase()).unwrap();
            assert_eq!(prog.total_chapters, Some(5));
            assert!((prog.progress_percent.unwrap() - 50.0).abs() < 0.01);

            let ann = engine
                .save_book_annotation(crate::annotations::SaveAnnotationRequest {
                    id: None,
                    file_sha256: sha.to_owned(),
                    chapter_index: 1,
                    chapter_title: "Chapter 2: Channel Capacity".to_owned(),
                    quote: "The fundamental problem of communication is that of reproducing at one point a message selected at another point.".to_owned(),
                    prefix_context: "Introduction: ".to_owned(),
                    suffix_context: " Frequently the messages have meaning.".to_owned(),
                    color: crate::annotations::HighlightColor::Green,
                    note: "Classic opening thesis.".to_owned(),
                })
                .unwrap();
            assert!(!ann.id.is_empty());
            assert_eq!(
                engine.list_annotation_counts().get(&sha.to_lowercase()),
                Some(&1)
            );
        }

        // Reopen engine from disk to verify atomic persistence of both stores
        let reopened = ReaderEngine::open(&data_dir, true).unwrap();
        let loaded_prog = reopened.list_reading_progress();
        assert!(loaded_prog.contains_key(&sha.to_lowercase()));
        let loaded_anns = reopened.list_book_annotations(sha);
        assert_eq!(loaded_anns.len(), 1);
        assert_eq!(loaded_anns[0].note, "Classic opening thesis.");

        let md_path = tmp.path().join("notes.md");
        let md = reopened
            .export_book_annotations(
                sha,
                "md",
                Some(&md_path),
                Some("A Mathematical Theory of Communication"),
                Some("Claude E. Shannon"),
            )
            .unwrap();
        assert_eq!(md.annotation_count, 1);
        assert!(md_path.is_file());
        assert!(md.content.contains("A Mathematical Theory of Communication"));
        assert!(md.content.contains("Classic opening thesis."));

        let json_path = tmp.path().join("notes.json");
        let js = reopened
            .export_book_annotations(sha, "json", Some(&json_path), Some("Shannon"), None)
            .unwrap();
        assert_eq!(js.format, "json");
        assert!(json_path.is_file());
        let parsed: serde_json::Value = serde_json::from_str(&js.content).unwrap();
        assert_eq!(parsed["annotations"].as_array().unwrap().len(), 1);

        assert!(reopened.delete_book_annotation(sha, &loaded_anns[0].id).unwrap());
        assert!(reopened.list_book_annotations(sha).is_empty());
        assert!(reopened.list_annotation_counts().is_empty());
    }
}
