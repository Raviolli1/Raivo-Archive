//! Phase 6: Pure Native Desktop/Mobile Library Core (`reader-core`).
//!
//! Unifies Phases 1–5 into a single thread-safe application backend consumed directly
//! by the Tauri v2 desktop & mobile app (`apps/reader-tauri`):
//! - [`ReaderEngine`]: Federated faceted search, offline SQLite FTS5 fallback, 1-click
//!   Hot v2 / Cold v1 piece-slice downloads, and reading progress persistence.
//! - [`RollingCacheManager`]: Gentle default `10 GiB` rolling LRU cache + `256 KiB/s`
//!   background Hot-tier BitTorrent v2 seeder protecting user-pinned favorites.
//! - [`epub`]: Pure-Rust EPUB 2/3 chapter parser & XSS-safe XHTML sanitizer.
//! - [`WifiSyncServer`]: Local Wi-Fi OPDS 1.2 feed (KOReader, Moon+, PocketBook) + zero-JS
//!   E-Ink browser portal with optional 6-digit pairing PIN.

pub mod annotations;
pub mod canonical;
pub mod config;
pub mod engine;
pub mod epub;
pub mod error;
pub mod formats;
pub mod library_import;
pub mod nostr;
pub mod opds;
pub mod publisher;
pub mod seedbox;
pub mod seeder;
pub mod sync_backup;
pub mod updater;
pub mod wifi_sync;

pub use annotations::{
    format_annotations_json, format_annotations_markdown, write_annotations_export_file,
    AnnotationsStore, BookAnnotation, ExportedAnnotationsResult, HighlightColor,
    PdfHighlightRect, SaveAnnotationRequest,
};

pub use canonical::{
    canonical_book_to_parsed, extract_rbk_from_rpk, inspect_rpk_pack,
    install_codec_artifact_into_cas, is_rbk_bytes, is_rbk_file, is_rpk_bytes,
    list_installed_codecs_in_dirs, open_rpk_book_parsed, parse_rbk_bytes, parse_rbk_file,
    render_book_bytes_to_epub3, render_book_bytes_to_html, render_rbk_bytes_to_epub3,
    render_rbk_bytes_to_html, ExportedBookFile, FetchedFacsimilePage, FetchedTier2Asset,
    InstalledCodecInfo, RpkBookSummary, RpkPackOverview,
};
pub use config::{
    normalize_ui_locale, ReaderSettings, DEFAULT_ROLLING_CACHE_BYTES, DEFAULT_UI_LOCALE,
    DEFAULT_UPLOAD_LIMIT_KBPS,
};
pub use engine::{
    AppStatusSnapshot, CuratorSyncStatus, CuratorSyncSummary, DownloadJob, DownloadRequest,
    DownloadState, PackImportReport, ReaderEngine, ReaderSearchRequest, StorageLocationUpdate,
    SwarmTelemetrySnapshot, SwarmTrackerImportReport, SwarmTrackerPreview,
};
pub use epub::{
    build_minimal_epub_bytes, parse_epub_bytes, parse_epub_file, sanitize_reader_html, EpubChapter,
    ParsedEpubBook,
};
pub use error::ReaderCoreError;
pub use formats::{
    inspect_cbz_bytes, inspect_cbz_file, is_safe_external_book_format, is_unc_or_network_path,
    is_windows_verbatim_local_drive_path, normalize_format_hint, normalize_safe_book_extension,
    parse_fb2_bytes, parse_fb2_file, parse_readable_book_file, parse_readable_book_file_with_assets,
    parse_txt_bytes, parse_txt_file, read_cbz_page_bytes, read_cbz_page_file,
    sanitize_cached_book_extension, validate_external_book_file, validate_external_book_path,
    validate_imported_book_magic, validate_local_directory_for_os, ComicPageInfo, ComicPagePayload,
    ParsedComicBook, SAFE_BOOK_EXTENSIONS, SAFE_EXTERNAL_BOOK_EXTENSIONS,
};
pub use library_import::{BulkImportCandidate, BulkImportReport, BulkImportRequest};
pub use manifest::WorkMirrorSource;
pub use nostr::{
    builtin_nostr_relay_presets, discover_nostr_community_curators, parse_curator_directory_event,
    parse_nip35_torrent_event, publish_book_to_nostr_nip35, publish_curator_to_nostr_directory,
    NostrDirectoryCurator, NostrDirectoryRefreshReport, NostrIdentityView, NostrPublishReport,
    NostrRelayPreset, NostrRelayStore, NostrRelaySubscription, NOSTR_DIRECTORY_KIND,
    NOSTR_TORRENT_KIND,
};
pub use opds::{
    builtin_opds_presets, merge_multi_source_hits, merge_multi_source_hits_sorted,
    OpdsCatalogPreset, OpdsCatalogStore, OpdsCatalogSubscription, OpdsCatalogView,
};
pub use publisher::{
    attach_seeded_book_infohash, build_publish_preview, compile_sign_and_assemble_site,
    compile_sign_and_assemble_site_with_rpk, default_publish_trust_priority,
    distill_ingested_books_to_rpk, ingest_catalog_str, ingest_publish_sources,
    load_or_create_keypair, load_publisher_profiles, resolve_next_sequence,
    sanitize_curator_slug, save_publisher_profile, AssembledSiteArtifact, DistilledRpkBundle,
    IngestedBook, IngestedCollection, PublishPreview, PublishPreviewSample,
    PublishPreviewSourceStat, PublishShardRequest, PublishShardResult, PublishedShardProfile,
    RpkPublishSummary,
};
pub use seedbox::{
    SaveSeedboxConfigRequest, SeedboxCandidate, SeedboxClientKind, SeedboxConfig,
    SeedboxConfigView, SeedboxPlan, SeedboxPlanRequest, SeedboxPushReport, SeedboxStatusSnapshot,
    SeedboxTorrentItem, SeedboxZipExportResult, DEFAULT_SEEDBOX_BUDGET_BYTES,
    DEFAULT_SEEDBOX_MAX_SEEDERS, DEFAULT_SEEDBOX_TAG,
};
pub use seeder::{
    BookLibraryMetadata, CacheSummary, CachedBookEntry, ReadingProgress, ReadingStatus,
    RollingCacheManager, UpdateBookMetadataRequest,
};
pub use sync_backup::{
    BackupExportResult, BackupImportReport, EncryptedBackupEnvelope, NostrSyncKeyBundle,
    NostrSyncPullReport, NostrSyncPushReport, OpdsSyncEntry, ReadingStateBackup,
    DEFAULT_PBKDF2_ITERATIONS, ENCRYPTED_BACKUP_FORMAT, ENCRYPTED_BACKUP_KDF, NOSTR_SYNC_D_TAG,
    NOSTR_SYNC_KIND, SYNC_BACKUP_SCHEMA_VERSION,
};
pub use tantivy_p2p_vfs::{FacetBucket, SearchSort};
pub use updater::{
    check_latest_github_release, download_and_verify_update, is_newer_version, parse_semver,
    parse_sha256sums, validate_installer_filename_for_os, validate_staged_installer_for_os,
    validate_trusted_release_asset_url, validate_trusted_release_page_url, DownloadedUpdate,
    UpdateCheckResult, DEFAULT_RELEASES_API_URL, DEFAULT_RELEASES_PAGE_URL,
};
pub use wifi_sync::{WifiSyncServer, WifiSyncStatus};
