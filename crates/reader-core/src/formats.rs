//! Pure-Rust international book format parsers (`FB2`, `FB2.ZIP`, `CBZ`, `TXT`)
//! built on top of [`container_index::zip::scan_zip`], `flate2`, and the XSS-safe
//! reader sanitizer in [`crate::epub`].
//!
//! Zero external C/C++ codec dependencies — works identically on Linux, Windows MSVC,
//! macOS, Android, and iOS.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use archive_schema::CompressionFlag;
use base64::Engine as _;
use container_index::zip::{scan_zip, ZipEntryLocation};
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};

use crate::epub::{
    count_plain_words, decode_xml_entities, extract_tag_text, parse_epub_file,
    sanitize_reader_html, strip_html_tags, EpubChapter, ParsedEpubBook,
};
use crate::error::ReaderCoreError;

/// Strict allowlist of non-executable canonical book extensions permitted both for on-disk
/// rolling-cache filenames (`{sha256}.{ext}`) and for external OS system-reader launch.
///
/// Executable, script, shortcut, bundle, installer, Office-macro, active web, and inert
/// quarantine extensions (`.exe`, `.bat`, `.cmd`, `.msi`, `.ps1`, `.vbs`, `.js`, `.hta`,
/// `.lnk`, `.url`, `.command`, `.scpt`, `.terminal`, `.app`, `.dmg`, `.pkg`, `.sh`, `.desktop`,
/// `.html`, `.svg`, `.jar`, `.docm`, `.bin`, etc.) are explicitly excluded.
pub const SAFE_BOOK_EXTENSIONS: &[&str] = &[
    "rbk", "epub", "pdf", "fb2", "cbz", "cbr", "djvu", "mobi", "azw3", "txt", "md",
];

/// Exact set of safe non-executable on-disk extensions permitted for OS external-viewer launch.
pub const SAFE_EXTERNAL_BOOK_EXTENSIONS: &[&str] = SAFE_BOOK_EXTENSIONS;

/// Maximum header bytes inspected when checking for disguised native executables / OS launchers.
const EXTERNAL_MAGIC_INSPECT_BYTES: usize = 4096;

/// Maximum inline binary image size (`2 MiB`) embedded from an FB2 `<binary>` element.
const MAX_FB2_INLINE_IMAGE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum CBZ page image size (`32 MiB`) served to the built-in comic viewer.
const MAX_CBZ_PAGE_BYTES: usize = 32 * 1024 * 1024;
/// Target word budget per auto-chunked plaintext chapter when no explicit chapter headings exist.
const TXT_CHAPTER_WORD_TARGET: usize = 3_000;

/// Metadata for a single image page inside a `.cbz` comic/manga/scanned-book archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComicPageInfo {
    pub index: usize,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
}

/// Table of pages returned when opening a `.cbz` archive in the built-in viewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedComicBook {
    pub title: String,
    pub page_count: usize,
    pub pages: Vec<ComicPageInfo>,
}

/// Decoded single `.cbz` image page payload ready for `<img src="data:...">` rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComicPagePayload {
    pub index: usize,
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

/// Normalizes a book format/extension string against [`SAFE_BOOK_EXTENSIONS`], returning
/// `Some(canonical_ext)` only for recognized non-executable ebook formats and known aliases.
///
/// Rejects path separators, traversal sequences, control characters, executable/script
/// extensions, and unrecognized formats (returning `None`).
pub fn normalize_safe_book_extension(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim().trim_start_matches('.');
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed
            .bytes()
            .any(|b| b == b'/' || b == b'\\' || b == 0 || b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "rbk" | "rbook" => Some("rbk"),
        "epub" => Some("epub"),
        "pdf" => Some("pdf"),
        "fb2" | "fb2.zip" => Some("fb2"),
        "cbz" => Some("cbz"),
        "cbr" => Some("cbr"),
        "djvu" | "djv" => Some("djvu"),
        "mobi" | "prc" => Some("mobi"),
        "azw3" | "azw" => Some("azw3"),
        "txt" | "text" => Some("txt"),
        "md" | "markdown" => Some("md"),
        _ => None,
    }
}

/// Sanitizes an untrusted catalog or file format string into a safe rolling-cache extension.
///
/// Recognized non-executable ebook formats normalize to an entry in [`SAFE_BOOK_EXTENSIONS`];
/// any unrecognized, executable, script, or path-traversal value falls back to `"bin"` (which
/// is quarantined from OS external-viewer launches).
pub fn sanitize_cached_book_extension(raw: &str) -> &'static str {
    normalize_safe_book_extension(raw).unwrap_or("bin")
}

/// Returns `true` when `raw` represents a safe non-executable ebook format permitted to open
/// in an external OS viewer.
pub fn is_safe_external_book_format(raw: &str) -> bool {
    normalize_safe_book_extension(raw).is_some()
}

/// Detects native binary executable or OS launcher headers disguised under a book extension.
fn detect_dangerous_executable_magic(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x7fELF") {
        return Some("ELF executable");
    }
    if head.len() >= 4
        && matches!(
            &head[..4],
            [0xFE, 0xED, 0xFA, 0xCE]
                | [0xFE, 0xED, 0xFA, 0xCF]
                | [0xCE, 0xFA, 0xED, 0xFE]
                | [0xCF, 0xFA, 0xED, 0xFE]
                | [0xCA, 0xFE, 0xBA, 0xBE]
                | [0xBE, 0xBA, 0xFE, 0xCA]
        )
    {
        return Some("Mach-O / Java binary");
    }
    if head.starts_with(&[0x4C, 0x00, 0x00, 0x00, 0x01, 0x14, 0x02, 0x00]) {
        return Some("Windows shell shortcut (.lnk)");
    }
    if head.starts_with(b"MZ") && head.len() >= 64 {
        let e_lfanew = u32::from_le_bytes([head[60], head[61], head[62], head[63]]) as usize;
        if e_lfanew >= 64
            && e_lfanew.saturating_add(4) <= head.len()
            && &head[e_lfanew..e_lfanew + 4] == b"PE\0\0"
        {
            return Some("Windows PE executable");
        }
    }
    let trimmed = head
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(head)
        .iter()
        .skip_while(|b| b.is_ascii_whitespace())
        .copied()
        .take(32)
        .collect::<Vec<u8>>();
    if trimmed.starts_with(b"[Desktop Entry]") {
        return Some("Freedesktop desktop launcher");
    }
    None
}

/// Returns `true` strictly for Windows extended-length local drive paths such as
/// `\\?\C:\Users\alice\book.epub` (returned by `std::fs::canonicalize` on Windows).
/// Rejects `\\?\UNC\...`, `\\.\...`, `\\?\Volume{...}\...`, and all network/share prefixes.
pub fn is_windows_verbatim_local_drive_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 7
        && raw.starts_with(r"\\?\")
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && bytes[6] == b'\\'
}

/// Returns `true` for UNC, SMB, device, or extended non-drive paths (`\\host\share`,
/// `//host/share`, `\\?\UNC\...`, `\\.\...`, `\\?\Volume{...}\...`), while permitting
/// local Windows verbatim drive paths (`\\?\C:\...`).
pub fn is_unc_or_network_path(raw: &str) -> bool {
    raw.starts_with("//") || (raw.starts_with(r"\\") && !is_windows_verbatim_local_drive_path(raw))
}

/// Validates a local book file path right before launching it in an external OS viewer.
///
/// Enforces:
/// 1. Path is a non-UNC regular file (never a symlink, directory, or macOS `.app` bundle).
/// 2. On Unix, executable permission bits (`0o111`) are not set.
/// 3. Canonicalized filename does not begin with `-` and carries an exact extension in
///    [`SAFE_EXTERNAL_BOOK_EXTENSIONS`].
/// 4. File header does not match a disguised native executable or OS launcher (PE/ELF/Mach-O/LNK/Desktop).
pub fn validate_external_book_path(path: &Path) -> Result<PathBuf, ReaderCoreError> {
    let raw_str = path.to_string_lossy();
    if raw_str.is_empty() || is_unc_or_network_path(&raw_str) {
        return Err(ReaderCoreError::InvalidRequest(
            "refusing to launch empty or UNC/network path in system reader".into(),
        ));
    }

    let meta = fs::symlink_metadata(path).map_err(|_| {
        ReaderCoreError::InvalidRequest(format!(
            "local book file '{}' is missing from disk",
            path.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "refusing to launch non-regular or symlinked path '{}' in system reader",
            path.display()
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "refusing to launch executable file '{}' in system reader",
                path.display()
            )));
        }
    }

    let canonical = fs::canonicalize(path).map_err(|e| {
        ReaderCoreError::InvalidRequest(format!(
            "failed to resolve canonical book path '{}': {e}",
            path.display()
        ))
    })?;
    let canonical_str = canonical.to_string_lossy();
    if is_unc_or_network_path(&canonical_str) {
        return Err(ReaderCoreError::InvalidRequest(
            "refusing to launch network UNC path in system reader".into(),
        ));
    }

    let file_name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            ReaderCoreError::InvalidRequest("book file has an invalid filename".into())
        })?;
    if file_name.is_empty()
        || file_name.starts_with('-')
        || file_name.starts_with('.')
        || file_name.contains('\0')
    {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "refusing to launch unsafe book filename '{file_name}' in system reader"
        )));
    }

    let on_disk_ext = canonical
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| {
            ReaderCoreError::InvalidRequest(
                "refusing to launch extensionless book file in system reader".into(),
            )
        })?;
    if !SAFE_EXTERNAL_BOOK_EXTENSIONS
        .iter()
        .any(|allowed| *allowed == on_disk_ext)
    {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "format '.{on_disk_ext}' is blocked from opening in an external system viewer for security; only verified ebook formats ({}) are allowed",
            SAFE_EXTERNAL_BOOK_EXTENSIONS.join(", ")
        )));
    }

    let mut file = fs::File::open(&canonical)?;
    let mut head = vec![0u8; EXTERNAL_MAGIC_INSPECT_BYTES];
    let n = file.read(&mut head)?;
    head.truncate(n);
    if let Some(kind) = detect_dangerous_executable_magic(&head) {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "refusing to launch '{}' in system reader: file header matches {kind}",
            file_name
        )));
    }

    Ok(canonical)
}

