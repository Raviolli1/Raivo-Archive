//! Server-side filesystem path capability registry (`FsPathGrants`) for Tauri v2 IPC.
//!
//! Custom Rust `#[tauri::command]` handlers execute outside the frontend plugin capability
//! sandbox (`capabilities/default.json`). To prevent a compromised WebView or untrusted script
//! from reading arbitrary local files, overwriting arbitrary files via `export_*`, or launching
//! macOS `.app` bundles / Windows UNC (`\\host\share`) paths via `open_local_folder`, every
//! user-supplied local filesystem path accepted by custom IPC commands MUST originate from a
//! trusted native OS interaction recorded here:
//! - Native OS file/folder open & save dialogs (`tauri-plugin-dialog`)
//! - Native OS window drag-and-drop (`tauri::WindowEvent::DragDrop`)
//! - Native OS file associations / CLI launch arguments / single-instance events
//! - Server-owned app data directories (`books`, `exports`, `backups`, `published_shards`)

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Tracks canonical local paths explicitly authorized by the user during the running session.
#[derive(Debug, Default)]
pub struct FsPathGrants {
    read_files: HashSet<PathBuf>,
    read_dirs: HashSet<PathBuf>,
    storage_dirs: HashSet<PathBuf>,
    openable_dirs: HashSet<PathBuf>,
    write_files: HashMap<PathBuf, Vec<String>>,
}

impl FsPathGrants {
    /// Authorizes an existing regular non-symlink local file for read/import/inspect commands.
    pub fn grant_read_file(&mut self, path: &Path) -> Result<PathBuf, String> {
        let canonical = canonicalize_regular_local_file(path)?;
        self.read_files.insert(canonical.clone());
        Ok(canonical)
    }

    /// Verifies that `path` is an existing regular non-symlink local file previously granted by an
    /// OS picker, native drag-and-drop event, or OS file-open launch argument.
    pub fn verify_read_file(&self, path: &Path) -> Result<PathBuf, String> {
        let canonical = canonicalize_regular_local_file(path)?;
        if self.read_files.contains(&canonical) {
            Ok(canonical)
        } else {
            Err(format!(
                "Access denied: '{}' was not selected via the native file picker, drag-and-drop, or OS file open.",
                path.display()
            ))
        }
    }

    /// Authorizes an existing non-bundle, non-UNC local directory chosen via native folder picker.
    pub fn grant_read_dir(&mut self, dir: &Path) -> Result<PathBuf, String> {
        let canonical =
            reader_core::validate_local_directory_for_os(dir).map_err(|e| e.to_string())?;
        self.read_dirs.insert(canonical.clone());
        self.storage_dirs.insert(canonical.clone());
        self.openable_dirs.insert(canonical.clone());
        Ok(canonical)
    }

    /// Authorizes a directory specifically picked as the books storage location.
    pub fn grant_storage_dir(&mut self, dir: &Path) -> Result<PathBuf, String> {
        let canonical =
            reader_core::validate_local_directory_for_os(dir).map_err(|e| e.to_string())?;
        self.storage_dirs.insert(canonical.clone());
        self.openable_dirs.insert(canonical.clone());
        Ok(canonical)
    }

    /// Authorizes an app-created output directory (e.g., freshly published curator site) to be
    /// opened in the OS file manager.
    pub fn grant_openable_dir(&mut self, dir: &Path) -> Result<PathBuf, String> {
        let canonical =
            reader_core::validate_local_directory_for_os(dir).map_err(|e| e.to_string())?;
        self.openable_dirs.insert(canonical.clone());
        Ok(canonical)
    }

    /// Verifies that `dir` is a valid non-bundle, non-UNC directory previously picked by the user
    /// or residing under one of `extra_allowed_roots`.
    pub fn verify_read_dir(
        &self,
        dir: &Path,
        extra_allowed_roots: &[PathBuf],
    ) -> Result<PathBuf, String> {
        let canonical =
            reader_core::validate_local_directory_for_os(dir).map_err(|e| e.to_string())?;
        if self.read_dirs.contains(&canonical) {
            return Ok(canonical);
        }
        for root in extra_allowed_roots {
            if let Ok(canon_root) = fs::canonicalize(root) {
                if canonical == canon_root || canonical.starts_with(&canon_root) {
                    return Ok(canonical);
                }
            }
        }
        Err(format!(
            "Access denied: folder '{}' was not selected via the native folder picker.",
            dir.display()
        ))
    }

