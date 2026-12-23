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

#[tauri::command]
pub(crate) fn list_published_shards(state: State<'_, AppState>) -> Result<Vec<PublishedShardProfile>, String> {
    Ok(state.engine.list_published_shards())
}

#[tauri::command]
pub(crate) async fn preview_publish_shard(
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
pub(crate) async fn publish_curator_shard(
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
pub(crate) async fn pick_folder_path(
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
pub(crate) async fn pick_catalog_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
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
pub(crate) async fn pick_rpk_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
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
pub(crate) async fn pick_codec_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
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
pub(crate) async fn pick_export_save_path(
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
            "backup" => ("Export Reading State Backup", "Raivo Backup JSON", "json"),
            "zip" | "seedbox_zip" => ("Export Seedbox Torrent Pack (.zip)", "ZIP Archive", "zip"),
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

#[tauri::command]
pub(crate) async fn preview_swarm_tracker(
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
pub(crate) async fn import_swarm_tracker_catalog(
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
pub(crate) async fn export_swarm_tracker_pin_catalog(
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

