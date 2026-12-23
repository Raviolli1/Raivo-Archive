use std::path::{Path, PathBuf};
use std::sync::Arc;

use manifest::SwarmTrackerFilter;
use pin_daemon::PinCatalogFile;
use reader_core::{
    NostrDirectoryRefreshReport, NostrIdentityView, NostrPublishReport, NostrRelayPreset,
    NostrRelaySubscription, OpdsCatalogPreset, OpdsCatalogView, PublishPreview,
    PublishShardRequest, PublishShardResult, PublishedShardProfile, SwarmTrackerImportReport,
    SwarmTrackerPreview,
};
use serde::Deserialize;
use tauri::State;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use tauri_plugin_dialog::DialogExt;

use crate::AppState;

fn validate_publish_request(
    state: &AppState,
    request: &mut PublishShardRequest,
) -> Result<(), String> {
    // Never allow IPC callers to read or overwrite an arbitrary signing key file on disk.
    request.key_path = None;

    let published_root = state.engine.data_dir().join("published_shards");
    let recorded_output_dirs: Vec<PathBuf> = state
        .engine
        .list_published_shards()
        .into_iter()
        .map(|p| p.output_dir)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();

    let grants = state.lock_fs_grants();

    let mut verified_books_dirs = Vec::with_capacity(request.books_dirs.len());
    for dir in &request.books_dirs {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            let canon = grants.verify_read_dir(Path::new(trimmed), &[])?;
            verified_books_dirs.push(canon.to_string_lossy().into_owned());
        }
    }
    request.books_dirs = verified_books_dirs;

    let mut verified_torrents_dirs = Vec::with_capacity(request.torrents_dirs.len());
    for dir in &request.torrents_dirs {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            let canon = grants.verify_read_dir(Path::new(trimmed), &[])?;
            verified_torrents_dirs.push(canon.to_string_lossy().into_owned());
        }
    }
    request.torrents_dirs = verified_torrents_dirs;

    let mut verified_catalog_files = Vec::with_capacity(request.catalog_files.len());
    for file in &request.catalog_files {
        let trimmed = file.trim();
        if !trimmed.is_empty() {
            let canon = grants.verify_read_file(Path::new(trimmed))?;
            verified_catalog_files.push(canon.to_string_lossy().into_owned());
        }
    }
    request.catalog_files = verified_catalog_files;

    if let Some(ref out_dir) = request.output_dir {
        let trimmed = out_dir.trim();
        if trimmed.is_empty() {
            request.output_dir = None;
        } else {
            let verified_out = grants.verify_publish_output_dir(
                Path::new(trimmed),
                &published_root,
                &recorded_output_dirs,
            )?;
            request.output_dir = Some(verified_out.to_string_lossy().into_owned());
        }
    }

    Ok(())
}

#[tauri::command]
pub(crate) fn list_published_shards(state: State<'_, AppState>) -> Result<Vec<PublishedShardProfile>, String> {
    Ok(state.engine.list_published_shards())
}