    /// Verifies that `dir` is authorized as a books storage directory (`pick_books_storage_folder`
    /// or `pick_folder_path`, or equal to the current effective books directory).
    pub fn verify_storage_dir(
        &self,
        dir: &Path,
        current_effective_books_dir: &Path,
    ) -> Result<PathBuf, String> {
        let canonical =
            reader_core::validate_local_directory_for_os(dir).map_err(|e| e.to_string())?;
        if self.storage_dirs.contains(&canonical) {
            return Ok(canonical);
        }
        if let Ok(cur) = fs::canonicalize(current_effective_books_dir) {
            if canonical == cur {
                return Ok(canonical);
            }
        }
        Err(format!(
            "Access denied: books storage folder '{}' must be selected with the Browse folder picker.",
            dir.display()
        ))
    }

    /// Authorizes an exact destination file path returned by the native Save dialog for one of
    /// `allowed_exts` (lowercase extensions without leading dot).
    pub fn grant_write_file(
        &mut self,
        path: &Path,
        allowed_exts: &[&str],
    ) -> Result<PathBuf, String> {
        let normalized = normalize_save_target_path(path)?;
        let ext = normalized
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .ok_or_else(|| {
                "Save destination must include a valid file extension.".to_owned()
            })?;
        if !allowed_exts.iter().any(|a| a.eq_ignore_ascii_case(&ext)) {
            return Err(format!(
                "Save destination extension '.{ext}' does not match allowed export extensions ({}).",
                allowed_exts.join(", ")
            ));
        }
        let entry = self.write_files.entry(normalized.clone()).or_default();
        for a in allowed_exts {
            let lower = a.to_ascii_lowercase();
            if !entry.contains(&lower) {
                entry.push(lower);
            }
        }
        Ok(normalized)
    }

    /// Verifies that an export `output_path` was explicitly returned by `pick_export_save_path`
    /// for a matching extension, OR is a direct non-symlink child inside `default_managed_dir`.
    pub fn verify_export_write_path(
        &self,
        raw: &Path,
        default_managed_dir: &Path,
        allowed_exts: &[&str],
    ) -> Result<PathBuf, String> {
        let normalized = normalize_save_target_path(raw)?;
        let ext = normalized
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .ok_or_else(|| "Export destination must include a valid file extension.".to_owned())?;
        if !allowed_exts.iter().any(|a| a.eq_ignore_ascii_case(&ext)) {
            return Err(format!(
                "Export extension '.{ext}' is not permitted for this command (expected {}).",
                allowed_exts.join(", ")
            ));
        }

        if let Some(granted_exts) = self.write_files.get(&normalized) {
            if granted_exts.iter().any(|g| g == &ext) {
                return Ok(normalized);
            }
        }

        if let Ok(canon_managed) = fs::canonicalize(default_managed_dir) {
            if normalized.parent() == Some(canon_managed.as_path()) {
                return Ok(normalized);
            }
        }

        Err(format!(
            "Access denied: export path '{}' was not chosen via the native Save dialog.",
            raw.display()
        ))
    }

    /// Verifies that a Publisher Studio `output_dir` was picked via `pick_folder_path`, matches a
    /// previously published profile's server-recorded output directory, or sits under
    /// `published_shards_root`.
    pub fn verify_publish_output_dir(
        &self,
        dir: &Path,
        published_shards_root: &Path,
        recorded_output_dirs: &[PathBuf],
    ) -> Result<PathBuf, String> {
        if dir.exists() {
            let canonical =
                reader_core::validate_local_directory_for_os(dir).map_err(|e| e.to_string())?;
            if self.read_dirs.contains(&canonical) {
                return Ok(canonical);
            }
            if let Ok(root) = fs::canonicalize(published_shards_root) {
                if canonical == root || canonical.starts_with(&root) {
                    return Ok(canonical);
                }
            }
            for rec in recorded_output_dirs {
                if let Ok(canon_rec) = fs::canonicalize(rec) {
                    if canonical == canon_rec {
                        return Ok(canonical);
                    }
                }
            }
            return Err(format!(
                "Access denied: publish output folder '{}' was not selected via the native folder picker.",
                dir.display()
            ));
        }

        // Non-existent target directory: only allow if its normalized path matches a server-recorded
        // profile directory or is inside `published_shards_root` with a valid parent.
        let normalized = normalize_save_target_path(dir)?;
        if let Ok(root) = fs::canonicalize(published_shards_root) {
            if normalized.starts_with(&root) {
                return Ok(normalized);
            }
        }
        for rec in recorded_output_dirs {
            if let Ok(norm_rec) = normalize_save_target_path(rec) {
                if normalized == norm_rec {
                    return Ok(normalized);
                }
            }
        }
        Err(format!(
            "Access denied: publish output folder '{}' was not selected via the native folder picker.",
            dir.display()
        ))
    }

