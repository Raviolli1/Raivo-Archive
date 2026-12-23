//! Tauri v2 native Desktop & Mobile shell (`reader-tauri-lib`) exposing [`ReaderEngine`]
//! over strongly-typed IPC commands.
//!
//! Supports:
//! - Linux, macOS, and Windows Desktop via `src/main.rs`
//! - Android (SDK >= 24) and iOS (>= 15.0) via `#[cfg_attr(mobile, tauri::mobile_entry_point)]`


mod commands;
mod fs_grants;
mod platform;
mod sample_library;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use reader_core::ReaderEngine;
use tauri::{Emitter, Manager};
use tauri_plugin_deep_link::DeepLinkExt;

pub use commands::catalog::AddCuratorRequest;
pub use commands::library::ImportBookRequest;
pub use commands::sources::{
    AddNostrRelayRequest, AddOpdsCatalogRequest, SwarmTrackerRequest, UpdateNostrRelayRequest,
};
pub use commands::sync_system::UpdateInstallOutcome;
pub use commands::{
    build_starter_catalog_invite, CuratorImportPreview, StarterCatalogInfo, STARTER_CATALOG_ALIAS,
    STARTER_CATALOG_MIRROR_URL, STARTER_CATALOG_PACK_URL, STARTER_CATALOG_PUBKEY,
};
pub use fs_grants::{canonicalize_regular_local_file, normalize_save_target_path, FsPathGrants};
pub use platform::{
    collect_launch_items_from_args, extract_openable_file_path, is_supported_open_file_path,
};
use platform::{enqueue_and_emit_open_files, focus_main_window, push_unique_paths};
pub use sample_library::{
    bootstrap_sample_public_domain_library, build_minimal_pdf_bytes, SampleBootstrapResult,
};

/// Shared application state managed by Tauri v2 across all IPC commands.
pub struct AppState {
    pub engine: Arc<ReaderEngine>,
    pub pending_deep_links: Mutex<Vec<String>>,
    pub pending_open_files: Mutex<Vec<String>>,
    pub fs_grants: Mutex<FsPathGrants>,
}

