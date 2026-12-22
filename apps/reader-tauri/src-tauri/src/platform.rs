use std::fs;
use std::path::{Path, PathBuf};

use tauri::{Emitter, Manager};

use crate::AppState;

pub(crate) fn open_allowed_release_url(url: &str) -> Result<(), String> {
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

pub(crate) fn open_local_directory(dir: &Path) -> Result<(), String> {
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

pub(crate) fn open_local_file(path: &Path) -> Result<(), String> {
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

pub(crate) fn push_unique_paths(dest: &mut Vec<String>, incoming: &[String]) {
    for item in incoming {
        if !dest.iter().any(|existing| existing == item) {
            dest.push(item.clone());
        }
    }
}

pub(crate) fn focus_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

pub(crate) fn enqueue_and_emit_open_files(app: &tauri::AppHandle, files: Vec<String>) {
    if files.is_empty() {
        return;
    }
    if let Some(state) = app.try_state::<AppState>() {
        let mut guard = state.lock_pending_open_files();
        push_unique_paths(&mut guard, &files);
    }
    let _ = app.emit("raivo-open-files", &files);
    focus_main_window(app);
}