    /// Verifies that `dir` is a valid non-bundle, non-UNC local directory AND belongs to an
    /// authorized Raivo output, library, published shard, or user-picked directory before opening
    /// it in the OS file manager.
    pub fn verify_openable_folder(
        &self,
        dir: &Path,
        managed_roots: &[PathBuf],
        exact_allowed_dirs: &[PathBuf],
    ) -> Result<PathBuf, String> {
        let canonical =
            reader_core::validate_local_directory_for_os(dir).map_err(|e| e.to_string())?;

        if self
            .openable_dirs
            .iter()
            .any(|g| canonical == *g || canonical.starts_with(g))
        {
            return Ok(canonical);
        }
        for root in managed_roots {
            if let Ok(canon_root) = fs::canonicalize(root) {
                if canonical == canon_root || canonical.starts_with(&canon_root) {
                    return Ok(canonical);
                }
            }
        }
        for exact in exact_allowed_dirs {
            if let Ok(canon_exact) = fs::canonicalize(exact) {
                if canonical == canon_exact {
                    return Ok(canonical);
                }
            }
        }

        Err(format!(
            "Access denied: folder '{}' is not an authorized Raivo library or output directory.",
            dir.display()
        ))
    }
}

/// Validates and canonicalizes an existing local regular (non-symlink, non-UNC) file path.
pub fn canonicalize_regular_local_file(path: &Path) -> Result<PathBuf, String> {
    let raw_str = path.to_string_lossy();
    if raw_str.trim().is_empty()
        || raw_str.starts_with(r"\\")
        || raw_str.starts_with("//")
        || raw_str.contains('\0')
    {
        return Err("Refusing to access empty, malformed, or UNC/network file path.".into());
    }

    let meta = fs::symlink_metadata(path)
        .map_err(|_| format!("Local file '{}' does not exist.", path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "Refusing to access symlink or non-regular file '{}'.",
            path.display()
        ));
    }

    let canonical = fs::canonicalize(path)
        .map_err(|e| format!("Failed to resolve canonical path '{}': {e}", path.display()))?;
    let canon_str = canonical.to_string_lossy();
    if canon_str.starts_with(r"\\?\UNC\") || canon_str.starts_with(r"\\?\unc\") {
        return Err("Refusing to access network UNC file path.".into());
    }
    Ok(canonical)
}