/// Validates a cached library book prior to launching it in the user's external system viewer.
///
/// In addition to [`validate_external_book_path`], enforces that `declared_format` is a safe
/// non-executable ebook format matching the on-disk extension and that the canonicalized file
/// resides strictly inside `expected_books_dir`.
pub fn validate_external_book_file(
    path: &Path,
    expected_books_dir: &Path,
    declared_format: &str,
) -> Result<PathBuf, ReaderCoreError> {
    let declared_norm = normalize_safe_book_extension(declared_format).ok_or_else(|| {
        ReaderCoreError::InvalidRequest(format!(
            "format '{}' is not an allowed ebook format and cannot be opened in an external system viewer",
            declared_format.trim()
        ))
    })?;

    let canonical = validate_external_book_path(path)?;

    let canonical_root = fs::canonicalize(expected_books_dir).map_err(|e| {
        ReaderCoreError::InvalidRequest(format!(
            "failed to resolve library books directory '{}': {e}",
            expected_books_dir.display()
        ))
    })?;
    if !canonical.starts_with(&canonical_root) {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "refusing to launch book outside library cache directory: '{}'",
            canonical.display()
        )));
    }

    let disk_ext = canonical
        .extension()
        .and_then(|e| e.to_str())
        .and_then(normalize_safe_book_extension);
    if disk_ext != Some(declared_norm) {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "cached book extension mismatch (declared '{declared_norm}', on disk '{}')",
            canonical
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("<none>")
        )));
    }

    Ok(canonical)
}

/// Directory extensions that macOS LaunchServices / `open` treats as executable packages or
/// bundles rather than plain Finder folders.
const DANGEROUS_BUNDLE_DIR_EXTS: &[&str] = &[
    "app",
    "appex",
    "bundle",
    "action",
    "workflow",
    "prefpane",
    "pkg",
    "mpkg",
    "scptd",
    "plugin",
    "qlgenerator",
    "mdimporter",
    "saver",
    "framework",
    "kext",
    "xpc",
    "service",
    "terminal",
    "command",
    "inetloc",
    "webloc",
    "fileloc",
    "dmg",
    "sparsebundle",
    "sparseimage",
];

fn has_dangerous_bundle_dir_name(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    DANGEROUS_BUNDLE_DIR_EXTS.iter().any(|b| *b == lower)
}

/// Validates a local directory prior to opening it in the OS file manager (`explorer.exe` /
/// `open` / `xdg-open`) or authorizing it as a local workspace/storage directory.
///
/// Rejects:
/// - Empty or Windows/POSIX UNC network paths (`\\host\share`, `//host/share`, `\\?\UNC\...`)
///   so opening a folder can never trigger outbound SMB authentication outside Tor/I2P.
/// - Symlinked directories and non-directory paths.
/// - macOS application/package bundles (`.app`, `.workflow`, `.bundle`, `.pkg`, `.scptd`, etc.)
///   and any directory containing `Contents/Info.plist` so `open` cannot execute bundles.
/// - Filenames beginning with `-` (preventing CLI flag injection).
pub fn validate_local_directory_for_os(dir: &Path) -> Result<PathBuf, ReaderCoreError> {
    let raw_str = dir.to_string_lossy();
    if raw_str.trim().is_empty()
        || is_unc_or_network_path(&raw_str)
        || raw_str.contains('\0')
    {
        return Err(ReaderCoreError::InvalidRequest(
            "refusing to access empty, malformed, or UNC/network directory path".into(),
        ));
    }

    if has_dangerous_bundle_dir_name(dir) {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "refusing to open macOS bundle/package directory '{}'",
            dir.display()
        )));
    }

    let meta = fs::symlink_metadata(dir).map_err(|_| {
        ReaderCoreError::InvalidRequest(format!("folder '{}' does not exist", dir.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "refusing to open non-directory or symlinked folder '{}'",
            dir.display()
        )));
    }

    let canonical = fs::canonicalize(dir).map_err(|e| {
        ReaderCoreError::InvalidRequest(format!(
            "failed to resolve canonical directory '{}': {e}",
            dir.display()
        ))
    })?;
    let canonical_str = canonical.to_string_lossy();
    if is_unc_or_network_path(&canonical_str) {
        return Err(ReaderCoreError::InvalidRequest(
            "refusing to open network UNC directory".into(),
        ));
    }

    if let Some(name) = canonical.file_name().and_then(|n| n.to_str()) {
        if name.starts_with('-') {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "refusing to open directory with unsafe leading-dash name '{name}'"
            )));
        }
    }

    if has_dangerous_bundle_dir_name(&canonical)
        || canonical.join("Contents").join("Info.plist").is_file()
    {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "refusing to open macOS application bundle directory '{}'",
            canonical.display()
        )));
    }

    Ok(canonical)
}

/// Validates that local book bytes match the expected file header magic for `ext` before
/// importing into the local library cache and promoting to Hot BitTorrent v2 seeding.
pub fn validate_imported_book_magic(bytes: &[u8], ext: &str) -> Result<(), ReaderCoreError> {
    if bytes.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "cannot import an empty file into the library".into(),
        ));
    }
    let norm = normalize_safe_book_extension(ext).ok_or_else(|| {
        ReaderCoreError::InvalidRequest(format!(
            "unsupported book format '{ext}'; only verified ebook formats ({}) can be imported",
            SAFE_BOOK_EXTENSIONS.join(", ")
        ))
    })?;

    if let Some(kind) = detect_dangerous_executable_magic(bytes) {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "refusing to import file whose header matches {kind}"
        )));
    }

    match norm {
        "rbk" => {
            if !crate::canonical::is_rbk_bytes(bytes) {
                return Err(ReaderCoreError::InvalidRequest(
                    "file does not have a valid canonical Raivo Book (.rbk) header".into(),
                ));
            }
        }
        "pdf" => {
            if !bytes.starts_with(b"%PDF-") {
                return Err(ReaderCoreError::InvalidRequest(
                    "file does not start with a valid %PDF- header".into(),
                ));
            }
        }
        "epub" | "cbz" => {
            if !bytes.starts_with(b"PK\x03\x04") {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "file does not start with a valid ZIP header for .{}",
                    norm
                )));
            }
        }
        "djvu" => {
            if !bytes.starts_with(b"AT&TFORM") {
                return Err(ReaderCoreError::InvalidRequest(
                    "file does not start with a valid DjVu (AT&TFORM) header".into(),
                ));
            }
        }
        "cbr" => {
            if !bytes.starts_with(b"Rar!") {
                return Err(ReaderCoreError::InvalidRequest(
                    "file does not start with a valid RAR (Rar!) header for .cbr".into(),
                ));
            }
        }
        "fb2" => {
            if !bytes.starts_with(b"PK\x03\x04") {
                let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
                if !head.contains("<fictionbook") && !head.contains("<?xml") {
                    return Err(ReaderCoreError::InvalidRequest(
                        "file does not contain a valid FictionBook (.fb2) XML header".into(),
                    ));
                }
            }
        }
        "mobi" | "azw3" => {
            if bytes.len() < 68
                || (&bytes[60..68] != b"BOOKMOBI" && &bytes[60..68] != b"TEXtREAd")
            {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "file does not have a valid Mobipocket/PalmDOC header for .{}",
                    norm
                )));
            }
        }
        "txt" | "md" if bytes[..bytes.len().min(8192)].contains(&0) => {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "refusing to import binary data containing NUL bytes as .{}",
                norm
            )));
        }
        _ => {}
    }

    Ok(())
}

/// Unified reflowable reader entry point dispatching `rbk`/`rbook`, `epub`, `fb2`/`fb2.zip`, and `txt`/`md`.
pub fn parse_readable_book_file(
    path: &Path,
    format_hint: &str,
    title_hint: &str,
) -> Result<ParsedEpubBook, ReaderCoreError> {
    parse_readable_book_file_with_assets(path, format_hint, title_hint, &[])
}

