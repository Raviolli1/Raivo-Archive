//! Tauri v2 IPC commands for Zero-SSH Seedbox Mode (qBittorrent WebUI v2, Transmission RPC,
//! rarest-first budget planning, direct tagged pushing, and 1-click `.zip` torrent pack export).

use std::sync::Arc;

use reader_core::{
    SaveSeedboxConfigRequest, SeedboxConfigView, SeedboxPlan, SeedboxPlanRequest,
    SeedboxPushReport, SeedboxStatusSnapshot, SeedboxZipExportResult,
};
use tauri::State;

use crate::AppState;

#[tauri::command]
pub(crate) fn get_seedbox_config(state: State<'_, AppState>) -> Result<SeedboxConfigView, String> {
    Ok(state.engine.get_seedbox_config())
}

#[tauri::command]
pub(crate) fn save_seedbox_config(
    state: State<'_, AppState>,
    req: SaveSeedboxConfigRequest,
) -> Result<SeedboxConfigView, String> {
    state
        .engine
        .save_seedbox_config(req)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn clear_seedbox_config(state: State<'_, AppState>) -> Result<SeedboxConfigView, String> {
    state
        .engine
        .clear_seedbox_config()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn get_seedbox_status(
    state: State<'_, AppState>,
) -> Result<SeedboxStatusSnapshot, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine.get_seedbox_status().map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn preview_seedbox_plan(
    state: State<'_, AppState>,
    req: SeedboxPlanRequest,
) -> Result<SeedboxPlan, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine.preview_seedbox_plan(&req).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn push_seedbox_plan(
    state: State<'_, AppState>,
    req: SeedboxPlanRequest,
) -> Result<SeedboxPushReport, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine.push_seedbox_plan(&req).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn export_seedbox_pack_zip(
    state: State<'_, AppState>,
    req: SeedboxPlanRequest,
    output_path: Option<String>,
) -> Result<SeedboxZipExportResult, String> {
    let exports_dir = state.engine.data_dir().join("exports");
    let out = match output_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(state.lock_fs_grants().verify_export_write_path(
            std::path::Path::new(raw),
            &exports_dir,
            &["zip"],
        )?),
        None => None,
    };
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .export_seedbox_pack_zip(&req, out)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
