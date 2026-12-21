//! Tauri v2 native Desktop & Mobile shell (`reader-tauri-lib`) exposing [`ReaderEngine`]
//! over strongly-typed IPC commands.
//!
//! Supports:
//! - Linux, macOS, and Windows Desktop via `src/main.rs`
//! - Android (SDK >= 24) and iOS (>= 15.0) via `#[cfg_attr(mobile, tauri::mobile_entry_point)]`

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
use manifest::{
    parse_ed25519_pubkey, parse_raivo_uri, CuratorInvite, CuratorKeypair, CuratorPack,
    CuratorSubscription, DiscoveredCurator, FederatedSearchResponse, GovernancePolicy, RaivoLink,
    RecommendedCurator, RootManifestPayload, SignedRootManifest, SwarmTrackerFilter,
    BEP44_DEFAULT_SALT, MANIFEST_SCHEMA_VERSION,
};
use pin_daemon::PinCatalogFile;
use reader_core::{
    build_minimal_epub_bytes, AppStatusSnapshot, BookAnnotation, CachedBookEntry, ComicPagePayload,
    CuratorSyncSummary, DownloadJob, DownloadRequest, ExportedAnnotationsResult, ExportedBookFile,
    FetchedFacsimilePage, FetchedTier2Asset, InstalledCodecInfo, NostrDirectoryRefreshReport,
    NostrIdentityView, NostrPublishReport, NostrRelayPreset, NostrRelaySubscription,
    OpdsCatalogPreset, OpdsCatalogView, PackImportReport, ParsedComicBook, ParsedEpubBook,
    PublishPreview, PublishShardRequest, PublishShardResult, PublishedShardProfile, ReaderEngine,
    ReaderSearchRequest, ReaderSettings, ReadingProgress, RpkPackOverview, SaveAnnotationRequest,
    StorageLocationUpdate, SwarmTrackerImportReport, SwarmTrackerPreview, UpdateCheckResult,
    WifiSyncStatus,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tantivy_p2p_vfs::CatalogDocument;
use tauri::{Emitter, Manager, State};
use tauri_plugin_deep_link::DeepLinkExt;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use tauri_plugin_dialog::DialogExt;

/// Opt-in, 1-click removable Public-Domain & Open-Access Starter Catalog
/// (Project Gutenberg + Internet Archive BitTorrent Swarms + OAPEN Academic OA + arXiv STEM + Standard Ebooks).
pub const STARTER_CATALOG_ALIAS: &str = "Raivo Public-Domain Starter";
pub const STARTER_CATALOG_PUBKEY: &str =
    "pk:u1cpjn9r74oij38hfxq4jgqq8t6uumfmnp1qunrcormpax7imw5o";
pub const STARTER_CATALOG_MIRROR_URL: &str =
    "https://raviolli1.github.io/Raivo-Archive/catalog";
pub const STARTER_CATALOG_PACK_URL: &str =
    "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json";

/// Shared application state managed by Tauri v2 across all IPC commands.
pub struct AppState {
    pub engine: Arc<ReaderEngine>,
    pub pending_deep_links: Mutex<Vec<String>>,
    pub pending_open_files: Mutex<Vec<String>>,
}

/// Metadata exposed to the UI for the opt-in, 1-click removable Public-Domain Starter Catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarterCatalogInfo {
    pub invite: CuratorInvite,
    pub canonical_id: String,
    pub pack_url: String,
    pub already_subscribed: bool,
}

/// Builds the verified opt-in [`CuratorInvite`] for the Raivo Public-Domain Starter Catalog.
pub fn build_starter_catalog_invite() -> Result<CuratorInvite, String> {
    let pk = parse_ed25519_pubkey(STARTER_CATALOG_PUBKEY).map_err(|e| e.to_string())?;
    Ok(CuratorInvite {
        alias: STARTER_CATALOG_ALIAS.to_owned(),
        governance: GovernancePolicy::single_key(&pk),
        description: Some(
            "Opt-in public-domain & open-access starter catalog (Project Gutenberg EPUBs, Internet Archive BitTorrent swarms, OAPEN open-access academic books, arXiv STEM PDFs, and Standard Ebooks). Hosted as static 128 KiB verified chunks — 1-click removable anytime."
                .to_owned(),
        ),
        trust_priority: 75,
        dht_salt: BEP44_DEFAULT_SALT.to_owned(),
        nostr_relays: Vec::new(),
        mirror_urls: vec![STARTER_CATALOG_MIRROR_URL.to_owned()],
        local_shard_dir: None,
    })
}