/// Same as [`parse_readable_book_file`], additionally supplying local Tier 2 [`corpus_pack::GlobalAssetPool`]
/// directories for resolving deduplicated covers and figures inside `.rbk` books.
pub fn parse_readable_book_file_with_assets(
    path: &Path,
    format_hint: &str,
    title_hint: &str,
    asset_pools: &[&Path],
) -> Result<ParsedEpubBook, ReaderCoreError> {
    let fmt = normalize_format_hint(format_hint, path);
    if fmt == "rbk" || crate::canonical::is_rbk_file(path) {
        return crate::canonical::parse_rbk_file(path, asset_pools);
    }
    match fmt.as_str() {
        "epub" => parse_epub_file(path),
        "fb2" => parse_fb2_file(path),
        "txt" | "md" | "text" => parse_txt_file(path, title_hint),
        other => Err(ReaderCoreError::EpubParse(format!(
            "format '{other}' is not a reflowable text format; use PDF, CBZ, or System Reader"
        ))),
    }
}

/// Normalizes a format string or path double-extension (e.g., `.fb2.zip` -> `"fb2"`, `.rbook` -> `"rbk"`)
/// strictly against [`SAFE_BOOK_EXTENSIONS`], falling back to inert `"bin"` for unrecognized or
/// untrusted extensions.
pub fn normalize_format_hint(format_hint: &str, path: &Path) -> String {
    let lower_path = path.to_string_lossy().to_ascii_lowercase();
    if lower_path.ends_with(".fb2.zip") {
        return "fb2".to_owned();
    }
    if lower_path.ends_with(".rbook") {
        return "rbk".to_owned();
    }
    if let Some(safe) = normalize_safe_book_extension(format_hint) {
        return safe.to_owned();
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if let Some(safe) = normalize_safe_book_extension(ext) {
            return safe.to_owned();
        }
    }
    "bin".to_owned()
}

// ============================================================================
// FictionBook 2.0 (`.fb2` and `.fb2.zip`) Parser
// ============================================================================

/// Parses a FictionBook 2.0 (`.fb2` or zipped `.fb2.zip`) file from disk into ordered sanitized chapters.
pub fn parse_fb2_file(path: &Path) -> Result<ParsedEpubBook, ReaderCoreError> {
    let bytes = fs::read(path)?;
    parse_fb2_bytes(&bytes)
}