impl AppState {
    pub(crate) fn lock_pending_deep_links(&self) -> MutexGuard<'_, Vec<String>> {
        self.pending_deep_links
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn lock_pending_open_files(&self) -> MutexGuard<'_, Vec<String>> {
        self.pending_open_files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn lock_fs_grants(&self) -> MutexGuard<'_, FsPathGrants> {
        self.fs_grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Allowlists top-level WebView navigations to prevent hostile book content from redirecting
/// the privileged Tauri WebView to clearnet origins, `file://`, `javascript:`, or `data:` URLs.
pub fn is_allowed_webview_navigation(url: &tauri::Url) -> bool {
    let scheme = url.scheme();
    if scheme == "about" {
        return url.as_str() == "about:blank";
    }
    let host = url.host_str().unwrap_or("");
    let has_userinfo = !url.username().is_empty() || url.password().is_some();
    if has_userinfo {
        return false;
    }
    if scheme == "tauri" && host == "localhost" && url.port().is_none() {
        return true;
    }
    if (scheme == "http" || scheme == "https") && host == "tauri.localhost" && url.port().is_none()
    {
        return true;
    }
    if cfg!(debug_assertions)
        && scheme == "http"
        && (host == "localhost" || host == "127.0.0.1")
        && url.port() == Some(5173)
    {
        return true;
    }
    false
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

    let nav_guard = tauri::plugin::Builder::<_, ()>::new("raivo-navigation-guard")
        .on_navigation(|_webview, url| is_allowed_webview_navigation(url))
        .build();

    builder
        .plugin(nav_guard)
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_dialog::init())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
                if let Some(state) = window.try_state::<AppState>() {
                    let mut grants = state.lock_fs_grants();
                    for path in paths {
                        if is_supported_open_file_path(path) {
                            let _ = grants.grant_read_file(path);
                        }
                    }
                }
            }
        })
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
                    if s.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("raivo://")) {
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

            let mut initial_grants = FsPathGrants::default();
            for fp in &initial_open_files {
                let _ = initial_grants.grant_read_file(Path::new(fp));
            }

            app.manage(AppState {
                engine: Arc::new(engine),
                pending_deep_links: Mutex::new(initial_links),
                pending_open_files: Mutex::new(initial_open_files),
                fs_grants: Mutex::new(initial_grants),
            });

            let app_handle = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                let mut opened_files = Vec::new();
                for url in event.urls() {
                    let s = url.to_string();
                    if s.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("raivo://")) {
                        if let Some(state) = app_handle.try_state::<AppState>() {
                            state.lock_pending_deep_links().push(s.clone());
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
            commands::catalog::get_app_status,
            commands::catalog::get_starter_catalog_info,
            commands::catalog::enable_starter_catalog,
            commands::catalog::sync_curators,
            commands::catalog::search_catalog,
            commands::catalog::list_curators,
            commands::catalog::add_curator_subscription,
            commands::catalog::remove_curator_subscription,
            commands::catalog::take_pending_deep_links,
            commands::catalog::take_pending_open_files,
            commands::catalog::preview_curator_input,
            commands::catalog::confirm_subscribe_invite,
            commands::catalog::confirm_import_curator_pack,
            commands::catalog::export_curator_invite,
            commands::catalog::export_curator_pack,
            commands::catalog::list_recommended_curators,
            commands::catalog::subscribe_recommended_curator,
            commands::sources::list_opds_catalogs,
            commands::sources::list_opds_presets,
            commands::sources::add_opds_catalog,
            commands::sources::toggle_opds_catalog,
            commands::sources::remove_opds_catalog,
            commands::sources::list_nostr_relays,
            commands::sources::list_nostr_relay_presets,
            commands::sources::get_nostr_identity,
            commands::sources::add_nostr_relay,
            commands::sources::update_nostr_relay,
            commands::sources::remove_nostr_relay,
            commands::sources::discover_nostr_directory,
            commands::sources::publish_curator_to_nostr,
            commands::sources::publish_book_to_nostr,
            commands::sources::preview_swarm_tracker,
            commands::sources::import_swarm_tracker_catalog,
            commands::sources::export_swarm_tracker_pin_catalog,
            commands::library::start_download,
            commands::library::enqueue_download,
            commands::library::pause_download,
            commands::library::resume_download,
            commands::library::cancel_download,
            commands::library::clear_finished_downloads,
            commands::library::get_swarm_telemetry,
            commands::library::list_downloads,
            commands::library::list_local_library,
            commands::library::update_book_metadata,
            commands::library::list_library_shelves,
            commands::library::create_library_shelf,
            commands::library::rename_library_shelf,
            commands::library::delete_library_shelf,
            commands::library::batch_assign_shelf,
            commands::library::bulk_import_folder,
            commands::library::toggle_pin_book,
            commands::library::delete_local_book,
            commands::library::import_local_book,
            commands::library::open_epub_book,
            commands::library::open_readable_book,
            commands::library::export_book_epub3,
            commands::library::export_book_html,
            commands::library::inspect_rpk_pack,
            commands::library::open_rpk_book,
            commands::library::export_rpk_book,
            commands::library::import_rpk_book,
            commands::library::install_codec_artifact,
            commands::library::list_installed_codecs,
            commands::library::sync_pinned_codecs,
            commands::library::ensure_pinned_codec,
            commands::library::fetch_tier2_asset,
            commands::library::fetch_tier3_facsimile_page,
            commands::library::inspect_cbz_book,
            commands::library::read_cbz_page_base64,
            commands::library::open_book_external,
            commands::library::read_pdf_base64,
            commands::library::save_reading_progress,
            commands::library::get_reading_progress,
            commands::library::list_reading_progress,
            commands::library::list_book_annotations,
            commands::library::list_annotation_counts,
            commands::library::save_book_annotation,
            commands::library::delete_book_annotation,
            commands::library::export_book_annotations,
            commands::sync_system::export_reading_state_backup,
            commands::sync_system::import_reading_state_backup,
            commands::sync_system::pick_backup_import_file,
            commands::sync_system::push_reading_state_to_nostr,
            commands::sync_system::pull_reading_state_from_nostr,
            commands::sync_system::export_nostr_sync_secret,
            commands::sync_system::import_nostr_sync_secret,
            commands::sync_system::start_wifi_sync,
            commands::sync_system::stop_wifi_sync,
            commands::sync_system::get_wifi_sync_status,
            commands::sync_system::update_settings,
            commands::sync_system::set_ui_locale,
            commands::sync_system::set_books_storage_dir,
            commands::sync_system::pick_books_storage_folder,
            commands::sync_system::open_books_folder,
            commands::sources::list_published_shards,
            commands::sources::preview_publish_shard,
            commands::sources::publish_curator_shard,
            commands::sources::pick_book_file,
            commands::sources::pick_folder_path,
            commands::sources::pick_catalog_file,
            commands::sources::pick_rpk_file,
            commands::sources::pick_codec_file,
            commands::sources::pick_export_save_path,
            commands::sync_system::open_local_folder,
            commands::sync_system::check_for_updates,
            commands::sync_system::install_latest_update,
            commands::sync_system::open_release_page,
            commands::catalog::seed_sample_catalog,
            commands::seedbox::get_seedbox_config,
            commands::seedbox::save_seedbox_config,
            commands::seedbox::clear_seedbox_config,
            commands::seedbox::get_seedbox_status,
            commands::seedbox::preview_seedbox_plan,
            commands::seedbox::push_seedbox_plan,
            commands::seedbox::export_seedbox_pack_zip,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Raivo Archive Tauri v2 application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use manifest::{parse_raivo_uri, RaivoLink};
    use reader_core::ReaderSearchRequest;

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

    #[test]
    fn open_local_file_blocks_executables_scripts_quarantined_bins_and_bundles() {
        let dir = std::env::temp_dir().join(format!(
            "raivo-open-local-file-sec-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        for ext in ["exe", "bat", "cmd", "msi", "command", "scpt", "sh", "bin", "html", "lnk"] {
            let p = dir.join(format!("payload.{ext}"));
            fs::write(&p, b"echo pwned").unwrap();
            assert!(
                platform::open_local_file(&p).is_err(),
                "open_local_file must reject .{ext}"
            );
        }

        let app_dir = dir.join("Evil.app");
        fs::create_dir_all(&app_dir).unwrap();
        assert!(platform::open_local_file(&app_dir).is_err());

        let disguised = dir.join("fake.djvu");
        fs::write(&disguised, b"\x7fELF\x02\x01\x01\x00").unwrap();
        assert!(platform::open_local_file(&disguised).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_local_directory_blocks_macos_bundles_unc_and_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "raivo-open-local-dir-sec-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let app_bundle = dir.join("Trojan.app");
        fs::create_dir_all(&app_bundle).unwrap();
        assert!(platform::open_local_directory(&app_bundle).is_err());

        let workflow = dir.join("Payload.workflow");
        fs::create_dir_all(&workflow).unwrap();
        assert!(platform::open_local_directory(&workflow).is_err());

        let stealth = dir.join("looks_normal");
        fs::create_dir_all(stealth.join("Contents")).unwrap();
        fs::write(stealth.join("Contents").join("Info.plist"), b"<plist/>").unwrap();
        assert!(platform::open_local_directory(&stealth).is_err());

        assert!(platform::open_local_directory(Path::new(r"\\attacker.example\share")).is_err());
        assert!(platform::open_local_directory(Path::new("//attacker.example/share")).is_err());

        let regular = dir.join("not_a_dir.txt");
        fs::write(&regular, b"hi").unwrap();
        assert!(platform::open_local_directory(&regular).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_sub = dir.join("real_sub");
            fs::create_dir_all(&real_sub).unwrap();
            let link_sub = dir.join("link_sub");
            symlink(&real_sub, &link_sub).unwrap();
            assert!(platform::open_local_directory(&link_sub).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn webview_navigation_guard_allows_only_app_origins() {
        for allowed in [
            "about:blank",
            "tauri://localhost",
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "https://tauri.localhost/reader",
        ] {
            let u = tauri::Url::parse(allowed).unwrap();
            assert!(
                is_allowed_webview_navigation(&u),
                "expected allowed origin: {allowed}"
            );
        }

        let dev_u = tauri::Url::parse("http://localhost:5173/").unwrap();
        assert_eq!(is_allowed_webview_navigation(&dev_u), cfg!(debug_assertions));
        let dev_ip = tauri::Url::parse("http://127.0.0.1:5173/").unwrap();
        assert_eq!(is_allowed_webview_navigation(&dev_ip), cfg!(debug_assertions));

        for blocked in [
            "https://evil.example/",
            "http://example.com/leak",
            "https://tauri.localhost.evil.com/",
            "https://user:pass@tauri.localhost/",
            "https://tauri.localhost:8443/",
            "tauri://localhost:1234/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "about:srcdoc",
            "http://localhost:9999/",
        ] {
            let u = tauri::Url::parse(blocked).unwrap();
            assert!(
                !is_allowed_webview_navigation(&u),
                "expected blocked origin: {blocked}"
            );
        }
    }
}