/// Preview payload returned to the UI confirmation modal before subscribing to an invite or pack.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CuratorImportPreview {
    SingleInvite {
        canonical_id: String,
        invite: CuratorInvite,
    },
    Pack {
        source_url: Option<String>,
        pack: CuratorPack,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct AddCuratorRequest {
    pub alias: String,
    /// Either a single Ed25519 key (`pk:...`, `ed25519:...`, 64-hex) OR a serialized `GovernancePolicy` JSON string.
    pub key_or_policy: String,
    pub trust_priority: u32,
    pub local_shard_dir: Option<String>,
    #[serde(default)]
    pub nostr_relays: Vec<String>,
    #[serde(default)]
    pub mirror_urls: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImportBookRequest {
    pub path: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub language: Option<String>,
    pub year: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SampleBootstrapResult {
    pub curators_added: usize,
    pub books_imported: usize,
    pub shard_dir: PathBuf,
}

#[tauri::command]
fn get_app_status(state: State<'_, AppState>) -> Result<AppStatusSnapshot, String> {
    Ok(state.engine.status_snapshot())
}

#[tauri::command]
fn get_starter_catalog_info(state: State<'_, AppState>) -> Result<StarterCatalogInfo, String> {
    let invite = build_starter_catalog_invite()?;
    let canonical_id = invite.canonical_id().map_err(|e| e.to_string())?;
    let already_subscribed = state.engine.list_curators().iter().any(|c| {
        c.alias == STARTER_CATALOG_ALIAS
            || c.curator_id()
                .map(|id| id == canonical_id)
                .unwrap_or(false)
    });
    Ok(StarterCatalogInfo {
        invite,
        canonical_id,
        pack_url: STARTER_CATALOG_PACK_URL.to_owned(),
        already_subscribed,
    })
}

#[tauri::command]
async fn enable_starter_catalog(
    state: State<'_, AppState>,
) -> Result<CuratorSyncSummary, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let invite = build_starter_catalog_invite()?;
        let alias = invite.alias.clone();
        engine.subscribe_invite(invite).map_err(|e| e.to_string())?;
        match engine.sync_curator(&alias) {
            Ok(st) => Ok(CuratorSyncSummary {
                synced_count: 1,
                failed_count: 0,
                results: vec![st],
            }),
            Err(err) => Ok(CuratorSyncSummary {
                synced_count: 0,
                failed_count: 1,
                results: vec![reader_core::CuratorSyncStatus {
                    alias,
                    curator_id: STARTER_CATALOG_PUBKEY.to_owned(),
                    synced: false,
                    sequence: 0,
                    winning_transport: None,
                    manifest_sha256: None,
                    error: Some(err.to_string()),
                }],
            }),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn sync_curators(state: State<'_, AppState>) -> Result<CuratorSyncSummary, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || engine.sync_curators())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn search_catalog(
    state: State<'_, AppState>,
    request: ReaderSearchRequest,
) -> Result<FederatedSearchResponse, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || engine.search(request).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn list_curators(state: State<'_, AppState>) -> Result<Vec<CuratorSubscription>, String> {
    Ok(state.engine.list_curators())
}

#[tauri::command]
fn add_curator_subscription(
    state: State<'_, AppState>,
    req: AddCuratorRequest,
) -> Result<Vec<CuratorSubscription>, String> {
    let trimmed = req.key_or_policy.trim();
    let governance = if trimmed.starts_with('{') {
        let pol: GovernancePolicy = serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
        pol.validate().map_err(|e| e.to_string())?;
        pol
    } else {
        let pk = parse_ed25519_pubkey(trimmed).map_err(|e| e.to_string())?;
        GovernancePolicy::single_key(&pk)
    };
    let shard_dir = req
        .local_shard_dir
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    state
        .engine
        .upsert_curator(
            req.alias,
            governance,
            req.trust_priority,
            shard_dir,
            req.nostr_relays,
            req.mirror_urls,
            None,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn remove_curator_subscription(
    state: State<'_, AppState>,
    alias_or_id: String,
) -> Result<Vec<CuratorSubscription>, String> {
    state
        .engine
        .remove_curator(&alias_or_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn take_pending_deep_links(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let mut guard = state.pending_deep_links.lock().unwrap();
    Ok(std::mem::take(&mut *guard))
}

#[tauri::command]
fn take_pending_open_files(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let mut guard = state.pending_open_files.lock().unwrap();
    Ok(std::mem::take(&mut *guard))
}

#[tauri::command]
async fn preview_curator_input(
    state: State<'_, AppState>,
    input: String,
) -> Result<CuratorImportPreview, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("Paste a raivo:// invite link, a Curator Pack URL, or Curator Pack JSON.".into());
        }
        if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("raivo://") {
            match parse_raivo_uri(trimmed).map_err(|e| e.to_string())? {
                RaivoLink::Subscribe(invite) => {
                    let canonical_id = invite.canonical_id().map_err(|e| e.to_string())?;
                    Ok(CuratorImportPreview::SingleInvite {
                        canonical_id,
                        invite,
                    })
                }
                RaivoLink::PackInline(pack) => Ok(CuratorImportPreview::Pack {
                    source_url: None,
                    pack,
                }),
                RaivoLink::PackUrl { url, .. } => {
                    let pack = engine
                        .fetch_curator_pack_url(&url)
                        .map_err(|e| e.to_string())?;
                    Ok(CuratorImportPreview::Pack {
                        source_url: Some(url),
                        pack,
                    })
                }
            }
        } else if trimmed.starts_with('{') {
            let pack = CuratorPack::from_json_str(trimmed).map_err(|e| e.to_string())?;
            Ok(CuratorImportPreview::Pack {
                source_url: None,
                pack,
            })
        } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let pack = engine
                .fetch_curator_pack_url(trimmed)
                .map_err(|e| e.to_string())?;
            Ok(CuratorImportPreview::Pack {
                source_url: Some(trimmed.to_owned()),
                pack,
            })
        } else {
            Err("Unrecognized format. Paste a raivo://subscribe?... link, a Curator Pack https:// URL, or Curator Pack JSON.".into())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn confirm_subscribe_invite(
    state: State<'_, AppState>,
    invite: CuratorInvite,
) -> Result<Vec<CuratorSubscription>, String> {
    state
        .engine
        .subscribe_invite(invite)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn confirm_import_curator_pack(
    state: State<'_, AppState>,
    pack: CuratorPack,
    selected_canonical_ids: Option<Vec<String>>,
) -> Result<PackImportReport, String> {
    state
        .engine
        .import_curator_pack(pack, selected_canonical_ids.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn export_curator_invite(
    state: State<'_, AppState>,
    alias_or_id: String,
) -> Result<String, String> {
    state
        .engine
        .export_curator_invite(&alias_or_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn export_curator_pack(
    state: State<'_, AppState>,
    pack_name: String,
    description: Option<String>,
) -> Result<CuratorPack, String> {
    state
        .engine
        .export_curator_pack(pack_name, description)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn list_recommended_curators(state: State<'_, AppState>) -> Result<Vec<DiscoveredCurator>, String> {
    Ok(state.engine.list_recommended_curators())
}

#[tauri::command]
fn subscribe_recommended_curator(
    state: State<'_, AppState>,
    canonical_id: String,
) -> Result<Vec<CuratorSubscription>, String> {
    state
        .engine
        .subscribe_recommended_curator(&canonical_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn start_download(
    state: State<'_, AppState>,
    request: DownloadRequest,
) -> Result<DownloadJob, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .download_book_blocking(request)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn list_downloads(state: State<'_, AppState>) -> Result<Vec<DownloadJob>, String> {
    Ok(state.engine.list_downloads())
}

#[tauri::command]
fn list_local_library(state: State<'_, AppState>) -> Result<Vec<CachedBookEntry>, String> {
    Ok(state.engine.list_local_library())
}

#[tauri::command]
fn toggle_pin_book(
    state: State<'_, AppState>,
    file_sha256: String,
    pinned: bool,
) -> Result<CachedBookEntry, String> {
    state
        .engine
        .toggle_pin_book(&file_sha256, pinned)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_local_book(state: State<'_, AppState>, file_sha256: String) -> Result<bool, String> {
    state
        .engine
        .delete_local_book(&file_sha256)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn import_local_book(
    state: State<'_, AppState>,
    req: ImportBookRequest,
) -> Result<CachedBookEntry, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .import_local_book(
                Path::new(&req.path),
                req.title,
                req.author,
                req.language,
                req.year,
            )
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn open_epub_book(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<ParsedEpubBook, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .open_readable_book(&file_sha256)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn open_readable_book(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<ParsedEpubBook, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .open_readable_book(&file_sha256)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn export_book_epub3(
    state: State<'_, AppState>,
    file_sha256: String,
    output_path: Option<String>,
) -> Result<ExportedBookFile, String> {
    let engine = Arc::clone(&state.engine);
    let out = output_path
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .export_book_as_epub3(&file_sha256, out.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn export_book_html(
    state: State<'_, AppState>,
    file_sha256: String,
    output_path: Option<String>,
) -> Result<ExportedBookFile, String> {
    let engine = Arc::clone(&state.engine);
    let out = output_path
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .export_book_as_html(&file_sha256, out.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn inspect_rpk_pack(
    state: State<'_, AppState>,
    rpk_path: String,
) -> Result<RpkPackOverview, String> {
    let engine = Arc::clone(&state.engine);
    let path = PathBuf::from(rpk_path.trim());
    tauri::async_runtime::spawn_blocking(move || {
        engine.inspect_local_rpk(&path).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn open_rpk_book(
    state: State<'_, AppState>,
    rpk_path: String,
    edition_id_or_index: String,
) -> Result<ParsedEpubBook, String> {
    let engine = Arc::clone(&state.engine);
    let path = PathBuf::from(rpk_path.trim());
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .open_book_from_rpk(&path, &edition_id_or_index)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn export_rpk_book(
    state: State<'_, AppState>,
    rpk_path: String,
    edition_id_or_index: String,
    format: String,
    output_path: Option<String>,
) -> Result<ExportedBookFile, String> {
    let engine = Arc::clone(&state.engine);
    let path = PathBuf::from(rpk_path.trim());
    let out = output_path
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .export_book_from_rpk(&path, &edition_id_or_index, &format, out.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn import_rpk_book(
    state: State<'_, AppState>,
    rpk_path: String,
    edition_id_or_index: String,
) -> Result<CachedBookEntry, String> {
    let engine = Arc::clone(&state.engine);
    let path = PathBuf::from(rpk_path.trim());
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .import_book_from_rpk(&path, &edition_id_or_index)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn install_codec_artifact(
    state: State<'_, AppState>,
    path: String,
    expected_sha256: Option<String>,
) -> Result<InstalledCodecInfo, String> {
    let engine = Arc::clone(&state.engine);
    let p = PathBuf::from(path.trim());
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .install_codec_artifact(&p, expected_sha256.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn list_installed_codecs(state: State<'_, AppState>) -> Result<Vec<InstalledCodecInfo>, String> {
    Ok(state.engine.list_installed_codecs())
}

#[tauri::command]
async fn sync_pinned_codecs(
    state: State<'_, AppState>,
) -> Result<Vec<InstalledCodecInfo>, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine.sync_pinned_codecs().map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn ensure_pinned_codec(
    state: State<'_, AppState>,
    artifact_sha256: String,
    peers: Option<Vec<String>>,
) -> Result<InstalledCodecInfo, String> {
    let engine = Arc::clone(&state.engine);
    let peer_list = peers.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .ensure_pinned_codec(&artifact_sha256, &peer_list)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn fetch_tier2_asset(
    state: State<'_, AppState>,
    asset_sha256: String,
    book_file_sha256: Option<String>,
    rpk_path: Option<String>,
    edition_id: Option<String>,
) -> Result<FetchedTier2Asset, String> {
    let engine = Arc::clone(&state.engine);
    let rpk = rpk_path
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .fetch_tier2_asset(
                &asset_sha256,
                book_file_sha256.as_deref(),
                rpk.as_deref(),
                edition_id.as_deref(),
                &[],
                &[],
            )
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn fetch_tier3_facsimile_page(
    state: State<'_, AppState>,
    book_file_sha256: Option<String>,
    rpk_path: Option<String>,
    edition_id: Option<String>,
    facsimile_page: u32,
) -> Result<FetchedFacsimilePage, String> {
    let engine = Arc::clone(&state.engine);
    let rpk = rpk_path
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .fetch_tier3_facsimile_page(
                book_file_sha256.as_deref(),
                rpk.as_deref(),
                edition_id.as_deref(),
                facsimile_page,
                &[],
                &[],
            )
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn inspect_cbz_book(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<ParsedComicBook, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .inspect_cbz_book(&file_sha256)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn read_cbz_page_base64(
    state: State<'_, AppState>,
    file_sha256: String,
    page_index: usize,
) -> Result<ComicPagePayload, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .read_cbz_page_base64(&file_sha256, page_index)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn open_book_external(state: State<'_, AppState>, file_sha256: String) -> Result<String, String> {
    let path = state
        .engine
        .book_file_path(&file_sha256)
        .map_err(|e| e.to_string())?;
    open_local_file(&path)?;
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
async fn read_pdf_base64(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<String, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .read_pdf_base64(&file_sha256)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn save_reading_progress(
    state: State<'_, AppState>,
    progress: ReadingProgress,
) -> Result<ReadingProgress, String> {
    state
        .engine
        .save_reading_progress(progress)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_reading_progress(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<Option<ReadingProgress>, String> {
    Ok(state.engine.get_reading_progress(&file_sha256))
}

#[tauri::command]
fn list_reading_progress(
    state: State<'_, AppState>,
) -> Result<HashMap<String, ReadingProgress>, String> {
    Ok(state.engine.list_reading_progress())
}

#[tauri::command]
fn list_book_annotations(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<Vec<BookAnnotation>, String> {
    Ok(state.engine.list_book_annotations(&file_sha256))
}

#[tauri::command]
fn list_annotation_counts(state: State<'_, AppState>) -> Result<HashMap<String, usize>, String> {
    Ok(state.engine.list_annotation_counts())
}

#[tauri::command]
fn save_book_annotation(
    state: State<'_, AppState>,
    request: SaveAnnotationRequest,
) -> Result<BookAnnotation, String> {
    state
        .engine
        .save_book_annotation(request)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_book_annotation(
    state: State<'_, AppState>,
    file_sha256: String,
    annotation_id: String,
) -> Result<bool, String> {
    state
        .engine
        .delete_book_annotation(&file_sha256, &annotation_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn export_book_annotations(
    state: State<'_, AppState>,
    file_sha256: String,
    format: String,
    output_path: Option<String>,
    title_override: Option<String>,
    author_override: Option<String>,
) -> Result<ExportedAnnotationsResult, String> {
    let out = output_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    state
        .engine
        .export_book_annotations(
            &file_sha256,
            &format,
            out.as_deref(),
            title_override.as_deref(),
            author_override.as_deref(),
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn start_wifi_sync(
    state: State<'_, AppState>,
    port: Option<u16>,
    require_pin: Option<bool>,
) -> Result<WifiSyncStatus, String> {
    state
        .engine
        .start_wifi_sync(port, require_pin)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn stop_wifi_sync(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(state.engine.stop_wifi_sync())
}

#[tauri::command]
fn get_wifi_sync_status(state: State<'_, AppState>) -> Result<Option<WifiSyncStatus>, String> {
    Ok(state.engine.wifi_sync_status())
}

#[tauri::command]
async fn update_settings(
    state: State<'_, AppState>,
    settings: ReaderSettings,
) -> Result<AppStatusSnapshot, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .update_settings(settings)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn set_ui_locale(state: State<'_, AppState>, locale: String) -> Result<AppStatusSnapshot, String> {
    state
        .engine
        .set_ui_locale(&locale)
        .map_err(|e| e.to_string())
}

/// Outcome returned after launching a verified installer update or opening the GitHub Release page.
#[derive(Debug, Clone, Serialize)]
pub struct UpdateInstallOutcome {
    pub mode: String,
    pub message: String,
    pub installer_path: Option<PathBuf>,
    pub sha256_hex: Option<String>,
}

#[tauri::command]
async fn set_books_storage_dir(
    state: State<'_, AppState>,
    new_dir: Option<String>,
    migrate_existing: bool,
) -> Result<StorageLocationUpdate, String> {
    let engine = Arc::clone(&state.engine);
    let parsed = new_dir
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .set_books_storage_dir(parsed, migrate_existing)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn pick_books_storage_folder(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let current = state.engine.effective_books_dir();
        tauri::async_runtime::spawn_blocking(move || {
            let mut builder = app
                .dialog()
                .file()
                .set_title("Choose Default Folder for Downloaded Books");
            if current.is_dir() {
                builder = builder.set_directory(&current);
            }
            let picked = builder.blocking_pick_folder();
            Ok(picked.and_then(|fp| {
                fp.into_path()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            }))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, state);
        Err("Folder picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
fn open_books_folder(state: State<'_, AppState>) -> Result<(), String> {
    let dir = state.engine.effective_books_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    open_local_directory(&dir)
}

#[tauri::command]
fn list_published_shards(state: State<'_, AppState>) -> Result<Vec<PublishedShardProfile>, String> {
    Ok(state.engine.list_published_shards())
}

#[tauri::command]
async fn preview_publish_shard(
    state: State<'_, AppState>,
    request: PublishShardRequest,
) -> Result<PublishPreview, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .preview_publish_shard(&request)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn publish_curator_shard(
    state: State<'_, AppState>,
    request: PublishShardRequest,
) -> Result<PublishShardResult, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .publish_curator_shard(request)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn pick_folder_path(
    app: tauri::AppHandle,
    title: Option<String>,
) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let dialog_title = title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Choose Folder")
            .to_owned();
        tauri::async_runtime::spawn_blocking(move || {
            let picked = app
                .dialog()
                .file()
                .set_title(&dialog_title)
                .blocking_pick_folder();
            Ok(picked.and_then(|fp| {
                fp.into_path()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            }))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, title);
        Err("Folder picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
async fn pick_catalog_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let picked = app
                .dialog()
                .file()
                .set_title("Choose Catalog File (CSV, TSV, JSON, NDJSON, Parquet, Magnets)")
                .add_filter(
                    "Catalog Files",
                    &["csv", "tsv", "json", "ndjson", "jsonl", "parquet", "txt"],
                )
                .blocking_pick_file();
            Ok(picked.and_then(|fp| {
                fp.into_path()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            }))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = app;
        Err("File picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
async fn pick_rpk_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let picked = app
                .dialog()
                .file()
                .set_title("Choose Raivo Solid Pack (.rpk)")
                .add_filter("Raivo Solid Pack", &["rpk"])
                .blocking_pick_file();
            Ok(picked.and_then(|fp| {
                fp.into_path()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            }))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = app;
        Err("File picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
async fn pick_codec_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let picked = app
                .dialog()
                .file()
                .set_title("Choose Verified Codec Artifact (.zdict / .rnlm)")
                .add_filter("Raivo Codec Artifacts", &["zdict", "rnlm"])
                .blocking_pick_file();
            Ok(picked.and_then(|fp| {
                fp.into_path()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            }))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = app;
        Err("File picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
async fn pick_export_save_path(
    app: tauri::AppHandle,
    default_name: String,
    format: String,
) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let clean_fmt = format.trim().trim_start_matches('.').to_ascii_lowercase();
        let (title, filter_name, ext) = match clean_fmt.as_str() {
            "html" | "htm" => ("Export Standalone HTML5 Book", "HTML Document", "html"),
            "rbk" | "rbook" => ("Export Canonical Raivo Book (.rbk)", "Raivo Canonical Book", "rbk"),
            "md" | "markdown" => ("Export Reading Notes (Markdown)", "Markdown Notes", "md"),
            "json" => ("Export Reading Notes (JSON)", "JSON Notes", "json"),
            _ => ("Export EPUB 3.3 Book", "EPUB 3.3 Ebook", "epub"),
        };
        let suggested = if default_name.trim().is_empty() {
            format!("book.{ext}")
        } else if default_name.to_ascii_lowercase().ends_with(&format!(".{ext}")) {
            default_name
        } else {
            format!("{default_name}.{ext}")
        };
        tauri::async_runtime::spawn_blocking(move || {
            let picked = app
                .dialog()
                .file()
                .set_title(title)
                .set_file_name(&suggested)
                .add_filter(filter_name, &[ext])
                .blocking_save_file();
            Ok(picked.and_then(|fp| {
                fp.into_path()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            }))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, default_name, format);
        Ok(None)
    }
}

#[tauri::command]
fn open_local_folder(path: String) -> Result<(), String> {
    let dir = PathBuf::from(path.trim());
    if !dir.is_dir() {
        return Err(format!("Folder '{}' does not exist.", dir.display()));
    }
    open_local_directory(&dir)
}

#[tauri::command]
async fn check_for_updates(state: State<'_, AppState>) -> Result<UpdateCheckResult, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine.check_for_updates(None).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn install_latest_update(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    update: UpdateCheckResult,
) -> Result<UpdateInstallOutcome, String> {
    #[cfg(target_os = "windows")]
    if update.direct_install_supported {
        let engine = Arc::clone(&state.engine);
        let check_clone = update.clone();
        let downloaded = tauri::async_runtime::spawn_blocking(move || {
            engine
                .download_update(&check_clone)
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;

        std::process::Command::new("msiexec.exe")
            .arg("/i")
            .arg(&downloaded.installer_path)
            .spawn()
            .map_err(|e| format!("failed to launch Windows MSI installer: {e}"))?;

        let app_handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(450));
            app_handle.exit(0);
        });

        let verified_note = if downloaded.checksum_verified {
            "SHA-256 verified against SHA256SUMS.txt"
        } else {
            "downloaded from GitHub Releases"
        };
        return Ok(UpdateInstallOutcome {
            mode: "windows_msi_launched".to_owned(),
            message: format!(
                "Launched Raivo Archive v{} installer ({verified_note}). Closing app so Windows Installer can upgrade in place…",
                downloaded.version
            ),
            installer_path: Some(downloaded.installer_path),
            sha256_hex: Some(downloaded.sha256_hex),
        });
    }

    #[cfg(target_os = "macos")]
    if update.direct_install_supported {
        let engine = Arc::clone(&state.engine);
        let check_clone = update.clone();
        let downloaded = tauri::async_runtime::spawn_blocking(move || {
            engine
                .download_update(&check_clone)
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;

        std::process::Command::new("open")
            .arg(&downloaded.installer_path)
            .spawn()
            .map_err(|e| format!("failed to open macOS DMG installer: {e}"))?;

        let verified_note = if downloaded.checksum_verified {
            "SHA-256 verified against SHA256SUMS.txt"
        } else {
            "downloaded from GitHub Releases"
        };
        let _ = app;
        return Ok(UpdateInstallOutcome {
            mode: "macos_dmg_opened".to_owned(),
            message: format!(
                "Opened Raivo Archive v{} disk image ({verified_note}). Drag Raivo Archive into Applications to finish updating.",
                downloaded.version
            ),
            installer_path: Some(downloaded.installer_path),
            sha256_hex: Some(downloaded.sha256_hex),
        });
    }

    let _ = (app, state);
    open_allowed_release_url(&update.release_url)?;
    Ok(UpdateInstallOutcome {
        mode: "opened_release_page".to_owned(),
        message: format!(
            "Opened GitHub Release {} in your browser.",
            update.latest_tag
        ),
        installer_path: None,
        sha256_hex: None,
    })
}

#[tauri::command]
fn open_release_page(url: String) -> Result<(), String> {
    open_allowed_release_url(&url)
}

fn open_allowed_release_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    let allowed_prefix = trimmed == "https://github.com/Raviolli1/Raivo-Archive"
        || trimmed.starts_with("https://github.com/Raviolli1/Raivo-Archive/")
        || trimmed == "https://raviolli1.github.io/Raivo-Archive"
        || trimmed.starts_with("https://raviolli1.github.io/Raivo-Archive/");
    let safe_chars = !trimmed.is_empty()
        && trimmed.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '.' | '-' | '_' | '~' | '#' | '?')
        });
    if !allowed_prefix || !safe_chars {
        return Err("Refusing to open untrusted or malformed external URL.".into());
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", trimmed])
            .spawn()
            .map_err(|e| format!("failed to open browser: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(trimmed)
            .spawn()
            .map_err(|e| format!("failed to open browser: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(trimmed)
            .spawn()
            .map_err(|e| format!("failed to open browser: {e}"))?;
        Ok(())
    }
}

fn open_local_directory(dir: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("failed to open Explorer: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("failed to open Finder: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("failed to open file manager: {e}"))?;
        Ok(())
    }
}

fn open_local_file(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open book in system reader: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open book in system reader: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open book in system reader: {e}"))?;
        Ok(())
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = path;
        Err("External system reader launch is only available on desktop platforms; use Wi-Fi Sync on mobile.".into())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AddOpdsCatalogRequest {
    pub id: Option<String>,
    pub alias: Option<String>,
    pub url: String,
    pub search_template: Option<String>,
    pub feed_format: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[tauri::command]
fn list_opds_catalogs(state: State<'_, AppState>) -> Result<Vec<OpdsCatalogView>, String> {
    Ok(state.engine.list_opds_catalogs())
}

#[tauri::command]
fn list_opds_presets(state: State<'_, AppState>) -> Result<Vec<OpdsCatalogPreset>, String> {
    Ok(state.engine.list_opds_presets())
}

#[tauri::command]
async fn add_opds_catalog(
    state: State<'_, AppState>,
    req: AddOpdsCatalogRequest,
) -> Result<Vec<OpdsCatalogView>, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .add_opds_catalog(
                req.id,
                req.alias,
                req.url,
                req.search_template,
                req.feed_format,
                req.username,
                req.password,
            )
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn toggle_opds_catalog(
    state: State<'_, AppState>,
    id_or_alias: String,
    enabled: bool,
) -> Result<Vec<OpdsCatalogView>, String> {
    state
        .engine
        .toggle_opds_catalog(&id_or_alias, enabled)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn remove_opds_catalog(
    state: State<'_, AppState>,
    id_or_alias: String,
) -> Result<Vec<OpdsCatalogView>, String> {
    state
        .engine
        .remove_opds_catalog(&id_or_alias)
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct AddNostrRelayRequest {
    pub id: Option<String>,
    pub alias: Option<String>,
    pub url: String,
    #[serde(default = "default_true_ipc")]
    pub nip35_enabled: bool,
    #[serde(default = "default_true_ipc")]
    pub directory_enabled: bool,
    #[serde(default = "default_true_ipc")]
    pub books_only: bool,
    pub supports_nip50_hint: Option<bool>,
}

fn default_true_ipc() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateNostrRelayRequest {
    pub id: String,
    pub enabled: Option<bool>,
    pub nip35_enabled: Option<bool>,
    pub directory_enabled: Option<bool>,
    pub books_only: Option<bool>,
}

#[tauri::command]
fn list_nostr_relays(state: State<'_, AppState>) -> Result<Vec<NostrRelaySubscription>, String> {
    Ok(state.engine.list_nostr_relays())
}

#[tauri::command]
fn list_nostr_relay_presets(state: State<'_, AppState>) -> Result<Vec<NostrRelayPreset>, String> {
    Ok(state.engine.list_nostr_relay_presets())
}

#[tauri::command]
fn get_nostr_identity(state: State<'_, AppState>) -> Result<NostrIdentityView, String> {
    state.engine.nostr_identity().map_err(|e| e.to_string())
}

#[tauri::command]
async fn add_nostr_relay(
    state: State<'_, AppState>,
    req: AddNostrRelayRequest,
) -> Result<Vec<NostrRelaySubscription>, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .add_nostr_relay(
                req.id,
                req.alias,
                req.url,
                req.nip35_enabled,
                req.directory_enabled,
                req.books_only,
                req.supports_nip50_hint,
            )
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn update_nostr_relay(
    state: State<'_, AppState>,
    req: UpdateNostrRelayRequest,
) -> Result<Vec<NostrRelaySubscription>, String> {
    state
        .engine
        .update_nostr_relay(
            &req.id,
            req.enabled,
            req.nip35_enabled,
            req.directory_enabled,
            req.books_only,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn remove_nostr_relay(
    state: State<'_, AppState>,
    id_or_url: String,
) -> Result<Vec<NostrRelaySubscription>, String> {
    state
        .engine
        .remove_nostr_relay(&id_or_url)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn discover_nostr_directory(
    state: State<'_, AppState>,
) -> Result<NostrDirectoryRefreshReport, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .discover_nostr_directory_curators()
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn publish_curator_to_nostr(
    state: State<'_, AppState>,
    alias_or_id: String,
    description_override: Option<String>,
) -> Result<NostrPublishReport, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .publish_curator_to_nostr(&alias_or_id, description_override)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn publish_book_to_nostr(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<NostrPublishReport, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .publish_book_to_nostr(&file_sha256)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Debug, Clone, Deserialize)]
pub struct SwarmTrackerRequest {
    pub input: String,
    pub alias: Option<String>,
    pub min_seeders: Option<u32>,
    pub max_seeders: Option<u32>,
    pub match_query: Option<String>,
    pub limit: Option<usize>,
    pub sort_rarest_first: Option<bool>,
}

impl SwarmTrackerRequest {
    fn to_filter(&self) -> SwarmTrackerFilter {
        SwarmTrackerFilter {
            min_seeders: self.min_seeders,
            max_seeders: self.max_seeders,
            min_size_bytes: None,
            max_size_bytes: None,
            match_query: self
                .match_query
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            groups: Vec::new(),
            limit: self.limit.filter(|&n| n > 0),
            sort_rarest_first: self.sort_rarest_first.unwrap_or(true),
        }
    }
}

#[tauri::command]
async fn preview_swarm_tracker(
    state: State<'_, AppState>,
    req: SwarmTrackerRequest,
) -> Result<SwarmTrackerPreview, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let filter = req.to_filter();
        engine
            .preview_swarm_tracker_input(&req.input, &filter)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn import_swarm_tracker_catalog(
    state: State<'_, AppState>,
    req: SwarmTrackerRequest,
) -> Result<SwarmTrackerImportReport, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let filter = req.to_filter();
        let alias = req
            .alias
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Imported Swarm Tracker")
            .to_owned();
        engine
            .import_swarm_tracker_as_curator(alias, &req.input, &filter)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn export_swarm_tracker_pin_catalog(
    state: State<'_, AppState>,
    req: SwarmTrackerRequest,
) -> Result<PinCatalogFile, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let filter = req.to_filter();
        engine
            .export_swarm_tracker_pin_catalog(&req.input, &filter)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// First-run convenience command compiling a small local public-domain Phase 3 Tantivy shard
/// + genuine `.epub` and `.pdf` fixtures so new users can test search, reading, and KOReader
/// Wi-Fi Sync immediately without any CLI setup.
#[tauri::command]
async fn seed_sample_catalog(
    state: State<'_, AppState>,
) -> Result<SampleBootstrapResult, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || bootstrap_sample_public_domain_library(&engine))
        .await
        .map_err(|e| e.to_string())?
}

/// Compiles a verified public-domain sample catalog (EPUB + PDF) and subscribes two independent
/// curators so federated search, 1-click reader opening, and KOReader OPDS sync work immediately.
pub fn bootstrap_sample_public_domain_library(
    engine: &ReaderEngine,
) -> Result<SampleBootstrapResult, String> {
    let sample_root = engine.data_dir().join("sample_public_domain");
    let files_dir = sample_root.join("files");
    let shard_a = sample_root.join("shard_open_science");
    let shard_b = sample_root.join("shard_public_domain_errata");
    fs::create_dir_all(&files_dir).map_err(|e| e.to_string())?;

    let epub1 = build_minimal_epub_bytes(
        "The Elements of Euclid",
        "Euclid of Alexandria",
        &[
            (
                "Book I: Definitions",
                "<p>A point is that which has no part. A line is breadthless length. The extremities of a line are points.</p><p>A straight line is a line which lies evenly with the points on itself.</p>",
            ),
            (
                "Book I: Postulates",
                "<p>Let the following be postulated: to draw a straight line from any point to any point; to produce a finite straight line continuously in a straight line; and to describe a circle with any centre and distance.</p>",
            ),
        ],
    );
    let epub2 = build_minimal_epub_bytes(
        "On the Origin of Species",
        "Charles Darwin",
        &[
            (
                "Introduction",
                "<p>When on board H.M.S. Beagle, as naturalist, I was much struck with certain facts in the distribution of the inhabitants of South America, and in the geological relations of the present to the past inhabitants of that continent.</p>",
            ),
            (
                "Chapter I: Variation Under Domestication",
                "<p>When we look to the individuals of the same variety or sub-variety of our older cultivated plants and animals, one of the first points which strikes us is that they generally differ much more from each other than do the individuals of any one species or variety in a state of nature.</p>",
            ),
        ],
    );
    let pdf1 = build_minimal_pdf_bytes(
        "A Mathematical Theory of Communication (Excerpts)",
        "Claude E. Shannon (1948)",
        "The fundamental problem of communication is that of reproducing at one point either exactly or approximately a message selected at another point.",
    );

    let epub1_path = files_dir.join("elements_of_euclid.epub");
    let epub2_path = files_dir.join("origin_of_species.epub");
    let pdf1_path = files_dir.join("shannon_1948_excerpt.pdf");
    fs::write(&epub1_path, &epub1).map_err(|e| e.to_string())?;
    fs::write(&epub2_path, &epub2).map_err(|e| e.to_string())?;
    fs::write(&pdf1_path, &pdf1).map_err(|e| e.to_string())?;

    let sha1 = hex::encode(Sha256::digest(&epub1));
    let sha2 = hex::encode(Sha256::digest(&epub2));
    let sha3 = hex::encode(Sha256::digest(&pdf1));

    // Import into local rolling cache + Hot v2 background seeder
    engine
        .import_local_book(
            &epub1_path,
            Some("The Elements of Euclid".into()),
            Some("Euclid of Alexandria".into()),
            Some("en".into()),
            Some(1847),
        )
        .map_err(|e| e.to_string())?;
    engine
        .import_local_book(
            &epub2_path,
            Some("On the Origin of Species".into()),
            Some("Charles Darwin".into()),
            Some("en".into()),
            Some(1859),
        )
        .map_err(|e| e.to_string())?;
    engine
        .import_local_book(
            &pdf1_path,
            Some("A Mathematical Theory of Communication".into()),
            Some("Claude E. Shannon".into()),
            Some("en".into()),
            Some(1948),
        )
        .map_err(|e| e.to_string())?;

    // Compile two independent Phase 3 shards with overlapping file_sha256 to demonstrate federated deduplication
    let docs_a = vec![
        CatalogDocument {
            work_cluster_id: "W-EUCLID".into(),
            title: "The Elements of Euclid".into(),
            author: Some("Euclid of Alexandria".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1847),
            is_stem: true,
            filesize: epub1.len() as u64,
            demand_score: 96.0,
            file_sha256: Some(sha1.clone()),
            file_md5: None,
            bt2_merkle_root: Some(sha1.clone()),
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("core-mathematics-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        },
        CatalogDocument {
            work_cluster_id: "W-SHANNON-1948".into(),
            title: "A Mathematical Theory of Communication".into(),
            author: Some("Claude E. Shannon".into()),
            isbn13: None,
            doi: Some("10.1002/j.1538-7305.1948.tb01338.x".into()),
            language: Some("en".into()),
            format: "pdf".into(),
            year: Some(1948),
            is_stem: true,
            filesize: pdf1.len() as u64,
            demand_score: 140.0,
            file_sha256: Some(sha3.clone()),
            file_md5: None,
            bt2_merkle_root: Some(sha3.clone()),
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("core-stem-information-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        },
    ];
    let docs_b = vec![
        CatalogDocument {
            work_cluster_id: "W-DARWIN-1859".into(),
            title: "On the Origin of Species".into(),
            author: Some("Charles Darwin".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1859),
            is_stem: false,
            filesize: epub2.len() as u64,
            demand_score: 112.0,
            file_sha256: Some(sha2.clone()),
            file_md5: None,
            bt2_merkle_root: Some(sha2.clone()),
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("core-natural-history-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        },
        CatalogDocument {
            work_cluster_id: "W-EUCLID-ERRATA".into(),
            title: "The Elements of Euclid (Verified Critical Edition)".into(),
            author: Some("Euclid of Alexandria".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1847),
            is_stem: true,
            filesize: epub1.len() as u64,
            demand_score: 96.0,
            file_sha256: Some(sha1),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("core-mathematics-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        },
    ];

    compile_tantivy_shard(
        &docs_a,
        &shard_a,
        &ShardCompileOptions {
            shard_id: "open-science-sample".into(),
            build_torrent: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    compile_tantivy_shard(
        &docs_b,
        &shard_b,
        &ShardCompileOptions {
            shard_id: "public-domain-errata".into(),
            build_torrent: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;

    let k1 = CuratorKeypair::generate().map_err(|e| e.to_string())?;
    let k2 = CuratorKeypair::generate().map_err(|e| e.to_string())?;
    let k3 = CuratorKeypair::generate().map_err(|e| e.to_string())?;

    // Compile a 3rd sample shard vouched for via Web-of-Trust `recommended_curators`
    // so new users can test 1-click recommended curator discovery immediately!
    let shard_c = sample_root.join("shard_sample_reference");
    let docs_c = vec![CatalogDocument {
        work_cluster_id: "W-SHANNON-ERRATA".into(),
        title: "A Mathematical Theory of Communication (Annotated 1948 Reprint)".into(),
        author: Some("Claude E. Shannon".into()),
        isbn13: None,
        doi: Some("10.1002/j.1538-7305.1948.tb01338.x".into()),
        language: Some("en".into()),
        format: "pdf".into(),
        year: Some(1948),
        is_stem: true,
        filesize: pdf1.len() as u64,
        demand_score: 145.0,
        file_sha256: Some(sha3),
        file_md5: None,
        bt2_merkle_root: None,
        v1_infohash: None,
        v2_infohash: None,
        collection_name: Some("sample-reference-v2".into()),
        oa_pdf_url: None,
        retrieval_json: None,
    }];
    compile_tantivy_shard(
        &docs_c,
        &shard_c,
        &ShardCompileOptions {
            shard_id: "sample-reference-errata".into(),
            build_torrent: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;

    let signed_a = SignedRootManifest::sign_new(
        RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey: k1.ed25519_uri(),
            curator_name: "Sample Science & Math".into(),
            sequence: 1,
            timestamp: 1_797_724_800,
            base_index_bt2: format!("btmh:1220{}", "11".repeat(32)),
            base_manifest_sha256: "22".repeat(32),
            delta_segments: vec![],
            offline_sqlite_bt2: None,
            bootstrap_relays: vec![],
            key_rotation: None,
            recommended_curators: vec![RecommendedCurator {
                alias: "Sample Reference & Errata".into(),
                governance: GovernancePolicy::single_key(&k3.public_key_bytes()),
                description: Some(
                    "Demo sibling curator with annotated metadata errata (click Subscribe to try Web-of-Trust discovery)."
                        .into(),
                ),
                suggested_priority: 120,
                nostr_relays: vec![],
                mirror_urls: vec![],
                local_shard_dir: Some(shard_c.to_string_lossy().into_owned()),
            }],
            codec_artifacts: vec![],
        },
        &k1,
    )
    .map_err(|e| e.to_string())?;

    let signed_b = SignedRootManifest::sign_new(
        RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey: k2.ed25519_uri(),
            curator_name: "Sample Public-Domain Classics".into(),
            sequence: 1,
            timestamp: 1_797_724_801,
            base_index_bt2: format!("btmh:1220{}", "33".repeat(32)),
            base_manifest_sha256: "44".repeat(32),
            delta_segments: vec![],
            offline_sqlite_bt2: None,
            bootstrap_relays: vec![],
            key_rotation: None,
            recommended_curators: vec![RecommendedCurator {
                alias: "Sample Reference & Errata".into(),
                governance: GovernancePolicy::single_key(&k3.public_key_bytes()),
                description: None,
                suggested_priority: 120,
                nostr_relays: vec![],
                mirror_urls: vec![],
                local_shard_dir: Some(shard_c.to_string_lossy().into_owned()),
            }],
            codec_artifacts: vec![],
        },
        &k2,
    )
    .map_err(|e| e.to_string())?;

    engine
        .upsert_curator(
            "Sample Science & Math".into(),
            GovernancePolicy::single_key(&k1.public_key_bytes()),
            80,
            Some(shard_a.clone()),
            vec![],
            vec![],
            Some(signed_a),
        )
        .map_err(|e| e.to_string())?;
    engine
        .upsert_curator(
            "Sample Public-Domain Classics".into(),
            GovernancePolicy::single_key(&k2.public_key_bytes()),
            100,
            Some(shard_b),
            vec![],
            vec![],
            Some(signed_b),
        )
        .map_err(|e| e.to_string())?;

    Ok(SampleBootstrapResult {
        curators_added: 2,
        books_imported: 3,
        shard_dir: shard_a,
    })
}

/// Builds a compact, valid single-page PDF 1.4 document with Helvetica text so PDF.js renders cleanly.
pub fn build_minimal_pdf_bytes(title: &str, subtitle: &str, body: &str) -> Vec<u8> {
    let esc = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)")
    };
    let stream = format!(
        "BT\n/F1 18 Tf\n56 720 Td\n({}) Tj\n0 -24 Td\n/F1 12 Tf\n({}) Tj\n0 -36 Td\n/F1 11 Tf\n({}) Tj\nET\n",
        esc(title),
        esc(subtitle),
        esc(body)
    );
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = vec![0usize];

    let push_obj = |pdf: &mut Vec<u8>, offsets: &mut Vec<usize>, num: usize, content: &str| {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{num} 0 obj\n{content}\nendobj\n").as_bytes());
    };

    push_obj(&mut pdf, &mut offsets, 1, "<< /Type /Catalog /Pages 2 0 R >>");
    push_obj(&mut pdf, &mut offsets, 2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    push_obj(
        &mut pdf,
        &mut offsets,
        3,
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
    );
    push_obj(
        &mut pdf,
        &mut offsets,
        4,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    );
    push_obj(
        &mut pdf,
        &mut offsets,
        5,
        &format!("<< /Length {} >>\nstream\n{}endstream", stream.len(), stream),
    );

    let xref_offset = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for &off in &offsets[1..] {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    pdf
}

/// Supported extensions for OS double-click ("Open With") and CLI launch arguments.
const SUPPORTED_OPEN_FILE_EXTS: &[&str] = &[
    "rbk", "rbook", "rpk", "epub", "pdf", "fb2", "cbz", "cbr", "djvu", "mobi", "azw3", "txt",
    "zdict", "rnlm",
];

/// Returns `true` when `path` carries a supported Raivo Archive book, solid pack, or codec extension.
pub fn is_supported_open_file_path(path: &Path) -> bool {
    let lower_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if lower_name.ends_with(".fb2.zip") {
        return true;
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower_ext = ext.to_ascii_lowercase();
    SUPPORTED_OPEN_FILE_EXTS
        .iter()
        .any(|supported| *supported == lower_ext)
}

/// Parses a single OS launch argument or `file://` URL into an existing, supported local file path.
pub fn extract_openable_file_path(raw: &str, cwd: Option<&Path>) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("raivo://") {
        return None;
    }

    let candidate: PathBuf = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
        let parsed = tauri::Url::parse(trimmed).ok()?;
        parsed.to_file_path().ok()?
    } else {
        let p = PathBuf::from(trimmed);
        if p.is_relative() {
            if let Some(base) = cwd {
                base.join(p)
            } else {
                p
            }
        } else {
            p
        }
    };

    if !is_supported_open_file_path(&candidate) || !candidate.is_file() {
        return None;
    }

    let resolved = fs::canonicalize(&candidate).unwrap_or(candidate);
    Some(resolved.to_string_lossy().into_owned())
}

/// Splits raw CLI / single-instance arguments into deduplicated `(raivo_deep_links, open_file_paths)`.
pub fn collect_launch_items_from_args<I, S>(
    args: I,
    cwd: Option<&Path>,
) -> (Vec<String>, Vec<String>)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut deep_links = Vec::new();
    let mut open_files = Vec::new();
    for raw in args {
        let s = raw.as_ref().trim();
        if s.is_empty() {
            continue;
        }
        if s.len() >= 8 && s[..8].eq_ignore_ascii_case("raivo://") {
            if !deep_links.iter().any(|existing| existing == s) {
                deep_links.push(s.to_owned());
            }
        } else if let Some(file_path) = extract_openable_file_path(s, cwd) {
            if !open_files.iter().any(|existing| existing == &file_path) {
                open_files.push(file_path);
            }
        }
    }
    (deep_links, open_files)
}

fn push_unique_paths(dest: &mut Vec<String>, incoming: &[String]) {
    for item in incoming {
        if !dest.iter().any(|existing| existing == item) {
            dest.push(item.clone());
        }
    }
}

fn focus_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn enqueue_and_emit_open_files(app: &tauri::AppHandle, files: Vec<String>) {
    if files.is_empty() {
        return;
    }
    if let Some(state) = app.try_state::<AppState>() {
        let mut guard = state.pending_open_files.lock().unwrap();
        push_unique_paths(&mut guard, &files);
    }
    let _ = app.emit("raivo-open-files", &files);
    focus_main_window(app);
}

/// Starts the Tauri v2 native desktop or mobile application.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let mut builder = tauri::Builder::default();

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            let cwd_path = if cwd.trim().is_empty() {
                None
            } else {
                Some(Path::new(&cwd))
            };
            let (_links, open_files) =
                collect_launch_items_from_args(args.iter().skip(1), cwd_path);
            if !open_files.is_empty() {
                enqueue_and_emit_open_files(app, open_files);
            } else {
                focus_main_window(app);
            }
        }));
    }

    builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| PathBuf::from("./raivo_archive_data"));
            let engine = ReaderEngine::open(&data_dir, false)
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)?;

            let mut initial_links = Vec::new();
            let mut initial_open_files = Vec::new();
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for u in urls {
                    let s = u.to_string();
                    if s.len() >= 8 && s[..8].eq_ignore_ascii_case("raivo://") {
                        if !initial_links.iter().any(|existing| existing == &s) {
                            initial_links.push(s);
                        }
                    } else if u.scheme() == "file" {
                        if let Some(fp) = extract_openable_file_path(&s, None) {
                            push_unique_paths(&mut initial_open_files, &[fp]);
                        }
                    }
                }
            }
            let cwd = std::env::current_dir().ok();
            let (arg_links, arg_files) =
                collect_launch_items_from_args(std::env::args().skip(1), cwd.as_deref());
            push_unique_paths(&mut initial_links, &arg_links);
            push_unique_paths(&mut initial_open_files, &arg_files);

            app.manage(AppState {
                engine: Arc::new(engine),
                pending_deep_links: Mutex::new(initial_links),
                pending_open_files: Mutex::new(initial_open_files),
            });

            let app_handle = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                let mut opened_files = Vec::new();
                for url in event.urls() {
                    let s = url.to_string();
                    if s.len() >= 8 && s[..8].eq_ignore_ascii_case("raivo://") {
                        if let Some(state) = app_handle.try_state::<AppState>() {
                            state.pending_deep_links.lock().unwrap().push(s.clone());
                        }
                        let _ = app_handle.emit("raivo-deep-link", &s);
                        focus_main_window(&app_handle);
                    } else if url.scheme() == "file" {
                        if let Some(fp) = extract_openable_file_path(&s, None) {
                            push_unique_paths(&mut opened_files, &[fp]);
                        }
                    }
                }
                if !opened_files.is_empty() {
                    enqueue_and_emit_open_files(&app_handle, opened_files);
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_app_status,
            get_starter_catalog_info,
            enable_starter_catalog,
            sync_curators,
            search_catalog,
            list_curators,
            add_curator_subscription,
            remove_curator_subscription,
            take_pending_deep_links,
            take_pending_open_files,
            preview_curator_input,
            confirm_subscribe_invite,
            confirm_import_curator_pack,
            export_curator_invite,
            export_curator_pack,
            list_recommended_curators,
            subscribe_recommended_curator,
            list_opds_catalogs,
            list_opds_presets,
            add_opds_catalog,
            toggle_opds_catalog,
            remove_opds_catalog,
            list_nostr_relays,
            list_nostr_relay_presets,
            get_nostr_identity,
            add_nostr_relay,
            update_nostr_relay,
            remove_nostr_relay,
            discover_nostr_directory,
            publish_curator_to_nostr,
            publish_book_to_nostr,
            preview_swarm_tracker,
            import_swarm_tracker_catalog,
            export_swarm_tracker_pin_catalog,
            start_download,
            list_downloads,
            list_local_library,
            toggle_pin_book,
            delete_local_book,
            import_local_book,
            open_epub_book,
            open_readable_book,
            export_book_epub3,
            export_book_html,
            inspect_rpk_pack,
            open_rpk_book,
            export_rpk_book,
            import_rpk_book,
            install_codec_artifact,
            list_installed_codecs,
            sync_pinned_codecs,
            ensure_pinned_codec,
            fetch_tier2_asset,
            fetch_tier3_facsimile_page,
            inspect_cbz_book,
            read_cbz_page_base64,
            open_book_external,
            read_pdf_base64,
            save_reading_progress,
            get_reading_progress,
            list_reading_progress,
            list_book_annotations,
            list_annotation_counts,
            save_book_annotation,
            delete_book_annotation,
            export_book_annotations,
            start_wifi_sync,
            stop_wifi_sync,
            get_wifi_sync_status,
            update_settings,
            set_ui_locale,
            set_books_storage_dir,
            pick_books_storage_folder,
            open_books_folder,
            list_published_shards,
            preview_publish_shard,
            publish_curator_shard,
            pick_folder_path,
            pick_catalog_file,
            pick_rpk_file,
            pick_codec_file,
            pick_export_save_path,
            open_local_folder,
            check_for_updates,
            install_latest_update,
            open_release_page,
            seed_sample_catalog,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Raivo Archive Tauri v2 application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_catalog_invite_validates_with_pinned_pkarr_key() {
        let invite = build_starter_catalog_invite().unwrap();
        assert_eq!(invite.alias, STARTER_CATALOG_ALIAS);
        assert_eq!(invite.canonical_id().unwrap(), STARTER_CATALOG_PUBKEY);
        assert_eq!(invite.mirror_urls, vec![STARTER_CATALOG_MIRROR_URL.to_owned()]);
        let uri = invite.to_uri().unwrap();
        assert!(uri.starts_with("raivo://subscribe?"));
        let parsed = parse_raivo_uri(&uri).unwrap();
        assert!(matches!(parsed, RaivoLink::Subscribe(_)));
    }

    #[test]
    fn sample_bootstrap_creates_valid_pdf_federated_catalog_and_web_of_trust_recs() {
        let dir = std::env::temp_dir().join(format!(
            "raivo_archive_tauri_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let engine = ReaderEngine::open(&dir, true).unwrap();
        let res = bootstrap_sample_public_domain_library(&engine).unwrap();
        assert_eq!(res.curators_added, 2);
        assert_eq!(res.books_imported, 3);

        // Federated search deduplicates Euclid across both curators by file_sha256!
        let hits = engine
            .search(ReaderSearchRequest {
                text: "Euclid".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].curators_vouching.len(), 2);
        assert_eq!(hits.hits[0].primary_curator, "Sample Public-Domain Classics");

        // Verify Web-of-Trust recommended curator vouched by BOTH sample curators
        let recs = engine.list_recommended_curators();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].alias, "Sample Reference & Errata");
        assert_eq!(recs[0].recommended_by.len(), 2);
        assert!(!recs[0].already_subscribed);

        // 1-Click subscribe to recommended curator activates its errata priority (120)
        let after = engine
            .subscribe_recommended_curator(&recs[0].canonical_id)
            .unwrap();
        assert_eq!(after.len(), 3);
        let shannon_hits = engine
            .search(ReaderSearchRequest {
                text: "Communication".into(),
                format: Some("pdf".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(shannon_hits.hits.len(), 1);
        assert_eq!(shannon_hits.hits[0].primary_curator, "Sample Reference & Errata");
        assert_eq!(shannon_hits.hits[0].curators_vouching.len(), 2);

        // Export clickable raivo:// invite link and round-trip verify
        let invite_uri = engine
            .export_curator_invite("Sample Public-Domain Classics")
            .unwrap();
        assert!(invite_uri.starts_with("raivo://subscribe?"));
        let pack = engine
            .export_curator_pack("My Starter Pack".into(), Some("Exported".into()))
            .unwrap();
        assert_eq!(pack.curators.len(), 3);

        // Verify valid PDF bytes readable via base64 helper
        let sha = shannon_hits.hits[0].doc.file_sha256.as_deref().unwrap();
        let b64 = engine.read_pdf_base64(sha).unwrap();
        assert!(b64.starts_with("JVBERi0xLjQ")); // "%PDF-1.4" in Base64!

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_arg_parser_extracts_supported_files_file_urls_and_deep_links() {
        let dir = std::env::temp_dir().join(format!(
            "raivo-open-file-args-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let rbk_path = dir.join("Shannon 1948.rbk");
        let rpk_path = dir.join("starter.rpk");
        let zdict_path = dir.join("en-prose.zdict");
        let fb2zip_path = dir.join("tolstoy.fb2.zip");
        let exe_path = dir.join("ignored.exe");
        for p in [&rbk_path, &rpk_path, &zdict_path, &fb2zip_path, &exe_path] {
            fs::write(p, b"test-bytes").unwrap();
        }

        let file_url = tauri::Url::from_file_path(&rbk_path).unwrap().to_string();
        let args = vec![
            "--devtools".to_owned(),
            "raivo://subscribe?alias=Test&pk=pk:abc".to_owned(),
            file_url,
            "starter.rpk".to_owned(),
            zdict_path.to_string_lossy().into_owned(),
            fb2zip_path.to_string_lossy().into_owned(),
            exe_path.to_string_lossy().into_owned(),
            dir.join("missing.epub").to_string_lossy().into_owned(),
            // Duplicate path should be deduplicated cleanly
            rpk_path.to_string_lossy().into_owned(),
        ];

        let (links, files) = collect_launch_items_from_args(&args, Some(&dir));
        assert_eq!(links, vec!["raivo://subscribe?alias=Test&pk=pk:abc".to_owned()]);
        assert_eq!(files.len(), 4);
        assert!(files.iter().any(|p| p.ends_with("Shannon 1948.rbk")));
        assert!(files.iter().any(|p| p.ends_with("starter.rpk")));
        assert!(files.iter().any(|p| p.ends_with("en-prose.zdict")));
        assert!(files.iter().any(|p| p.ends_with("tolstoy.fb2.zip")));

        assert!(is_supported_open_file_path(Path::new("model.RNLM")));
        assert!(is_supported_open_file_path(Path::new("manga.cbz")));
        assert!(!is_supported_open_file_path(Path::new("archive.tar.gz")));

        let _ = fs::remove_dir_all(&dir);
    }
}
