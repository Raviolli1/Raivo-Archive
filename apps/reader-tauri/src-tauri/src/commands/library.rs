use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use reader_core::{
    BookAnnotation, BulkImportReport, BulkImportRequest, CachedBookEntry, ComicPagePayload,
    DownloadJob, DownloadRequest, ExportedAnnotationsResult, ExportedBookFile,
    FetchedFacsimilePage, FetchedTier2Asset, InstalledCodecInfo, ParsedComicBook, ParsedEpubBook,
    ReadingProgress, RpkPackOverview, SaveAnnotationRequest, SwarmTelemetrySnapshot,
    UpdateBookMetadataRequest,
};
use serde::Deserialize;
use tauri::State;

use crate::platform::open_local_file;
use crate::AppState;

#[derive(Debug, Clone, Deserialize)]
pub struct ImportBookRequest {
    pub path: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub language: Option<String>,
    pub year: Option<i64>,
}

#[tauri::command]
pub(crate) async fn start_download(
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
pub(crate) fn list_downloads(state: State<'_, AppState>) -> Result<Vec<DownloadJob>, String> {
    Ok(state.engine.list_downloads())
}

#[tauri::command]
pub(crate) fn list_local_library(state: State<'_, AppState>) -> Result<Vec<CachedBookEntry>, String> {
    Ok(state.engine.list_local_library())
}

#[tauri::command]
pub(crate) fn toggle_pin_book(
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
pub(crate) fn delete_local_book(state: State<'_, AppState>, file_sha256: String) -> Result<bool, String> {
    state
        .engine
        .delete_local_book(&file_sha256)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn import_local_book(
    state: State<'_, AppState>,
    req: ImportBookRequest,
) -> Result<CachedBookEntry, String> {
    let verified_path = state
        .lock_fs_grants()
        .verify_read_file(Path::new(req.path.trim()))?;
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .import_local_book(
                &verified_path,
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
pub(crate) async fn open_epub_book(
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
pub(crate) async fn open_readable_book(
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
pub(crate) async fn export_book_epub3(
    state: State<'_, AppState>,
    file_sha256: String,
    output_path: Option<String>,
) -> Result<ExportedBookFile, String> {
    let exports_dir = state.engine.data_dir().join("exports");
    let out = match output_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(state.lock_fs_grants().verify_export_write_path(
            Path::new(raw),
            &exports_dir,
            &["epub"],
        )?),
        None => None,
    };
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .export_book_as_epub3(&file_sha256, out.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn export_book_html(
    state: State<'_, AppState>,
    file_sha256: String,
    output_path: Option<String>,
) -> Result<ExportedBookFile, String> {
    let exports_dir = state.engine.data_dir().join("exports");
    let out = match output_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(state.lock_fs_grants().verify_export_write_path(
            Path::new(raw),
            &exports_dir,
            &["html", "htm"],
        )?),
        None => None,
    };
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .export_book_as_html(&file_sha256, out.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn inspect_rpk_pack(
    state: State<'_, AppState>,
    rpk_path: String,
) -> Result<RpkPackOverview, String> {
    let path = state
        .lock_fs_grants()
        .verify_read_file(Path::new(rpk_path.trim()))?;
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine.inspect_local_rpk(&path).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn open_rpk_book(
    state: State<'_, AppState>,
    rpk_path: String,
    edition_id_or_index: String,
) -> Result<ParsedEpubBook, String> {
    let path = state
        .lock_fs_grants()
        .verify_read_file(Path::new(rpk_path.trim()))?;
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .open_book_from_rpk(&path, &edition_id_or_index)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn export_rpk_book(
    state: State<'_, AppState>,
    rpk_path: String,
    edition_id_or_index: String,
    format: String,
    output_path: Option<String>,
) -> Result<ExportedBookFile, String> {
    let allowed_exts: &[&str] = match format.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "epub" | "epub3" => &["epub"],
        "html" | "htm" => &["html", "htm"],
        "rbk" | "rbook" => &["rbk", "rbook"],
        other => {
            return Err(format!(
                "unsupported export format '{other}'; expected 'epub', 'html', or 'rbk'"
            ));
        }
    };
    let exports_dir = state.engine.data_dir().join("exports");
    let (path, out) = {
        let grants = state.lock_fs_grants();
        let verified_rpk = grants.verify_read_file(Path::new(rpk_path.trim()))?;
        let verified_out = match output_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(grants.verify_export_write_path(
                Path::new(raw),
                &exports_dir,
                allowed_exts,
            )?),
            None => None,
        };
        (verified_rpk, verified_out)
    };
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .export_book_from_rpk(&path, &edition_id_or_index, &format, out.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn import_rpk_book(
    state: State<'_, AppState>,
    rpk_path: String,
    edition_id_or_index: String,
) -> Result<CachedBookEntry, String> {
    let path = state
        .lock_fs_grants()
        .verify_read_file(Path::new(rpk_path.trim()))?;
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .import_book_from_rpk(&path, &edition_id_or_index)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn install_codec_artifact(
    state: State<'_, AppState>,
    path: String,
    expected_sha256: Option<String>,
) -> Result<InstalledCodecInfo, String> {
    let verified = state
        .lock_fs_grants()
        .verify_read_file(Path::new(path.trim()))?;
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .install_codec_artifact(&verified, expected_sha256.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) fn list_installed_codecs(state: State<'_, AppState>) -> Result<Vec<InstalledCodecInfo>, String> {
    Ok(state.engine.list_installed_codecs())
}

#[tauri::command]
pub(crate) async fn sync_pinned_codecs(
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
pub(crate) async fn ensure_pinned_codec(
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
pub(crate) async fn fetch_tier2_asset(
    state: State<'_, AppState>,
    asset_sha256: String,
    book_file_sha256: Option<String>,
    rpk_path: Option<String>,
    edition_id: Option<String>,
) -> Result<FetchedTier2Asset, String> {
    let rpk = match rpk_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(state.lock_fs_grants().verify_read_file(Path::new(raw))?),
        None => None,
    };
    let engine = Arc::clone(&state.engine);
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
pub(crate) async fn fetch_tier3_facsimile_page(
    state: State<'_, AppState>,
    book_file_sha256: Option<String>,
    rpk_path: Option<String>,
    edition_id: Option<String>,
    facsimile_page: u32,
) -> Result<FetchedFacsimilePage, String> {
    let rpk = match rpk_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(state.lock_fs_grants().verify_read_file(Path::new(raw))?),
        None => None,
    };
    let engine = Arc::clone(&state.engine);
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
pub(crate) async fn inspect_cbz_book(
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
pub(crate) async fn read_cbz_page_base64(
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
pub(crate) fn open_book_external(state: State<'_, AppState>, file_sha256: String) -> Result<String, String> {
    let path = state
        .engine
        .book_file_path(&file_sha256)
        .map_err(|e| e.to_string())?;
    open_local_file(&path)?;
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
pub(crate) async fn read_pdf_base64(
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
pub(crate) fn save_reading_progress(
    state: State<'_, AppState>,
    progress: ReadingProgress,
) -> Result<ReadingProgress, String> {
    state
        .engine
        .save_reading_progress(progress)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn get_reading_progress(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<Option<ReadingProgress>, String> {
    Ok(state.engine.get_reading_progress(&file_sha256))
}

#[tauri::command]
pub(crate) fn list_reading_progress(
    state: State<'_, AppState>,
) -> Result<HashMap<String, ReadingProgress>, String> {
    Ok(state.engine.list_reading_progress())
}

#[tauri::command]
pub(crate) fn list_book_annotations(
    state: State<'_, AppState>,
    file_sha256: String,
) -> Result<Vec<BookAnnotation>, String> {
    Ok(state.engine.list_book_annotations(&file_sha256))
}

#[tauri::command]
pub(crate) fn list_annotation_counts(state: State<'_, AppState>) -> Result<HashMap<String, usize>, String> {
    Ok(state.engine.list_annotation_counts())
}

#[tauri::command]
pub(crate) fn save_book_annotation(
    state: State<'_, AppState>,
    request: SaveAnnotationRequest,
) -> Result<BookAnnotation, String> {
    state
        .engine
        .save_book_annotation(request)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn delete_book_annotation(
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
pub(crate) fn export_book_annotations(
    state: State<'_, AppState>,
    file_sha256: String,
    format: String,
    output_path: Option<String>,
    title_override: Option<String>,
    author_override: Option<String>,
) -> Result<ExportedAnnotationsResult, String> {
    let allowed_exts: &[&str] = match format.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "json" => &["json"],
        "md" | "markdown" => &["md", "markdown"],
        other => {
            return Err(format!(
                "unsupported annotations export format '{other}'; expected 'md' or 'json'"
            ));
        }
    };
    let exports_dir = state.engine.data_dir().join("exports");
    let out = match output_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(state.lock_fs_grants().verify_export_write_path(
            Path::new(raw),
            &exports_dir,
            allowed_exts,
        )?),
        None => None,
    };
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
pub(crate) fn update_book_metadata(
    state: State<'_, AppState>,
    request: UpdateBookMetadataRequest,
) -> Result<CachedBookEntry, String> {
    state
        .engine
        .update_book_metadata(request)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn list_library_shelves(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    Ok(state.engine.list_shelves())
}

#[tauri::command]
pub(crate) fn create_library_shelf(
    state: State<'_, AppState>,
    name: String,
) -> Result<Vec<String>, String> {
    state.engine.create_shelf(&name).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn rename_library_shelf(
    state: State<'_, AppState>,
    old_name: String,
    new_name: String,
) -> Result<Vec<String>, String> {
    state
        .engine
        .rename_shelf(&old_name, &new_name)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn delete_library_shelf(
    state: State<'_, AppState>,
    name: String,
) -> Result<Vec<String>, String> {
    state.engine.delete_shelf(&name).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn batch_assign_shelf(
    state: State<'_, AppState>,
    file_sha256s: Vec<String>,
    shelf: String,
    add: bool,
) -> Result<usize, String> {
    state
        .engine
        .batch_assign_shelf(&file_sha256s, &shelf, add)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn bulk_import_folder(
    state: State<'_, AppState>,
    mut request: BulkImportRequest,
) -> Result<BulkImportReport, String> {
    let verified_dir = state
        .lock_fs_grants()
        .verify_read_dir(&request.folder_path, &[])?;
    request.folder_path = verified_dir;
    let engine = Arc::clone(&state.engine);
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .bulk_import_folder(request)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) fn enqueue_download(
    state: State<'_, AppState>,
    request: DownloadRequest,
) -> Result<DownloadJob, String> {
    Ok(state.engine.enqueue_download(request))
}

#[tauri::command]
pub(crate) fn pause_download(state: State<'_, AppState>, job_id: String) -> Result<DownloadJob, String> {
    state
        .engine
        .pause_download(&job_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn resume_download(state: State<'_, AppState>, job_id: String) -> Result<DownloadJob, String> {
    state
        .engine
        .resume_download(&job_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn cancel_download(state: State<'_, AppState>, job_id: String) -> Result<DownloadJob, String> {
    state
        .engine
        .cancel_download(&job_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn clear_finished_downloads(state: State<'_, AppState>) -> Result<usize, String> {
    Ok(state.engine.clear_finished_downloads())
}

#[tauri::command]
pub(crate) fn get_swarm_telemetry(state: State<'_, AppState>) -> Result<SwarmTelemetrySnapshot, String> {
    Ok(state.engine.swarm_telemetry())
}