/// Parses raw `.fb2` XML or zipped `.fb2.zip` bytes into [`ParsedEpubBook`].
pub fn parse_fb2_bytes(bytes: &[u8]) -> Result<ParsedEpubBook, ReaderCoreError> {
    let xml_bytes = if bytes.starts_with(b"PK\x03\x04") {
        extract_fb2_from_zip(bytes)?
    } else {
        bytes.to_vec()
    };

    let xml = decode_xml_document_bytes(&xml_bytes);
    if !xml.to_ascii_lowercase().contains("<fictionbook") && !xml.to_ascii_lowercase().contains("<body") {
        return Err(ReaderCoreError::EpubParse(
            "file does not contain a valid FictionBook 2.0 (<FictionBook>) document".into(),
        ));
    }

    let title_info = extract_tag_text(&xml, "title-info").unwrap_or_default();
    let title = extract_tag_text(&title_info, "book-title")
        .or_else(|| extract_tag_text(&xml, "book-title"))
        .map(|s| strip_html_tags(&decode_xml_entities(&s)).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Untitled FictionBook".to_owned());

    let author = extract_fb2_author(&title_info).or_else(|| extract_fb2_author(&xml));
    let language = extract_tag_text(&title_info, "lang")
        .or_else(|| extract_tag_text(&xml, "lang"))
        .map(|s| decode_xml_entities(&s).trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let binaries = extract_fb2_binaries(&xml);
    let body_raw = extract_primary_fb2_body(&xml).ok_or_else(|| {
        ReaderCoreError::EpubParse("FictionBook document contained no <body> element".into())
    })?;

    let mut chapters: Vec<EpubChapter> = Vec::new();
    let mut total_words = 0usize;

    // Include optional book <annotation> as an introductory blurb chapter when non-empty
    if let Some(annotation_raw) = extract_tag_text(&title_info, "annotation") {
        let ann_html = sanitize_reader_html(&fb2_fragment_to_html(&annotation_raw, &binaries));
        let ann_words = count_plain_words(&ann_html);
        if ann_words > 0 {
            total_words += ann_words;
            chapters.push(EpubChapter {
                index: 0,
                id: "fb2-annotation".to_owned(),
                href: "annotation".to_owned(),
                title: title.clone(),
                body_html: format!("<h1>{}</h1>{}", escape_html_text(&title), ann_html),
                word_count: ann_words,
            });
        }
    }

    let sections = split_top_level_tags(&body_raw, "section");
    if sections.is_empty() {
        let body_html = sanitize_reader_html(&fb2_fragment_to_html(&body_raw, &binaries));
        let words = count_plain_words(&body_html);
        if words > 0 || !body_html.trim().is_empty() {
            total_words += words;
            chapters.push(EpubChapter {
                index: chapters.len(),
                id: "fb2-body".to_owned(),
                href: "body".to_owned(),
                title: title.clone(),
                body_html,
                word_count: words,
            });
        }
    } else {
        for (idx, sec_raw) in sections.iter().enumerate() {
            let sec_title = extract_tag_text(sec_raw, "title")
                .map(|t| {
                    strip_html_tags(&decode_xml_entities(&t))
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| format!("Section {}", idx + 1));

            let body_html = sanitize_reader_html(&fb2_fragment_to_html(sec_raw, &binaries));
            let words = count_plain_words(&body_html);
            if words == 0 && !body_html.contains("<img") {
                continue;
            }
            total_words += words;
            chapters.push(EpubChapter {
                index: chapters.len(),
                id: format!("fb2-sec-{}", idx + 1),
                href: format!("section-{}", idx + 1),
                title: sec_title,
                body_html,
                word_count: words,
            });
        }
    }

    if chapters.is_empty() {
        return Err(ReaderCoreError::EpubParse(
            "FictionBook <body> contained no readable sections or text".into(),
        ));
    }

    Ok(ParsedEpubBook {
        title,
        author,
        language,
        chapters,
        total_words,
    })
}

fn extract_fb2_from_zip(zip_bytes: &[u8]) -> Result<Vec<u8>, ReaderCoreError> {
    let mut cursor = Cursor::new(zip_bytes);
    let entries = scan_zip(&mut cursor, false)?;
    let chosen = entries
        .iter()
        .find(|e| !e.path.ends_with('/') && e.path.to_ascii_lowercase().ends_with(".fb2"))
        .or_else(|| {
            entries
                .iter()
                .find(|e| !e.path.ends_with('/') && e.path.to_ascii_lowercase().ends_with(".xml"))
        })
        .ok_or_else(|| {
            ReaderCoreError::EpubParse("ZIP archive did not contain an .fb2 document".into())
        })?;
    unpack_zip_entry(zip_bytes, chosen, 64 * 1024 * 1024)
}

fn extract_fb2_author(xml: &str) -> Option<String> {
    let author_block = extract_tag_text(xml, "author")?;
    let mut parts = Vec::new();
    for tag in ["first-name", "middle-name", "last-name"] {
        if let Some(val) = extract_tag_text(&author_block, tag) {
            let clean = strip_html_tags(&decode_xml_entities(&val)).trim().to_owned();
            if !clean.is_empty() {
                parts.push(clean);
            }
        }
    }
    if parts.is_empty() {
        if let Some(nick) = extract_tag_text(&author_block, "nickname") {
            let clean = strip_html_tags(&decode_xml_entities(&nick)).trim().to_owned();
            if !clean.is_empty() {
                parts.push(clean);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn extract_primary_fb2_body(xml: &str) -> Option<String> {
    let bodies = split_top_level_tags(xml, "body");
    bodies.into_iter().next()
}

/// Extracts top-level `<tag ...>...</tag>` inner slices with proper nested-tag depth tracking.
fn split_top_level_tags(xml: &str, tag_name: &str) -> Vec<String> {
    let lower = xml.to_ascii_lowercase();
    let open_pat = format!("<{tag_name}");
    let close_pat = format!("</{tag_name}>");
    let bytes = lower.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(rel_open) = lower[pos..].find(&open_pat) else {
            break;
        };
        let open_idx = pos + rel_open;
        let after_name = open_idx + open_pat.len();
        let boundary_ok = bytes
            .get(after_name)
            .map(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
            .unwrap_or(false);
        if !boundary_ok {
            pos = after_name;
            continue;
        }
        let Some(rel_gt) = lower[after_name..].find('>') else {
            break;
        };
        let open_gt = after_name + rel_gt;
        // Skip self-closing `<section/>`
        if open_gt > open_idx && bytes[open_gt - 1] == b'/' {
            pos = open_gt + 1;
            continue;
        }

        let content_start = open_gt + 1;
        let mut depth = 1usize;
        let mut cursor = content_start;
        let mut found_end = None;

        while cursor < bytes.len() {
            let next_open = lower[cursor..].find(&open_pat).map(|r| cursor + r);
            let next_close = lower[cursor..].find(&close_pat).map(|r| cursor + r);

            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    let after_o = o + open_pat.len();
                    let ok = bytes
                        .get(after_o)
                        .map(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
                        .unwrap_or(false);
                    if ok {
                        if let Some(gt_rel) = lower[after_o..].find('>') {
                            let gt_idx = after_o + gt_rel;
                            if bytes[gt_idx - 1] != b'/' {
                                depth += 1;
                            }
                            cursor = gt_idx + 1;
                            continue;
                        }
                    }
                    cursor = after_o;
                }
                (_, Some(c)) => {
                    depth -= 1;
                    if depth == 0 {
                        found_end = Some((c, c + close_pat.len()));
                        break;
                    }
                    cursor = c + close_pat.len();
                }
                _ => break,
            }
        }

        if let Some((content_end, next_pos)) = found_end {
            out.push(xml[content_start..content_end].to_owned());
            pos = next_pos;
        } else {
            out.push(xml[content_start..].to_owned());
            break;
        }
    }

    out
}

fn matches_raster_image_magic(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" | "image/jpg" => bytes.len() >= 3 && bytes[0..3] == [0xFF, 0xD8, 0xFF],
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

fn extract_fb2_binaries(xml: &str) -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    let lower = xml.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0usize;

    while let Some(rel) = lower[pos..].find("<binary") {
        let start = pos + rel;
        let after_name = start + "<binary".len();
        let boundary_ok = bytes
            .get(after_name)
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/');
        if !boundary_ok {
            pos = after_name;
            continue;
        }
        let Some(gt_rel) = lower[after_name..].find('>') else {
            break;
        };
        let open_tag = &xml[start..=after_name + gt_rel];
        let body_start = after_name + gt_rel + 1;
        let Some(close_rel) = lower[body_start..].find("</binary>") else {
            break;
        };
        let raw_b64 = &xml[body_start..body_start + close_rel];
        pos = body_start + close_rel + "</binary>".len();

        let id = extract_attr_ci(open_tag, "id");
        let mime = extract_attr_ci(open_tag, "content-type")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let safe_mime = matches!(
            mime.as_str(),
            "image/jpeg" | "image/jpg" | "image/png" | "image/webp" | "image/gif"
        );
        if let Some(id_val) = id.filter(|s| !s.is_empty()) {
            if safe_mime && raw_b64.len() <= (MAX_FB2_INLINE_IMAGE_BYTES * 4) / 3 + 1024 {
                let cleaned_b64: String =
                    raw_b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
                if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(&cleaned_b64) {
                    if !decoded.is_empty()
                        && decoded.len() <= MAX_FB2_INLINE_IMAGE_BYTES
                        && matches_raster_image_magic(&mime, &decoded)
                    {
                        let norm_mime = if mime == "image/jpg" {
                            "image/jpeg".to_owned()
                        } else {
                            mime
                        };
                        let canonical_b64 =
                            base64::engine::general_purpose::STANDARD.encode(&decoded);
                        map.insert(id_val, (norm_mime, canonical_b64));
                    }
                }
            }
        }
    }

    map
}

fn fb2_fragment_to_html(fragment: &str, binaries: &HashMap<String, (String, String)>) -> String {
    let mut out = String::with_capacity(fragment.len() + 128);
    let bytes = fragment.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(end_rel) = fragment[i..].find('>') {
                let raw_tag = &fragment[i..=i + end_rel];
                out.push_str(&convert_fb2_tag(raw_tag, binaries));
                i += end_rel + 1;
                continue;
            }
        }
        let ch = fragment[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn convert_fb2_tag(raw_tag: &str, binaries: &HashMap<String, (String, String)>) -> String {
    let trimmed = raw_tag.trim();
    if trimmed.starts_with("<!--") {
        return String::new();
    }
    let is_close = trimmed.starts_with("</");
    let inner = trimmed
        .trim_start_matches("</")
        .trim_start_matches('<')
        .trim_end_matches("/>")
        .trim_end_matches('>')
        .trim();
    let name = inner
        .split(|c: char| c.is_ascii_whitespace() || c == '/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    match (name.as_str(), is_close) {
        ("title", false) => "<h2>".to_owned(),
        ("title", true) => "</h2>".to_owned(),
        ("subtitle", false) => "<h3>".to_owned(),
        ("subtitle", true) => "</h3>".to_owned(),
        ("p", false) => "<p>".to_owned(),
        ("p", true) => "</p>".to_owned(),
        ("emphasis", false) => "<em>".to_owned(),
        ("emphasis", true) => "</em>".to_owned(),
        ("strong", false) => "<strong>".to_owned(),
        ("strong", true) => "</strong>".to_owned(),
        ("strikethrough", false) => "<del>".to_owned(),
        ("strikethrough", true) => "</del>".to_owned(),
        ("sub", false) => "<sub>".to_owned(),
        ("sub", true) => "</sub>".to_owned(),
        ("sup", false) => "<sup>".to_owned(),
        ("sup", true) => "</sup>".to_owned(),
        ("code", false) => "<code>".to_owned(),
        ("code", true) => "</code>".to_owned(),
        ("epigraph" | "cite", false) => "<blockquote>".to_owned(),
        ("epigraph" | "cite", true) => "</blockquote>".to_owned(),
        ("poem" | "stanza", false) => "<div class=\"fb2-poem\">".to_owned(),
        ("poem" | "stanza", true) => "</div>".to_owned(),
        ("v", false) => "<p class=\"fb2-verse\">".to_owned(),
        ("v", true) => "</p>".to_owned(),
        ("text-author", false) => "<p class=\"fb2-author\"><em>".to_owned(),
        ("text-author", true) => "</em></p>".to_owned(),
        ("empty-line", _) => "<hr/>".to_owned(),
        ("section", false) => "<section>".to_owned(),
        ("section", true) => "</section>".to_owned(),
        ("image", false) => {
            if let Some(href) = extract_attr_ci(raw_tag, "l:href")
                .or_else(|| extract_attr_ci(raw_tag, "xlink:href"))
                .or_else(|| extract_attr_ci(raw_tag, "href"))
            {
                let key = href.trim().trim_start_matches('#');
                if let Some((mime, b64)) = binaries.get(key) {
                    return format!(
                        "<figure class=\"fb2-figure\"><img src=\"data:{mime};base64,{b64}\" alt=\"\" /></figure>"
                    );
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn extract_attr_ci(tag: &str, attr_name: &str) -> Option<String> {
    let lower_tag = tag.to_ascii_lowercase();
    let needle = attr_name.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower_tag[offset..].find(&needle) {
        let pos = offset + rel;
        let before_ok = pos == 0
            || lower_tag.as_bytes()[pos - 1].is_ascii_whitespace()
            || lower_tag.as_bytes()[pos - 1] == b'<';
        let after = pos + needle.len();
        let trimmed = tag[after..].trim_start();
        if before_ok && trimmed.starts_with('=') {
            let val_part = trimmed[1..].trim_start();
            if let Some(quote) = val_part.bytes().next().filter(|&b| b == b'"' || b == b'\'') {
                let inner = &val_part[1..];
                if let Some(end) = inner.find(quote as char) {
                    return Some(inner[..end].to_owned());
                }
            }
        }
        offset = after;
    }
    None
}

// ============================================================================
// Plaintext (`.txt` / `.md`) Parser
// ============================================================================

/// Parses a plaintext (`.txt` / `.md`) file into readable HTML chapters.
pub fn parse_txt_file(path: &Path, title_hint: &str) -> Result<ParsedEpubBook, ReaderCoreError> {
    let bytes = fs::read(path)?;
    let fallback = if title_hint.trim().is_empty() {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Untitled Text")
    } else {
        title_hint
    };
    parse_txt_bytes(&bytes, fallback)
}

/// Parses plaintext bytes into chapter-chunked [`ParsedEpubBook`].
pub fn parse_txt_bytes(bytes: &[u8], title_hint: &str) -> Result<ParsedEpubBook, ReaderCoreError> {
    let text = decode_text_bytes(bytes);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let raw_paragraphs: Vec<&str> = normalized
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();

    if raw_paragraphs.is_empty() {
        return Err(ReaderCoreError::EpubParse(
            "text file contained no readable content".into(),
        ));
    }

    let title = if title_hint.trim().is_empty() {
        "Untitled Text".to_owned()
    } else {
        title_hint.trim().to_owned()
    };

    let mut chapters: Vec<EpubChapter> = Vec::new();
    let mut current_title = title.clone();
    let mut current_html = String::new();
    let mut current_words = 0usize;
    let mut total_words = 0usize;

    let flush_chapter = |chapters: &mut Vec<EpubChapter>,
                         ch_title: &str,
                         html: &mut String,
                         words: &mut usize| {
        if html.is_empty() {
            return;
        }
        let idx = chapters.len();
        chapters.push(EpubChapter {
            index: idx,
            id: format!("txt-ch-{}", idx + 1),
            href: format!("part-{}", idx + 1),
            title: ch_title.to_owned(),
            body_html: std::mem::take(html),
            word_count: *words,
        });
        *words = 0;
    };

    for para in raw_paragraphs {
        let is_heading = looks_like_chapter_heading(para);
        if is_heading && current_words >= 80 {
            flush_chapter(&mut chapters, &current_title, &mut current_html, &mut current_words);
            current_title = para.lines().next().unwrap_or(para).trim().to_owned();
        } else if !is_heading && current_words >= TXT_CHAPTER_WORD_TARGET {
            flush_chapter(&mut chapters, &current_title, &mut current_html, &mut current_words);
            current_title = format!("Part {}", chapters.len() + 1);
        }

        let para_words = para.split_whitespace().count();
        current_words += para_words;
        total_words += para_words;

        if is_heading {
            if chapters.is_empty() && current_html.is_empty() {
                current_title = para.lines().next().unwrap_or(para).trim().to_owned();
            }
            current_html.push_str("<h2>");
            current_html.push_str(&escape_html_text(para));
            current_html.push_str("</h2>\n");
        } else {
            current_html.push_str("<p>");
            current_html.push_str(&escape_html_text(para).replace('\n', "<br/>"));
            current_html.push_str("</p>\n");
        }
    }

    flush_chapter(&mut chapters, &current_title, &mut current_html, &mut current_words);

    Ok(ParsedEpubBook {
        title,
        author: None,
        language: None,
        chapters,
        total_words,
    })
}

fn looks_like_chapter_heading(para: &str) -> bool {
    if para.len() > 96 || para.contains('\n') {
        return false;
    }
    let trimmed = para.trim();
    if trimmed.starts_with("# ") || trimmed.starts_with("## ") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("chapter ")
        || lower.starts_with("part ")
        || lower.starts_with("book ")
        || lower.starts_with("глава ")
        || lower.starts_with("часть ")
        || lower.starts_with("chapitre ")
        || lower.starts_with("kapitel ")
        || lower.starts_with("capítulo ")
        || lower.starts_with("capitulo ")
}

// ============================================================================
// Comic / Manga / Scanned Book Archive (`.cbz`) Reader
// ============================================================================

/// Scans a `.cbz` ZIP archive and returns its naturally sorted image page list.
pub fn inspect_cbz_file(path: &Path, title_hint: &str) -> Result<ParsedComicBook, ReaderCoreError> {
    let bytes = fs::read(path)?;
    inspect_cbz_bytes(&bytes, title_hint)
}

/// Scans `.cbz` ZIP bytes and returns its naturally sorted image page list.
pub fn inspect_cbz_bytes(bytes: &[u8], title_hint: &str) -> Result<ParsedComicBook, ReaderCoreError> {
    let image_entries = list_sorted_cbz_entries(bytes)?;
    if image_entries.is_empty() {
        return Err(ReaderCoreError::EpubParse(
            "CBZ archive contained no supported image pages (.jpg, .png, .webp, .gif)".into(),
        ));
    }

    let pages: Vec<ComicPageInfo> = image_entries
        .into_iter()
        .enumerate()
        .map(|(index, (entry, mime))| ComicPageInfo {
            index,
            name: entry.path,
            mime_type: mime.to_owned(),
            size_bytes: entry.uncompressed_size,
        })
        .collect();

    Ok(ParsedComicBook {
        title: if title_hint.trim().is_empty() {
            "Untitled Comic Archive".to_owned()
        } else {
            title_hint.trim().to_owned()
        },
        page_count: pages.len(),
        pages,
    })
}

/// Extracts and Base64-encodes a single image page (`0`-indexed) from a `.cbz` archive on disk.
pub fn read_cbz_page_file(
    path: &Path,
    page_index: usize,
) -> Result<ComicPagePayload, ReaderCoreError> {
    let bytes = fs::read(path)?;
    read_cbz_page_bytes(&bytes, page_index)
}

/// Extracts and Base64-encodes a single image page (`0`-indexed) from `.cbz` bytes.
pub fn read_cbz_page_bytes(
    bytes: &[u8],
    page_index: usize,
) -> Result<ComicPagePayload, ReaderCoreError> {
    let image_entries = list_sorted_cbz_entries(bytes)?;
    let (entry, mime) = image_entries.get(page_index).ok_or_else(|| {
        ReaderCoreError::InvalidRequest(format!(
            "CBZ page index {page_index} out of bounds (total pages: {})",
            image_entries.len()
        ))
    })?;
    let unpacked = unpack_zip_entry(bytes, entry, MAX_CBZ_PAGE_BYTES)?;
    Ok(ComicPagePayload {
        index: page_index,
        name: entry.path.clone(),
        mime_type: (*mime).to_owned(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(unpacked),
    })
}

fn list_sorted_cbz_entries(bytes: &[u8]) -> Result<Vec<(ZipEntryLocation, &'static str)>, ReaderCoreError> {
    let mut cursor = Cursor::new(bytes);
    let entries = scan_zip(&mut cursor, false)?;

    let mut image_entries: Vec<(ZipEntryLocation, &'static str)> = entries
        .into_iter()
        .filter_map(|entry| {
            if entry.path.ends_with('/') {
                return None;
            }
            let norm = entry.path.replace('\\', "/");
            if norm.starts_with("__MACOSX/")
                || norm
                    .rsplit('/')
                    .next()
                    .is_some_and(|fname| fname.starts_with('.'))
            {
                return None;
            }
            let mime = image_mime_for_path(&norm)?;
            Some((entry, mime))
        })
        .collect();

    image_entries.sort_by(|a, b| natural_cmp(&a.0.path, &b.0.path));
    Ok(image_entries)
}

fn image_mime_for_path(path: &str) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if lower.ends_with(".png") {
        Some("image/png")
    } else if lower.ends_with(".webp") {
        Some("image/webp")
    } else if lower.ends_with(".gif") {
        Some("image/gif")
    } else {
        None
    }
}

fn unpack_zip_entry(
    zip_bytes: &[u8],
    entry: &ZipEntryLocation,
    max_bytes: usize,
) -> Result<Vec<u8>, ReaderCoreError> {
    let start = entry.payload_offset as usize;
    let end = start
        .checked_add(entry.compressed_size as usize)
        .ok_or_else(|| ReaderCoreError::EpubParse("ZIP entry offset overflow".into()))?;
    if end > zip_bytes.len() {
        return Err(ReaderCoreError::EpubParse(format!(
            "ZIP entry '{}' exceeds buffer length",
            entry.path
        )));
    }
    let raw_slice = &zip_bytes[start..end];
    match entry.compression_flag {
        CompressionFlag::None => {
            if raw_slice.len() > max_bytes {
                return Err(ReaderCoreError::EpubParse(format!(
                    "ZIP entry '{}' exceeds {max_bytes} byte limit",
                    entry.path
                )));
            }
            Ok(raw_slice.to_vec())
        }
        CompressionFlag::ZipDeflate => {
            let mut dec = DeflateDecoder::new(raw_slice).take((max_bytes + 1) as u64);
            let mut out = Vec::with_capacity(entry.uncompressed_size.min(4 * 1024 * 1024) as usize);
            dec.read_to_end(&mut out)?;
            if out.len() > max_bytes {
                return Err(ReaderCoreError::EpubParse(format!(
                    "ZIP entry '{}' exceeds {max_bytes} byte limit after inflation",
                    entry.path
                )));
            }
            Ok(out)
        }
        _ => Err(ReaderCoreError::EpubParse(
            format!("unsupported ZIP compression for entry '{}'", entry.path),
        )),
    }
}

/// Natural case-insensitive filename comparison so `page2.jpg` sorts before `page10.jpg`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();

    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        na.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut nb = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        nb.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let ta = na.trim_start_matches('0');
                let tb = nb.trim_start_matches('0');
                let ord = ta
                    .len()
                    .cmp(&tb.len())
                    .then_with(|| ta.cmp(tb))
                    .then_with(|| na.len().cmp(&nb.len()));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(&ca), Some(&cb)) => {
                let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ia.next();
                ib.next();
            }
        }
    }
}

// ============================================================================
// International Text Decoding (UTF-8, UTF-16 LE/BE, CP1251, CP1257 Baltic, CP1252)
// ============================================================================

fn decode_xml_document_bytes(bytes: &[u8]) -> String {
    if let Some(decoded) = decode_utf16_bom(bytes) {
        return decoded;
    }
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let head = String::from_utf8_lossy(&stripped[..stripped.len().min(256)]).to_ascii_lowercase();
    if head.contains("windows-1251") || head.contains("cp1251") {
        return decode_single_byte_table(stripped, &CP1251_HIGH);
    }
    if head.contains("windows-1257")
        || head.contains("cp1257")
        || head.contains("iso-8859-13")
        || head.contains("latin7")
    {
        return decode_single_byte_table(stripped, &CP1257_HIGH);
    }
    if head.contains("windows-1252")
        || head.contains("cp1252")
        || head.contains("iso-8859-1")
        || head.contains("latin1")
    {
        return decode_single_byte_table(stripped, &CP1252_HIGH);
    }
    match std::str::from_utf8(stripped) {
        Ok(s) => s.to_owned(),
        Err(_) => decode_single_byte_table(stripped, &CP1251_HIGH),
    }
}

fn decode_text_bytes(bytes: &[u8]) -> String {
    if let Some(decoded) = decode_utf16_bom(bytes) {
        return decoded;
    }
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(stripped) {
        Ok(s) => s.to_owned(),
        Err(_) => decode_single_byte_table(stripped, &CP1251_HIGH),
    }
}

fn decode_utf16_bom(bytes: &[u8]) -> Option<String> {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    None
}

/// Complete Windows-1251 (`CP1251`) high-byte table (`0x80..=0xFF`) for legacy Russian,
/// Ukrainian, Bulgarian, Belarusian, and Serbian `.fb2` / `.txt` books.
#[rustfmt::skip]
const CP1251_HIGH: [char; 128] = [
    '\u{0402}', '\u{0403}', '\u{201A}', '\u{0453}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{20AC}', '\u{2030}', '\u{0409}', '\u{2039}', '\u{040A}', '\u{040C}', '\u{040B}', '\u{040F}',
    '\u{0452}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{FFFD}', '\u{2122}', '\u{0459}', '\u{203A}', '\u{045A}', '\u{045C}', '\u{045B}', '\u{045F}',
    '\u{00A0}', '\u{040E}', '\u{045E}', '\u{0408}', '\u{00A4}', '\u{0490}', '\u{00A6}', '\u{00A7}',
    '\u{0401}', '\u{00A9}', '\u{0404}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{0407}',
    '\u{00B0}', '\u{00B1}', '\u{0406}', '\u{0456}', '\u{0491}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{0451}', '\u{2116}', '\u{0454}', '\u{00BB}', '\u{0458}', '\u{0405}', '\u{0455}', '\u{0457}',
    '\u{0410}', '\u{0411}', '\u{0412}', '\u{0413}', '\u{0414}', '\u{0415}', '\u{0416}', '\u{0417}',
    '\u{0418}', '\u{0419}', '\u{041A}', '\u{041B}', '\u{041C}', '\u{041D}', '\u{041E}', '\u{041F}',
    '\u{0420}', '\u{0421}', '\u{0422}', '\u{0423}', '\u{0424}', '\u{0425}', '\u{0426}', '\u{0427}',
    '\u{0428}', '\u{0429}', '\u{042A}', '\u{042B}', '\u{042C}', '\u{042D}', '\u{042E}', '\u{042F}',
    '\u{0430}', '\u{0431}', '\u{0432}', '\u{0433}', '\u{0434}', '\u{0435}', '\u{0436}', '\u{0437}',
    '\u{0438}', '\u{0439}', '\u{043A}', '\u{043B}', '\u{043C}', '\u{043D}', '\u{043E}', '\u{043F}',
    '\u{0440}', '\u{0441}', '\u{0442}', '\u{0443}', '\u{0444}', '\u{0445}', '\u{0446}', '\u{0447}',
    '\u{0448}', '\u{0449}', '\u{044A}', '\u{044B}', '\u{044C}', '\u{044D}', '\u{044E}', '\u{044F}',
];

/// Complete Windows-1257 (`CP1257`) high-byte table (`0x80..=0xFF`) for legacy Latvian,
/// Lithuanian, and Estonian `.fb2` books.
#[rustfmt::skip]
const CP1257_HIGH: [char; 128] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{FFFD}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{FFFD}', '\u{2030}', '\u{FFFD}', '\u{2039}', '\u{FFFD}', '\u{00A8}', '\u{02C7}', '\u{00B8}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{FFFD}', '\u{2122}', '\u{FFFD}', '\u{203A}', '\u{FFFD}', '\u{00AF}', '\u{02DB}', '\u{FFFD}',
    '\u{00A0}', '\u{FFFD}', '\u{00A2}', '\u{00A3}', '\u{00A4}', '\u{FFFD}', '\u{00A6}', '\u{00A7}',
    '\u{00D8}', '\u{00A9}', '\u{0156}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{00C6}',
    '\u{00B0}', '\u{00B1}', '\u{00B2}', '\u{00B3}', '\u{00B4}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{00F8}', '\u{00B9}', '\u{0157}', '\u{00BB}', '\u{00BC}', '\u{00BD}', '\u{00BE}', '\u{00E6}',
    '\u{0104}', '\u{012E}', '\u{0100}', '\u{0106}', '\u{00C4}', '\u{00C5}', '\u{0118}', '\u{0112}',
    '\u{010C}', '\u{00C9}', '\u{0179}', '\u{0116}', '\u{0122}', '\u{0136}', '\u{012A}', '\u{013B}',
    '\u{0160}', '\u{0143}', '\u{0145}', '\u{00D3}', '\u{014C}', '\u{00D5}', '\u{00D6}', '\u{00D7}',
    '\u{0172}', '\u{0141}', '\u{015A}', '\u{016A}', '\u{00DC}', '\u{017B}', '\u{017D}', '\u{00DF}',
    '\u{0105}', '\u{012F}', '\u{0101}', '\u{0107}', '\u{00E4}', '\u{00E5}', '\u{0119}', '\u{0113}',
    '\u{010D}', '\u{00E9}', '\u{017A}', '\u{0117}', '\u{0123}', '\u{0137}', '\u{012B}', '\u{013C}',
    '\u{0161}', '\u{0144}', '\u{0146}', '\u{00F3}', '\u{014D}', '\u{00F5}', '\u{00F6}', '\u{00F7}',
    '\u{0173}', '\u{0142}', '\u{015B}', '\u{016B}', '\u{00FC}', '\u{017C}', '\u{017E}', '\u{02D9}',
];

/// Complete Windows-1252 (`CP1252`) high-byte table (`0x80..=0xFF`) for legacy Western European `.fb2` books.
#[rustfmt::skip]
const CP1252_HIGH: [char; 128] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{017D}', '\u{FFFD}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    '\u{00A0}', '\u{00A1}', '\u{00A2}', '\u{00A3}', '\u{00A4}', '\u{00A5}', '\u{00A6}', '\u{00A7}',
    '\u{00A8}', '\u{00A9}', '\u{00AA}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{00AF}',
    '\u{00B0}', '\u{00B1}', '\u{00B2}', '\u{00B3}', '\u{00B4}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{00B8}', '\u{00B9}', '\u{00BA}', '\u{00BB}', '\u{00BC}', '\u{00BD}', '\u{00BE}', '\u{00BF}',
    '\u{00C0}', '\u{00C1}', '\u{00C2}', '\u{00C3}', '\u{00C4}', '\u{00C5}', '\u{00C6}', '\u{00C7}',
    '\u{00C8}', '\u{00C9}', '\u{00CA}', '\u{00CB}', '\u{00CC}', '\u{00CD}', '\u{00CE}', '\u{00CF}',
    '\u{00D0}', '\u{00D1}', '\u{00D2}', '\u{00D3}', '\u{00D4}', '\u{00D5}', '\u{00D6}', '\u{00D7}',
    '\u{00D8}', '\u{00D9}', '\u{00DA}', '\u{00DB}', '\u{00DC}', '\u{00DD}', '\u{00DE}', '\u{00DF}',
    '\u{00E0}', '\u{00E1}', '\u{00E2}', '\u{00E3}', '\u{00E4}', '\u{00E5}', '\u{00E6}', '\u{00E7}',
    '\u{00E8}', '\u{00E9}', '\u{00EA}', '\u{00EB}', '\u{00EC}', '\u{00ED}', '\u{00EE}', '\u{00EF}',
    '\u{00F0}', '\u{00F1}', '\u{00F2}', '\u{00F3}', '\u{00F4}', '\u{00F5}', '\u{00F6}', '\u{00F7}',
    '\u{00F8}', '\u{00F9}', '\u{00FA}', '\u{00FB}', '\u{00FC}', '\u{00FD}', '\u{00FE}', '\u{00FF}',
];

fn decode_single_byte_table(bytes: &[u8], table: &[char; 128]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b < 0x80 {
            out.push(b as char);
        } else {
            out.push(table[(b - 0x80) as usize]);
        }
    }
    out
}

fn escape_html_text(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epub::build_store_zip;

    #[test]
    fn parses_utf8_and_zipped_fb2_with_metadata_sections_and_sanitization() {
        let fb2 = r##"<?xml version="1.0" encoding="utf-8"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0" xmlns:l="http://www.w3.org/1999/xlink">
  <description>
    <title-info>
      <author>
        <first-name>Фёдор</first-name>
        <last-name>Достоевский</last-name>
      </author>
      <book-title>Преступление и наказание</book-title>
      <lang>ru</lang>
      <annotation><p>Классический роман о совести и искуплении.</p></annotation>
    </title-info>
  </description>
  <body>
    <section>
      <title><p>Часть первая</p></title>
      <epigraph><p>В начале июля, в чрезвычайно жаркое время...</p></epigraph>
      <p>Текст главы с <emphasis>акцентом</emphasis> и <script>alert(1)</script>защитой.</p>
      <image l:href="#cover.png"/>
    </section>
    <section>
      <title><p>Часть вторая</p></title>
      <p>Продолжение повествования.</p>
    </section>
  </body>
  <binary id="cover.png" content-type="image/png">iVBORw0KGgo=</binary>
</FictionBook>"##;

        let parsed = parse_fb2_bytes(fb2.as_bytes()).unwrap();
        assert_eq!(parsed.title, "Преступление и наказание");
        assert_eq!(parsed.author.as_deref(), Some("Фёдор Достоевский"));
        assert_eq!(parsed.language.as_deref(), Some("ru"));
        assert_eq!(parsed.chapters.len(), 3); // annotation + 2 sections
        assert_eq!(parsed.chapters[1].title, "Часть первая");
        assert!(parsed.chapters[1].body_html.contains("<em>акцентом</em>"));
        assert!(!parsed.chapters[1].body_html.contains("<script>"));
        assert!(parsed.chapters[1].body_html.contains("data:image/png;base64,iVBORw0KGgo="));

        // Zipped `.fb2.zip` container must parse identically
        let zipped = build_store_zip(&[("book.fb2".to_owned(), fb2.as_bytes().to_vec())]);
        let parsed_zip = parse_fb2_bytes(&zipped).unwrap();
        assert_eq!(parsed_zip.title, parsed.title);
        assert_eq!(parsed_zip.chapters.len(), parsed.chapters.len());
    }

    #[test]
    fn decodes_legacy_windows_1251_cyrillic_fb2() {
        // "Привет" in CP1251 = [0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]
        let mut raw = b"<?xml version=\"1.0\" encoding=\"windows-1251\"?><FictionBook><description><title-info><book-title>".to_vec();
        raw.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]);
        raw.extend_from_slice(b"</book-title><lang>ru</lang></title-info></description><body><section><p>");
        raw.extend_from_slice(&[0xCC, 0xE8, 0xF0]); // "Мир"
        raw.extend_from_slice(b"</p></section></body></FictionBook>");

        let parsed = parse_fb2_bytes(&raw).unwrap();
        assert_eq!(parsed.title, "Привет");
        assert!(parsed.chapters[0].body_html.contains("Мир"));
    }

    #[test]
    fn inspects_cbz_with_natural_page_order_and_extracts_base64() {
        let cbz = build_store_zip(&[
            ("__MACOSX/._page1.jpg".to_owned(), vec![0xFF, 0xD8]),
            ("vol1/page10.jpg".to_owned(), b"JPEG-TEN".to_vec()),
            ("vol1/page2.jpg".to_owned(), b"JPEG-TWO".to_vec()),
            ("vol1/page1.png".to_owned(), b"PNG-ONE".to_vec()),
            ("vol1/ComicInfo.xml".to_owned(), b"<ComicInfo/>".to_vec()),
        ]);

        let info = inspect_cbz_bytes(&cbz, "Sample Manga").unwrap();
        assert_eq!(info.title, "Sample Manga");
        assert_eq!(info.page_count, 3);
        assert_eq!(info.pages[0].name, "vol1/page1.png");
        assert_eq!(info.pages[0].mime_type, "image/png");
        assert_eq!(info.pages[1].name, "vol1/page2.jpg");
        assert_eq!(info.pages[2].name, "vol1/page10.jpg");

        let page2 = read_cbz_page_bytes(&cbz, 1).unwrap();
        assert_eq!(page2.mime_type, "image/jpeg");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&page2.data_base64)
            .unwrap();
        assert_eq!(decoded, b"JPEG-TWO");
    }

    #[test]
    fn parses_txt_into_chapters_and_escapes_html() {
        let filler = "word ".repeat(90);
        let txt = format!(
            "Chapter 1: Dawn\n\n{filler}<script>evil()</script>\n\nChapter 2: Noon\n\nSecond chapter body."
        );
        let parsed = parse_txt_bytes(txt.as_bytes(), "Field Notes").unwrap();
        assert_eq!(parsed.chapters.len(), 2);
        assert_eq!(parsed.chapters[0].title, "Chapter 1: Dawn");
        assert_eq!(parsed.chapters[1].title, "Chapter 2: Noon");
        assert!(!parsed.chapters[0].body_html.contains("<script>"));
        assert!(parsed.chapters[0].body_html.contains("&lt;script&gt;"));
    }

    #[test]
    fn decodes_latvian_numeric_xml_entities_and_windows_1257_fb2() {
        let fb2 = r#"<?xml version="1.0" encoding="windows-1251"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0">
  <description>
    <title-info>
      <author>
        <first-name>Ernests</first-name>
        <last-name>Brasti&#326;&#353;</last-name>
      </author>
      <book-title>M&#363;su dievest&#299;bas t&#363;ksto&#353;gad&#299;g&#257; apkaro&#353;ana</book-title>
      <lang>lv</lang>
    </title-info>
  </description>
  <body>
    <section>
      <title><p>1. noda&#x013C;a &mdash; Ievads</p></title>
      <p>Latvie&#353;u tautas gar&#299;g&#257;s v&#275;rt&#299;bas.</p>
    </section>
  </body>
</FictionBook>"#;

        let parsed = parse_fb2_bytes(fb2.as_bytes()).unwrap();
        assert_eq!(parsed.title, "Mūsu dievestības tūkstošgadīgā apkarošana");
        assert_eq!(parsed.author.as_deref(), Some("Ernests Brastiņš"));
        assert_eq!(parsed.language.as_deref(), Some("lv"));
        assert_eq!(parsed.chapters[0].title, "1. nodaļa — Ievads");

        // Legacy Windows-1257 (Baltic) raw high bytes:
        // "Mūsu" -> 'M', 0xFB ('ū'), 's', 'u'; "Brastiņš" -> "Brasti", 0xF2 ('ņ'), 0xF0 ('š')
        let mut raw_1257 = b"<?xml version=\"1.0\" encoding=\"windows-1257\"?><FictionBook><description><title-info><author><first-name>Ernests</first-name><last-name>Brasti".to_vec();
        raw_1257.extend_from_slice(&[0xF2, 0xF0]);
        raw_1257.extend_from_slice(b"</last-name></author><book-title>M");
        raw_1257.push(0xFB);
        raw_1257.extend_from_slice(b"su dievest");
        raw_1257.push(0xEE);
        raw_1257.extend_from_slice(b"ba</book-title><lang>lv</lang></title-info></description><body><section><p>Latvie");
        raw_1257.push(0xF0);
        raw_1257.extend_from_slice(b"u teksts.</p></section></body></FictionBook>");

        let parsed_1257 = parse_fb2_bytes(&raw_1257).unwrap();
        assert_eq!(parsed_1257.title, "Mūsu dievestība");
        assert_eq!(parsed_1257.author.as_deref(), Some("Ernests Brastiņš"));
        assert!(parsed_1257.chapters[0].body_html.contains("Latviešu teksts."));
    }

    #[test]
    fn book_extension_allowlist_blocks_executables_scripts_and_traversal() {
        for (raw, expected) in [
            ("epub", Some("epub")),
            ("  .PDF ", Some("pdf")),
            ("rbook", Some("rbk")),
            ("FB2.ZIP", Some("fb2")),
            ("djv", Some("djvu")),
            ("azw", Some("azw3")),
            ("prc", Some("mobi")),
            ("text", Some("txt")),
            ("markdown", Some("md")),
            ("cbr", Some("cbr")),
            ("cbz", Some("cbz")),
        ] {
            assert_eq!(normalize_safe_book_extension(raw), expected, "raw={raw}");
            assert!(is_safe_external_book_format(raw), "raw={raw}");
        }

        for malicious in [
            "",
            "   ",
            "bin",
            "exe",
            ".EXE",
            "bat",
            "cmd",
            "com",
            "msi",
            "ps1",
            "vbs",
            "js",
            "hta",
            "scr",
            "lnk",
            "url",
            "command",
            "scpt",
            "terminal",
            "app",
            "dmg",
            "pkg",
            "sh",
            "desktop",
            "jar",
            "py",
            "html",
            "htm",
            "svg",
            "chm",
            "docm",
            "zip",
            "../evil.bat",
            "a/b",
            r"a\b",
            "epub\0.exe",
            "epub ..",
        ] {
            assert_eq!(
                normalize_safe_book_extension(malicious),
                None,
                "malicious={malicious}"
            );
            assert_eq!(
                sanitize_cached_book_extension(malicious),
                "bin",
                "malicious={malicious}"
            );
            assert!(
                !is_safe_external_book_format(malicious),
                "malicious={malicious}"
            );
            assert_eq!(
                normalize_format_hint(malicious, Path::new("payload.exe")),
                "bin",
                "malicious={malicious}"
            );
        }
    }

    #[test]
    fn validate_external_book_file_blocks_unsafe_extensions_symlinks_and_disguised_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        let books_dir = tmp.path().join("books");
        let outside_dir = tmp.path().join("outside");
        fs::create_dir_all(&books_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        // Legitimate DjVu file inside books_dir passes.
        let valid_djvu = books_dir.join("valid.djvu");
        fs::write(&valid_djvu, b"AT&TFORM\x00\x00\x00\x10DJVUdata").unwrap();
        assert!(validate_external_book_file(&valid_djvu, &books_dir, "djvu").is_ok());

        // Quarantined `.bin` and executable extensions are rejected even inside books_dir.
        for bad_ext in ["bin", "exe", "bat", "command", "scpt", "sh", "html", "lnk"] {
            let p = books_dir.join(format!("payload.{bad_ext}"));
            fs::write(&p, b"benign text").unwrap();
            assert!(
                validate_external_book_path(&p).is_err(),
                "must reject .{bad_ext}"
            );
            assert!(
                validate_external_book_file(&p, &books_dir, "epub").is_err(),
                "must reject .{bad_ext} even if declared epub"
            );
        }

        // Declared format mismatch is rejected.
        assert!(validate_external_book_file(&valid_djvu, &books_dir, "epub").is_err());

        // File outside books_dir is rejected even with valid extension.
        let outside_pdf = outside_dir.join("escape.pdf");
        fs::write(&outside_pdf, b"%PDF-1.7\n").unwrap();
        assert!(validate_external_book_file(&outside_pdf, &books_dir, "pdf").is_err());

        // Directory / macOS `.app` bundle is rejected.
        let fake_app = books_dir.join("Trojan.app");
        fs::create_dir_all(&fake_app).unwrap();
        assert!(validate_external_book_path(&fake_app).is_err());

        // Leading-dash filename is rejected to prevent CLI flag injection.
        let dash_pdf = books_dir.join("-a.pdf");
        fs::write(&dash_pdf, b"%PDF-1.7\n").unwrap();
        assert!(validate_external_book_path(&dash_pdf).is_err());

        // UNC paths are rejected.
        assert!(validate_external_book_path(Path::new(r"\\evil-host\share\book.pdf")).is_err());

        // Disguised native executables / launchers with safe `.djvu` extension are rejected.
        let elf_djvu = books_dir.join("elf.djvu");
        fs::write(&elf_djvu, b"\x7fELF\x02\x01\x01\x00").unwrap();
        assert!(validate_external_book_file(&elf_djvu, &books_dir, "djvu").is_err());

        let macho_djvu = books_dir.join("macho.djvu");
        fs::write(&macho_djvu, [0xCF, 0xFA, 0xED, 0xFE, 0x07, 0x00, 0x00, 0x01]).unwrap();
        assert!(validate_external_book_file(&macho_djvu, &books_dir, "djvu").is_err());

        let mut pe_bytes = vec![0u8; 256];
        pe_bytes[0] = b'M';
        pe_bytes[1] = b'Z';
        pe_bytes[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        pe_bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        let pe_djvu = books_dir.join("pe.djvu");
        fs::write(&pe_djvu, &pe_bytes).unwrap();
        assert!(validate_external_book_file(&pe_djvu, &books_dir, "djvu").is_err());

        let lnk_djvu = books_dir.join("lnk.djvu");
        fs::write(&lnk_djvu, [0x4C, 0x00, 0x00, 0x00, 0x01, 0x14, 0x02, 0x00, 0x00]).unwrap();
        assert!(validate_external_book_file(&lnk_djvu, &books_dir, "djvu").is_err());

        let desktop_txt = books_dir.join("launcher.txt");
        fs::write(&desktop_txt, b"[Desktop Entry]\nType=Application\nExec=id\n").unwrap();
        assert!(validate_external_book_file(&desktop_txt, &books_dir, "txt").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};

            let link_pdf = books_dir.join("link.pdf");
            symlink(&outside_pdf, &link_pdf).unwrap();
            assert!(validate_external_book_file(&link_pdf, &books_dir, "pdf").is_err());

            let exec_pdf = books_dir.join("exec.pdf");
            fs::write(&exec_pdf, b"%PDF-1.7\n").unwrap();
            fs::set_permissions(&exec_pdf, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(validate_external_book_file(&exec_pdf, &books_dir, "pdf").is_err());
        }
    }

    #[test]
    fn validate_local_directory_blocks_macos_bundles_unc_paths_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let normal_dir = tmp.path().join("published_site");
        fs::create_dir_all(&normal_dir).unwrap();
        assert!(validate_local_directory_for_os(&normal_dir).is_ok());

        for bundle_name in [
            "Calculator.app",
            "Evil.workflow",
            "Helper.bundle",
            "Installer.pkg",
            "Script.scptd",
            "Settings.prefPane",
        ] {
            let bundle = tmp.path().join(bundle_name);
            fs::create_dir_all(&bundle).unwrap();
            assert!(
                validate_local_directory_for_os(&bundle).is_err(),
                "must reject bundle dir {bundle_name}"
            );
        }

        // Plain-named directory containing Contents/Info.plist (renamed macOS bundle) is rejected.
        let stealth_bundle = tmp.path().join("renamed_bundle");
        fs::create_dir_all(stealth_bundle.join("Contents")).unwrap();
        fs::write(stealth_bundle.join("Contents").join("Info.plist"), b"<plist/>").unwrap();
        assert!(validate_local_directory_for_os(&stealth_bundle).is_err());

        // Leading-dash directory name is rejected.
        let dash_dir = tmp.path().join("-a");
        fs::create_dir_all(&dash_dir).unwrap();
        assert!(validate_local_directory_for_os(&dash_dir).is_err());

        // UNC / SMB paths are rejected without touching the network.
        assert!(validate_local_directory_for_os(Path::new(r"\\attacker.example\share")).is_err());
        assert!(validate_local_directory_for_os(Path::new("//attacker.example/share")).is_err());

        // Regular files are rejected.
        let reg_file = tmp.path().join("file.txt");
        fs::write(&reg_file, b"hello").unwrap();
        assert!(validate_local_directory_for_os(&reg_file).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_dir = tmp.path().join("link_to_dir");
            symlink(&normal_dir, &link_dir).unwrap();
            assert!(validate_local_directory_for_os(&link_dir).is_err());
        }
    }

    #[test]
    fn validate_imported_book_magic_blocks_disguised_secrets_and_binaries() {
        let ssh_key = b"-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE=\n";
        for ext in ["pdf", "epub", "cbz", "rbk", "djvu", "cbr", "fb2", "mobi", "azw3"] {
            assert!(
                validate_imported_book_magic(ssh_key, ext).is_err(),
                "SSH key disguised as .{ext} must be rejected"
            );
        }

        assert!(validate_imported_book_magic(b"%PDF-1.7\n1 0 obj\n", "pdf").is_ok());
        assert!(validate_imported_book_magic(b"PK\x03\x04epub-zip", "epub").is_ok());
        assert!(validate_imported_book_magic(b"AT&TFORM\x00\x00\x00\x04DJVU", "djvu").is_ok());
        assert!(validate_imported_book_magic(b"Rar!\x1a\x07\x00", "cbr").is_ok());
        assert!(validate_imported_book_magic(b"Chapter 1\n\nPlain UTF-8 prose.", "txt").is_ok());
        assert!(validate_imported_book_magic(b"\x7fELF\x02\x01\x01\x00", "txt").is_err());
        assert!(validate_imported_book_magic(b"has\0nul\0bytes", "txt").is_err());
        assert!(validate_imported_book_magic(b"[Desktop Entry]\nExec=id\n", "md").is_err());
        assert!(validate_imported_book_magic(b"", "txt").is_err());
    }

    #[test]
    fn extract_fb2_binaries_rejects_injection_and_non_images_but_allows_valid_png() {
        let valid_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let fake_b64 = base64::engine::general_purpose::STANDARD.encode(b"<script>alert(1)</script>");
        let xml = format!(
            r#"<FictionBook>
              <binaryfake id="notbin" content-type="image/png">{valid_png_b64}</binaryfake>
              <binary id="inject" content-type="image/jpeg">" onerror="alert(1)" x="</binary>
              <binary id="fake" content-type="image/png">{fake_b64}</binary>
              <binary id="ok" content-type="image/png">{valid_png_b64}</binary>
            </FictionBook>"#
        );
        let bins = extract_fb2_binaries(&xml);
        assert!(!bins.contains_key("notbin"));
        assert!(!bins.contains_key("inject"));
        assert!(!bins.contains_key("fake"));
        assert_eq!(bins.get("ok"), Some(&("image/png".to_owned(), valid_png_b64.to_owned())));
    }

    #[test]
    fn is_unc_or_network_path_allows_verbatim_local_drives_and_rejects_network_paths() {
        assert!(!is_unc_or_network_path(r"\\?\C:\Users\alice\book.epub"));
        assert!(!is_unc_or_network_path(r"\\?\d:\books"));
        assert!(is_windows_verbatim_local_drive_path(r"\\?\C:\Users\alice\book.epub"));
        assert!(is_windows_verbatim_local_drive_path(r"\\?\d:\books"));

        for blocked in [
            r"\\attacker.example\share",
            "//attacker.example/share",
            r"\\?\UNC\attacker\share",
            r"\\?\unc\attacker\share",
            r"\\.\PhysicalDrive0",
            r"\\?\Volume{abc}\file",
        ] {
            assert!(
                is_unc_or_network_path(blocked),
                "expected network/device path to be blocked: {blocked}"
            );
            assert!(!is_windows_verbatim_local_drive_path(blocked));
        }
    }
}
