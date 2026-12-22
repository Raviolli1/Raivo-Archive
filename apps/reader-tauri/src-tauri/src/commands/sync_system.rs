use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reader_core::{
    AppStatusSnapshot, BackupExportResult, BackupImportReport, NostrIdentityView,
    NostrSyncKeyBundle, NostrSyncPullReport, NostrSyncPushReport, ReaderSettings,
    StorageLocationUpdate, UpdateCheckResult, WifiSyncStatus,
};
use serde::Serialize;
use tauri::State;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use tauri_plugin_dialog::DialogExt;

use crate::platform::{open_allowed_release_url, open_local_directory};
use crate::AppState;

#[tauri::command]
pub(crate) fn start_wifi_sync(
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
pub(crate) fn stop_wifi_sync(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(state.engine.stop_wifi_sync())
}

#[tauri::command]
pub(crate) fn get_wifi_sync_status(state: State<'_, AppState>) -> Result<Option<WifiSyncStatus>, String> {
    Ok(state.engine.wifi_sync_status())
}

#[tauri::command]
pub(crate) async fn update_settings(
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
pub(crate) fn set_ui_locale(state: State<'_, AppState>, locale: String) -> Result<AppStatusSnapshot, String> {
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
pub(crate) async fn set_books_storage_dir(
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
pub(crate) async fn pick_books_storage_folder(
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
pub(crate) fn open_books_folder(state: State<'_, AppState>) -> Result<(), String> {
    let dir = state.engine.effective_books_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    open_local_directory(&dir)
}


#[tauri::command]
pub(crate) async fn export_reading_state_backup(
    state: State<'_, AppState>,
    output_path: Option<String>,
    passphrase: Option<String>,
    device_label: Option<String>,
) -> Result<BackupExportResult, String> {
    let engine = Arc::clone(&state.engine);
    let out = output_path
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .export_reading_state_backup(out.as_deref(), passphrase.as_deref(), device_label)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn import_reading_state_backup(
    state: State<'_, AppState>,
    path: Option<String>,
    raw_json: Option<String>,
    passphrase: Option<String>,
) -> Result<BackupImportReport, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(p) = path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            engine
                .import_reading_state_backup_file(Path::new(p), passphrase.as_deref())
                .map_err(|e| e.to_string())
        } else if let Some(raw) = raw_json.as_deref().filter(|s| !s.trim().is_empty()) {
            engine
                .import_reading_state_backup_bytes(raw.as_bytes(), passphrase.as_deref())
                .map_err(|e| e.to_string())
        } else {
            Err("Provide either a backup file path or JSON content to import.".to_owned())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn pick_backup_import_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let picked = app
                .dialog()
                .file()
                .set_title("Choose Raivo Reading State Backup (.json)")
                .add_filter("Raivo Backup JSON", &["json"])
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
pub(crate) async fn push_reading_state_to_nostr(
    state: State<'_, AppState>,
    passphrase: Option<String>,
    device_label: Option<String>,
) -> Result<NostrSyncPushReport, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .push_reading_state_to_nostr(passphrase.as_deref(), device_label)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn pull_reading_state_from_nostr(
    state: State<'_, AppState>,
    passphrase: Option<String>,
) -> Result<NostrSyncPullReport, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .pull_reading_state_from_nostr(passphrase.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) fn export_nostr_sync_secret(state: State<'_, AppState>) -> Result<NostrSyncKeyBundle, String> {
    state
        .engine
        .export_nostr_sync_secret()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn import_nostr_sync_secret(
    state: State<'_, AppState>,
    secret_key_hex: String,
) -> Result<NostrIdentityView, String> {
    state
        .engine
        .import_nostr_sync_secret(&secret_key_hex)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn open_local_folder(path: String) -> Result<(), String> {
    let dir = PathBuf::from(path.trim());
    if !dir.is_dir() {
        return Err(format!("Folder '{}' does not exist.", dir.display()));
    }
    open_local_directory(&dir)
}

#[tauri::command]
pub(crate) async fn check_for_updates(state: State<'_, AppState>) -> Result<UpdateCheckResult, String> {
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine.check_for_updates(None).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn install_latest_update(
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
pub(crate) fn open_release_page(url: String) -> Result<(), String> {
    open_allowed_release_url(&url)
}