#[tauri::command]
pub(crate) async fn preview_publish_shard(
    state: State<'_, AppState>,
    mut request: PublishShardRequest,
) -> Result<PublishPreview, String> {
    validate_publish_request(&state, &mut request)?;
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
pub(crate) async fn publish_curator_shard(
    state: State<'_, AppState>,
    mut request: PublishShardRequest,
) -> Result<PublishShardResult, String> {
    validate_publish_request(&state, &mut request)?;
    let engine = Arc::clone(&state.engine);
    let result = tauri::async_runtime::spawn_blocking(move || {
        engine
            .publish_curator_shard(request)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())??;

    // Authorize the freshly generated site directory so "Open Site Folder" works immediately.
    let _ = state.lock_fs_grants().grant_openable_dir(&result.site_dir);
    Ok(result)
}

#[tauri::command]
pub(crate) async fn pick_book_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let picked_path = tauri::async_runtime::spawn_blocking(move || {
            app.dialog()
                .file()
                .set_title("Choose Local Book, Solid Pack (.rpk), or Codec")
                .add_filter(
                    "Raivo Books, Packs & Codecs",
                    &[
                        "rbk", "rbook", "rpk", "epub", "pdf", "fb2", "cbz", "cbr", "djvu", "mobi",
                        "azw3", "txt", "md", "zdict", "rnlm",
                    ],
                )
                .blocking_pick_file()
                .and_then(|fp| fp.into_path().ok())
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Some(p) = picked_path {
            let canonical = state.lock_fs_grants().grant_read_file(&p)?;
            Ok(Some(canonical.to_string_lossy().into_owned()))
        } else {
            Ok(None)
        }
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, state);
        Err("File picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
pub(crate) async fn pick_folder_path(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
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
        let picked_path = tauri::async_runtime::spawn_blocking(move || {
            app.dialog()
                .file()
                .set_title(&dialog_title)
                .blocking_pick_folder()
                .and_then(|fp| fp.into_path().ok())
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Some(p) = picked_path {
            let canonical = state.lock_fs_grants().grant_read_dir(&p)?;
            Ok(Some(canonical.to_string_lossy().into_owned()))
        } else {
            Ok(None)
        }
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, state, title);
        Err("Folder picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
pub(crate) async fn pick_catalog_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let picked_path = tauri::async_runtime::spawn_blocking(move || {
            app.dialog()
                .file()
                .set_title("Choose Catalog File (CSV, TSV, JSON, NDJSON, Parquet, Magnets)")
                .add_filter(
                    "Catalog Files",
                    &["csv", "tsv", "json", "ndjson", "jsonl", "parquet", "txt"],
                )
                .blocking_pick_file()
                .and_then(|fp| fp.into_path().ok())
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Some(p) = picked_path {
            let canonical = state.lock_fs_grants().grant_read_file(&p)?;
            Ok(Some(canonical.to_string_lossy().into_owned()))
        } else {
            Ok(None)
        }
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, state);
        Err("File picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
pub(crate) async fn pick_rpk_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let picked_path = tauri::async_runtime::spawn_blocking(move || {
            app.dialog()
                .file()
                .set_title("Choose Raivo Solid Pack (.rpk)")
                .add_filter("Raivo Solid Pack", &["rpk"])
                .blocking_pick_file()
                .and_then(|fp| fp.into_path().ok())
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Some(p) = picked_path {
            let canonical = state.lock_fs_grants().grant_read_file(&p)?;
            Ok(Some(canonical.to_string_lossy().into_owned()))
        } else {
            Ok(None)
        }
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, state);
        Err("File picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
pub(crate) async fn pick_codec_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let picked_path = tauri::async_runtime::spawn_blocking(move || {
            app.dialog()
                .file()
                .set_title("Choose Verified Codec Artifact (.zdict / .rnlm)")
                .add_filter("Raivo Codec Artifacts", &["zdict", "rnlm"])
                .blocking_pick_file()
                .and_then(|fp| fp.into_path().ok())
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Some(p) = picked_path {
            let canonical = state.lock_fs_grants().grant_read_file(&p)?;
            Ok(Some(canonical.to_string_lossy().into_owned()))
        } else {
            Ok(None)
        }
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, state);
        Err("File picker is only available on desktop platforms.".into())
    }
}

#[tauri::command]
pub(crate) async fn pick_export_save_path(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    default_name: String,
    format: String,
) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let clean_fmt = format.trim().trim_start_matches('.').to_ascii_lowercase();
        let (title, filter_name, ext, allowed_exts): (&str, &str, &str, &[&str]) =
            match clean_fmt.as_str() {
                "html" | "htm" => (
                    "Export Standalone HTML5 Book",
                    "HTML Document",
                    "html",
                    &["html", "htm"],
                ),
                "rbk" | "rbook" => (
                    "Export Canonical Raivo Book (.rbk)",
                    "Raivo Canonical Book",
                    "rbk",
                    &["rbk", "rbook"],
                ),
                "md" | "markdown" => (
                    "Export Reading Notes (Markdown)",
                    "Markdown Notes",
                    "md",
                    &["md", "markdown"],
                ),
                "json" => (
                    "Export Reading Notes (JSON)",
                    "JSON Notes",
                    "json",
                    &["json"],
                ),
                "backup" => (
                    "Export Reading State Backup",
                    "Raivo Backup JSON",
                    "json",
                    &["json"],
                ),
                "zip" | "seedbox_zip" => (
                    "Export Seedbox Torrent Pack (.zip)",
                    "ZIP Archive",
                    "zip",
                    &["zip"],
                ),
                _ => ("Export EPUB 3.3 Book", "EPUB 3.3 Ebook", "epub", &["epub"]),
            };
        let suggested = if default_name.trim().is_empty() {
            format!("book.{ext}")
        } else if default_name.to_ascii_lowercase().ends_with(&format!(".{ext}")) {
            default_name
        } else {
            format!("{default_name}.{ext}")
        };
        let picked_path = tauri::async_runtime::spawn_blocking(move || {
            app.dialog()
                .file()
                .set_title(title)
                .set_file_name(&suggested)
                .add_filter(filter_name, &[ext])
                .blocking_save_file()
                .and_then(|fp| fp.into_path().ok())
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Some(mut p) = picked_path {
            let has_allowed_ext = p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| allowed_exts.iter().any(|a| a.eq_ignore_ascii_case(e)));
            if !has_allowed_ext {
                let mut os_name = p.as_os_str().to_os_string();
                os_name.push(format!(".{ext}"));
                p = PathBuf::from(os_name);
            }
            let normalized = state
                .lock_fs_grants()
                .grant_write_file(&p, allowed_exts)?;
            Ok(Some(normalized.to_string_lossy().into_owned()))
        } else {
            Ok(None)
        }
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, state, default_name, format);
        Ok(None)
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
pub(crate) fn list_opds_catalogs(state: State<'_, AppState>) -> Result<Vec<OpdsCatalogView>, String> {
    Ok(state.engine.list_opds_catalogs())
}

#[tauri::command]
pub(crate) fn list_opds_presets(state: State<'_, AppState>) -> Result<Vec<OpdsCatalogPreset>, String> {
    Ok(state.engine.list_opds_presets())
}

#[tauri::command]
pub(crate) async fn add_opds_catalog(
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
pub(crate) fn toggle_opds_catalog(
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
pub(crate) fn remove_opds_catalog(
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
pub(crate) fn list_nostr_relays(state: State<'_, AppState>) -> Result<Vec<NostrRelaySubscription>, String> {
    Ok(state.engine.list_nostr_relays())
}

#[tauri::command]
pub(crate) fn list_nostr_relay_presets(state: State<'_, AppState>) -> Result<Vec<NostrRelayPreset>, String> {
    Ok(state.engine.list_nostr_relay_presets())
}

#[tauri::command]
pub(crate) fn get_nostr_identity(state: State<'_, AppState>) -> Result<NostrIdentityView, String> {
    state.engine.nostr_identity().map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn add_nostr_relay(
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
pub(crate) fn update_nostr_relay(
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
pub(crate) fn remove_nostr_relay(
    state: State<'_, AppState>,
    id_or_url: String,
) -> Result<Vec<NostrRelaySubscription>, String> {
    state
        .engine
        .remove_nostr_relay(&id_or_url)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn discover_nostr_directory(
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
pub(crate) async fn publish_curator_to_nostr(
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
pub(crate) async fn publish_book_to_nostr(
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

fn validate_swarm_tracker_input(state: &AppState, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(trimmed.to_owned());
    }
    let looks_inline = trimmed.contains('\n')
        || trimmed.starts_with('{')
        || trimmed.starts_with('[')
        || trimmed.starts_with("magnet:?");
    if looks_inline {
        return Ok(trimmed.to_owned());
    }
    let is_bare_infohash =
        (trimmed.len() == 40 || trimmed.len() == 64) && trimmed.bytes().all(|b| b.is_ascii_hexdigit());
    if is_bare_infohash {
        return Ok(trimmed.to_owned());
    }
    // Any non-URL, non-inline string that could resolve as a local file (or UNC path) MUST be
    // explicitly authorized via the native file picker (`pick_catalog_file`).
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") || Path::new(trimmed).exists() {
        let verified = state.lock_fs_grants().verify_read_file(Path::new(trimmed))?;
        return Ok(verified.to_string_lossy().into_owned());
    }
    Ok(trimmed.to_owned())
}

#[tauri::command]
pub(crate) async fn preview_swarm_tracker(
    state: State<'_, AppState>,
    req: SwarmTrackerRequest,
) -> Result<SwarmTrackerPreview, String> {
    let safe_input = validate_swarm_tracker_input(&state, &req.input)?;
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let filter = req.to_filter();
        engine
            .preview_swarm_tracker_input(&safe_input, &filter)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn import_swarm_tracker_catalog(
    state: State<'_, AppState>,
    req: SwarmTrackerRequest,
) -> Result<SwarmTrackerImportReport, String> {
    let safe_input = validate_swarm_tracker_input(&state, &req.input)?;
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
            .import_swarm_tracker_as_curator(alias, &safe_input, &filter)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn export_swarm_tracker_pin_catalog(
    state: State<'_, AppState>,
    req: SwarmTrackerRequest,
) -> Result<PinCatalogFile, String> {
    let safe_input = validate_swarm_tracker_input(&state, &req.input)?;
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        let filter = req.to_filter();
        engine
            .export_swarm_tracker_pin_catalog(&safe_input, &filter)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

