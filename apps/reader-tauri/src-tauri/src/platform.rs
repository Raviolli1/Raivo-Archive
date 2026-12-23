use std::fs;
use std::path::{Path, PathBuf};

use tauri::{Emitter, Manager};

use crate::AppState;

pub(crate) fn open_allowed_release_url(url: &str) -> Result<(), String> {
    let validated =
        reader_core::validate_trusted_release_page_url(url).map_err(|e| e.to_string())?;
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &validated])
            .spawn()
            .map_err(|e| format!("failed to open browser: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&validated)
            .spawn()
            .map_err(|e| format!("failed to open browser: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&validated)
            .spawn()
            .map_err(|e| format!("failed to open browser: {e}"))?;
        Ok(())
    }
}

pub(crate) fn open_local_directory(dir: &Path) -> Result<(), String> {
    let canonical =
        reader_core::validate_local_directory_for_os(dir).map_err(|e| e.to_string())?;

    #[cfg(target_os = "windows")]
    {
        // Strip extended-length verbatim drive prefix (`\\?\C:\...`) for explorer.exe while
        // keeping UNC paths rejected (already blocked in `validate_local_directory_for_os`).
        let launch_path = canonical
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\?\"))
            .filter(|s| {
                let bytes = s.as_bytes();
                bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
            })
            .map(PathBuf::from)
            .unwrap_or(canonical);
        std::process::Command::new("explorer.exe")
            .arg(&launch_path)
            .spawn()
            .map_err(|e| format!("failed to open Explorer: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("--")
            .arg(&canonical)
            .spawn()
            .map_err(|e| format!("failed to open Finder: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&canonical)
            .spawn()
            .map_err(|e| format!("failed to open file manager: {e}"))?;
        Ok(())
    }
}

pub(crate) fn open_local_file(path: &Path) -> Result<(), String> {
    let canonical =
        reader_core::validate_external_book_path(path).map_err(|e| e.to_string())?;

    #[cfg(target_os = "windows")]
    {
        // Strip extended-length verbatim drive prefix (`\\?\C:\...`) for explorer.exe while
        // keeping UNC paths rejected (already blocked in `validate_external_book_path`).
        let launch_path = canonical
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\?\"))
            .filter(|s| {
                let bytes = s.as_bytes();
                bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
            })
            .map(PathBuf::from)
            .unwrap_or(canonical);
        std::process::Command::new("explorer.exe")
            .arg(&launch_path)
            .spawn()
            .map_err(|e| format!("failed to open book in system reader: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("--")
            .arg(&canonical)
            .spawn()
            .map_err(|e| format!("failed to open book in system reader: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&canonical)
            .spawn()
            .map_err(|e| format!("failed to open book in system reader: {e}"))?;
        Ok(())
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = canonical;
        Err("External system reader launch is only available on desktop platforms; use Wi-Fi Sync on mobile.".into())
    }
}

const SUPPORTED_OPEN_FILE_EXTS: &[&str] = &[
    "rbk", "rbook", "rpk", "epub", "pdf", "fb2", "cbz", "cbr", "djvu", "mobi", "azw3", "txt", "md",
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

/// Parses a single OS launch argument or `file://` URL into an existing, supported regular local file path.
pub fn extract_openable_file_path(raw: &str, cwd: Option<&Path>) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
        || trimmed.contains('\0')
    {
        return None;
    }
    if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("raivo://"))
    {
        return None;
    }

    let candidate: PathBuf = if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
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

    if !is_supported_open_file_path(&candidate) {
        return None;
    }
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }

    let resolved = fs::canonicalize(&candidate).ok()?;
    let resolved_str = resolved.to_string_lossy();
    if resolved_str.starts_with(r"\\?\UNC\") || resolved_str.starts_with(r"\\?\unc\") {
        return None;
    }
    Some(resolved_str.into_owned())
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
        if s.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("raivo://")) {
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
    let mut granted_files = Vec::with_capacity(files.len());
    if let Some(state) = app.try_state::<AppState>() {
        {
            let mut grants = state.lock_fs_grants();
            for fp in &files {
                if let Ok(canon) = grants.grant_read_file(Path::new(fp)) {
                    granted_files.push(canon.to_string_lossy().into_owned());
                }
            }
        }
        if !granted_files.is_empty() {
            let mut guard = state.lock_pending_open_files();
            push_unique_paths(&mut guard, &granted_files);
        }
    }
    if !granted_files.is_empty() {
        let _ = app.emit("raivo-open-files", &granted_files);
        focus_main_window(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_arg_helpers_handle_multibyte_utf8_without_panicking() {
        for input in [
            "Āāēīūčģķļņšž",
            "Lāčplēsis.epub",
            "русскийязык.pdf",
            "中文测试日期.rbk",
            "🔥📚🎉✨🚀",
        ] {
            let _ = extract_openable_file_path(input, None);
        }
        let (links, files) = collect_launch_items_from_args(
            [
                "Āāēīūčģķļņšž",
                "Lāčplēsis.epub",
                "🔥📚🎉✨🚀",
                "RAIVO://subscribe?alias=Test",
            ],
            None,
        );
        assert_eq!(links, vec!["RAIVO://subscribe?alias=Test".to_owned()]);
        assert!(files.is_empty());
    }
}