/// Normalizes a save-target path (whose final file may not yet exist) by rejecting UNC paths,
/// traversal (`..`), NUL bytes, symlinks, directories, and macOS bundle parent directories.
pub fn normalize_save_target_path(raw: &Path) -> Result<PathBuf, String> {
    let raw_str = raw.to_string_lossy();
    if raw_str.trim().is_empty()
        || raw_str.starts_with(r"\\")
        || raw_str.starts_with("//")
        || raw_str.contains('\0')
    {
        return Err("Refusing empty, malformed, or UNC/network output path.".into());
    }
    if raw
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("Refusing output path containing '..' traversal segments.".into());
    }

    let file_name = raw
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Output path must end with a valid UTF-8 filename.".to_owned())?;
    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name.starts_with('-')
    {
        return Err(format!("Refusing unsafe output filename '{file_name}'."));
    }

    let parent = raw
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "Output path must include an existing parent directory.".to_owned())?;
    let canonical_parent =
        reader_core::validate_local_directory_for_os(parent).map_err(|e| e.to_string())?;
    let candidate = canonical_parent.join(file_name);

    if let Ok(meta) = fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() || meta.file_type().is_dir() {
            return Err(format!(
                "Refusing to overwrite symlink or directory at '{}'.",
                candidate.display()
            ));
        }
    }

    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_block_arbitrary_read_write_storage_and_folder_launch() {
        let base = std::env::temp_dir().join(format!(
            "raivo-fs-grants-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let books_dir = base.join("books");
        let exports_dir = base.join("exports");
        let published_dir = base.join("published_shards");
        let user_dir = base.join("user_docs");
        let secret_dir = base.join("secrets");
        let evil_app = base.join("Calculator.app");
        for d in [
            &books_dir,
            &exports_dir,
            &published_dir,
            &user_dir,
            &secret_dir,
            &evil_app,
        ] {
            fs::create_dir_all(d).unwrap();
        }

        let secret_file = secret_dir.join("id_rsa");
        fs::write(&secret_file, b"-----BEGIN OPENSSH PRIVATE KEY-----").unwrap();
        let picked_book = user_dir.join("novel.epub");
        fs::write(&picked_book, b"PK\x03\x04fake-epub").unwrap();

        let mut grants = FsPathGrants::default();

        // 1. Ungranted read is rejected; granted read succeeds.
        assert!(grants.verify_read_file(&secret_file).is_err());
        assert!(grants.verify_read_file(&picked_book).is_err());
        grants.grant_read_file(&picked_book).unwrap();
        assert!(grants.verify_read_file(&picked_book).is_ok());
        assert!(grants.verify_read_file(&secret_file).is_err());

        // 2. Arbitrary export_write target outside managed exports_dir is rejected.
        let evil_export = secret_dir.join("bashrc.epub");
        assert!(grants
            .verify_export_write_path(&evil_export, &exports_dir, &["epub"])
            .is_err());
        // Direct child of managed exports_dir with matching extension succeeds.
        let managed_export = exports_dir.join("book.epub");
        assert!(grants
            .verify_export_write_path(&managed_export, &exports_dir, &["epub"])
            .is_ok());
        // Wrong extension in managed exports_dir is rejected.
        assert!(grants
            .verify_export_write_path(&exports_dir.join("evil.sh"), &exports_dir, &["epub"])
            .is_err());
        // Save-dialog-granted path succeeds ONLY for its granted extension.
        let picked_export = user_dir.join("out.epub");
        grants.grant_write_file(&picked_export, &["epub"]).unwrap();
        assert!(grants
            .verify_export_write_path(&picked_export, &exports_dir, &["epub"])
            .is_ok());
        assert!(grants
            .verify_export_write_path(&picked_export, &exports_dir, &["html"])
            .is_err());
        assert!(grants
            .verify_export_write_path(&user_dir.join("../secrets/out.epub"), &exports_dir, &["epub"])
            .is_err());

        // 3. Storage dir requires grant or current effective_books_dir.
        assert!(grants.verify_storage_dir(&secret_dir, &books_dir).is_err());
        assert!(grants.verify_storage_dir(&books_dir, &books_dir).is_ok());
        grants.grant_storage_dir(&user_dir).unwrap();
        assert!(grants.verify_storage_dir(&user_dir, &books_dir).is_ok());

        // 4. open_local_folder blocks arbitrary dirs, macOS .app bundles, and UNC paths.
        assert!(grants
            .verify_openable_folder(
                &secret_dir,
                std::slice::from_ref(&published_dir),
                std::slice::from_ref(&books_dir),
            )
            .is_err());
        assert!(grants
            .verify_openable_folder(
                &evil_app,
                std::slice::from_ref(&base),
                std::slice::from_ref(&evil_app),
            )
            .is_err());
        assert!(grants
            .verify_openable_folder(
                Path::new(r"\\attacker.example\share"),
                std::slice::from_ref(&published_dir),
                std::slice::from_ref(&books_dir),
            )
            .is_err());
        assert!(grants
            .verify_openable_folder(
                &books_dir,
                std::slice::from_ref(&published_dir),
                std::slice::from_ref(&books_dir),
            )
            .is_ok());

        // 5. Renamed bundle directory containing Contents/Info.plist is also rejected.
        let stealth_bundle = published_dir.join("innocent_name");
        fs::create_dir_all(stealth_bundle.join("Contents")).unwrap();
        fs::write(stealth_bundle.join("Contents").join("Info.plist"), b"<plist/>").unwrap();
        assert!(grants
            .verify_openable_folder(&stealth_bundle, std::slice::from_ref(&published_dir), &[])
            .is_err());

        let _ = fs::remove_dir_all(&base);
    }
}
