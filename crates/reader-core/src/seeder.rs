//! Rolling 10 GiB local cache, Hot-tier BitTorrent v2 background seeder, and reading progress store.
//!
//! Enforces a gentle default budget (`10 GiB`, configurable) by evicting the least-recently-used
//! unpinned books automatically while protecting user-pinned favorites, and promotes acquired
//! books into BitTorrent v2 (`BEP 52`) Hot swarms under the user's gentle upload rate cap.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use archive_schema::Bep52Hasher;
use libtorrent_bridge::{create_torrent, LibtorrentSession};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

use crate::error::ReaderCoreError;

/// Reading workflow state tracked per book in the user's personal library.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingStatus {
    #[default]
    Unread,
    WantToRead,
    Reading,
    Finished,
}

/// Portable user-curated metadata for a book keyed by `file_sha256` (used for pending
/// metadata on not-yet-downloaded books and cross-device Reading State Backup / Sync).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BookLibraryMetadata {
    pub file_sha256: String,
    #[serde(default)]
    pub pinned_by_user: bool,
    #[serde(default)]
    pub reading_status: ReadingStatus,
    #[serde(default)]
    pub shelves: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_index: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isbn13: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default)]
    pub updated_at: u64,
}

/// Patch request for editing a local book's bibliographic and personal-library metadata.
///
/// For optional string fields (`author`, `language`, `series_name`, `isbn13`, `doi`):
/// - `None` leaves the existing value unchanged.
/// - `Some("")` (empty/whitespace) clears the value to `None`.
/// - `Some("...")` sets the trimmed value.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateBookMetadataRequest {
    pub file_sha256: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub year: Option<i64>,
    #[serde(default)]
    pub clear_year: bool,
    #[serde(default)]
    pub reading_status: Option<ReadingStatus>,
    #[serde(default)]
    pub shelves: Option<Vec<String>>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub series_name: Option<String>,
    #[serde(default)]
    pub series_index: Option<f32>,
    #[serde(default)]
    pub clear_series_index: bool,
    #[serde(default)]
    pub isbn13: Option<String>,
    #[serde(default)]
    pub doi: Option<String>,
}

/// Metadata & Hot-tier seeding record for a book stored in the user's local library cache.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedBookEntry {
    pub file_sha256: String,
    pub work_cluster_id: Option<String>,
    pub title: String,
    pub author: Option<String>,
    pub format: String,
    pub language: Option<String>,
    pub year: Option<i64>,
    pub size_bytes: u64,
    pub bt2_merkle_root: Option<String>,
    pub v2_infohash: Option<String>,
    pub v2_torrent_path: Option<PathBuf>,
    pub file_path: PathBuf,
    pub acquired_at: u64,
    pub last_accessed_at: u64,
    /// Pinned favorites are protected from automatic rolling-cache LRU eviction.
    pub pinned_by_user: bool,
    pub seeding_active: bool,
    pub bytes_uploaded: u64,
    pub source_tier: String,
    #[serde(default)]
    pub reading_status: ReadingStatus,
    #[serde(default)]
    pub shelves: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_index: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isbn13: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default)]
    pub metadata_updated_at: u64,
}

/// Persisted reading bookmark for a local EPUB, RBK, FB2, CBZ, or PDF book.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReadingProgress {
    pub file_sha256: String,
    pub chapter_index: usize,
    pub pdf_page: u32,
    pub scroll_ratio: f64,
    #[serde(default)]
    pub total_chapters: Option<usize>,
    #[serde(default)]
    pub total_pages: Option<u32>,
    /// Computed completion percentage in `0.0..=100.0` for Library card progress bars.
    #[serde(default)]
    pub progress_percent: Option<f32>,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheIndexFile {
    schema_version: u32,
    books: Vec<CachedBookEntry>,
    #[serde(default)]
    custom_shelves: Vec<String>,
    #[serde(default)]
    pending_metadata: HashMap<String, BookLibraryMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProgressIndexFile {
    schema_version: u32,
    progress: HashMap<String, ReadingProgress>,
}

/// Summary statistics of the local rolling cache & Hot-tier background seeder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheSummary {
    pub total_books: usize,
    pub pinned_books: usize,
    pub active_seeds: usize,
    pub used_bytes: u64,
    pub budget_bytes: u64,
    pub total_uploaded_bytes: u64,
}

/// Internal options controlling SHA-256 reuse, default pinning, and deferred index flushing
/// during bulk personal-library imports.
#[derive(Debug, Clone, Default)]
pub(crate) struct StorePromoteOptions {
    pub(crate) precomputed_sha256: Option<String>,
    pub(crate) pin_by_default: bool,
    pub(crate) defer_persist: bool,
}

/// Returns `true` for user-initiated personal library imports that must be auto-pinned so
/// rolling P2P cache eviction never silently deletes imported personal books.
pub(crate) fn is_personal_import_tier(source_tier: &str) -> bool {
    matches!(
        source_tier.trim().to_ascii_lowercase().as_str(),
        "local-import" | "calibre-import" | "folder-import" | "rpk-import" | "rpk-extracted"
    )
}

/// Manages local downloaded books, rolling LRU eviction within `budget_bytes`,
/// automatic Hot-tier BitTorrent v2 promotion/seeding, and per-book reading bookmarks.
pub struct RollingCacheManager {
    cache_dir: PathBuf,
    torrents_dir: PathBuf,
    index_path: PathBuf,
    progress_path: PathBuf,
    books: HashMap<String, CachedBookEntry>,
    custom_shelves: Vec<String>,
    pending_metadata: HashMap<String, BookLibraryMetadata>,
    progress: HashMap<String, ReadingProgress>,
    seed_handles: HashMap<String, i64>,
    budget_bytes: u64,
    seeding_enabled: bool,
}

impl RollingCacheManager {
    pub fn open(
        data_dir: &Path,
        budget_bytes: u64,
        seeding_enabled: bool,
    ) -> Result<Self, ReaderCoreError> {
        Self::open_with_books_dir(data_dir, None, budget_bytes, seeding_enabled)
    }

    pub fn open_with_books_dir(
        data_dir: &Path,
        books_dir_override: Option<&Path>,
        budget_bytes: u64,
        seeding_enabled: bool,
    ) -> Result<Self, ReaderCoreError> {
        let cache_dir = books_dir_override
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| data_dir.join("books"));
        let torrents_dir = data_dir.join("hot_torrents");
        fs::create_dir_all(&cache_dir)?;
        fs::create_dir_all(&torrents_dir)?;

        let index_path = data_dir.join("library_cache.json");
        let progress_path = data_dir.join("reading_progress.json");

        let mut books = HashMap::new();
        let mut custom_shelves = Vec::new();
        let mut pending_metadata = HashMap::new();
        let mut healed_entities = false;
        if index_path.exists() {
            let parsed: CacheIndexFile = serde_json::from_slice(&fs::read(&index_path)?)?;
            for mut b in parsed.books {
                if b.file_path.exists() {
                    b.seeding_active = false;
                    let safe_fmt = crate::formats::sanitize_cached_book_extension(&b.format);
                    if b.format != safe_fmt {
                        b.format = safe_fmt.to_owned();
                        healed_entities = true;
                    }
                    b.shelves = normalize_label_list(b.shelves);
                    b.tags = normalize_label_list(b.tags);
                    if b.title.contains("&#") {
                        let decoded = crate::epub::decode_xml_entities(&b.title);
                        if decoded != b.title {
                            b.title = decoded;
                            healed_entities = true;
                        }
                    }
                    if let Some(ref auth) = b.author {
                        if auth.contains("&#") {
                            let decoded = crate::epub::decode_xml_entities(auth);
                            if decoded != *auth {
                                b.author = Some(decoded);
                                healed_entities = true;
                            }
                        }
                    }
                    if let Some(ref series) = b.series_name {
                        if series.contains("&#") {
                            let decoded = crate::epub::decode_xml_entities(series);
                            if decoded != *series {
                                b.series_name = Some(decoded);
                                healed_entities = true;
                            }
                        }
                    }
                    books.insert(b.file_sha256.to_ascii_lowercase(), b);
                }
            }
            custom_shelves = normalize_label_list(parsed.custom_shelves);
            for (sha, meta) in parsed.pending_metadata {
                let key = sha.trim().to_ascii_lowercase();
                if !key.is_empty() {
                    pending_metadata.insert(key, meta);
                }
            }
        }

        let progress = if progress_path.exists() {
            let parsed: ProgressIndexFile = serde_json::from_slice(&fs::read(&progress_path)?)?;
            parsed.progress
        } else {
            HashMap::new()
        };

        let mgr = Self {
            cache_dir,
            torrents_dir,
            index_path,
            progress_path,
            books,
            custom_shelves,
            pending_metadata,
            progress,
            seed_handles: HashMap::new(),
            budget_bytes,
            seeding_enabled,
        };
        if healed_entities {
            let _ = mgr.save_index();
        }
        Ok(mgr)
    }

    pub fn books_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Updates the default storage directory for newly downloaded books and optionally moves all
    /// currently cached books into the new folder (with cross-drive copy/remove fallback and clean
    /// Hot-tier BitTorrent v2 seed re-attachment).
    pub fn set_books_dir(
        &mut self,
        new_dir: &Path,
        migrate_existing: bool,
        session: &LibtorrentSession,
    ) -> Result<usize, ReaderCoreError> {
        if new_dir.as_os_str().is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "books storage directory cannot be empty".into(),
            ));
        }
        fs::create_dir_all(new_dir)?;
        verify_writable_directory(new_dir)?;

        self.cache_dir = new_dir.to_path_buf();
        let mut moved = 0usize;

        if migrate_existing {
            let keys: Vec<String> = self.books.keys().cloned().collect();
            for sha in keys {
                let Some(entry) = self.books.get(&sha) else {
                    continue;
                };
                if !entry.file_path.is_file() {
                    continue;
                }
                let file_name = match entry.file_path.file_name() {
                    Some(n) => n.to_owned(),
                    None => continue,
                };
                let shard_prefix: String = sha.chars().take(2).collect();
                let target_dir = self.cache_dir.join(shard_prefix).join(&sha);
                let target_path = target_dir.join(&file_name);
                if entry.file_path == target_path {
                    continue;
                }

                // Detach active libtorrent seed handle first so Windows doesn't lock the file.
                if let Some(hid) = self.seed_handles.remove(&sha) {
                    let _ = session.remove_torrent(hid, false);
                }

                fs::create_dir_all(&target_dir)?;
                let old_path = entry.file_path.clone();
                let old_parent = old_path.parent().map(Path::to_path_buf);
                move_file_cross_device(&old_path, &target_path)?;
                if let Some(parent) = old_parent {
                    let _ = fs::remove_dir(&parent);
                }

                if let Some(entry_mut) = self.books.get_mut(&sha) {
                    entry_mut.file_path = target_path;
                    entry_mut.seeding_active = false;
                    if self.seeding_enabled {
                        if let Some(ref tp) = entry_mut.v2_torrent_path {
                            if let Ok(tbytes) = fs::read(tp) {
                                if let Ok(hid) = session
                                    .add_torrent_bytes(&tbytes, &target_dir, true, false, false)
                                {
                                    self.seed_handles.insert(sha.clone(), hid);
                                    entry_mut.seeding_active = true;
                                }
                            }
                        }
                    }
                }
                moved += 1;
            }
            if moved > 0 {
                self.save_index()?;
            }
        }

        Ok(moved)
    }

    pub fn set_policy(&mut self, budget_bytes: u64, seeding_enabled: bool, session: &LibtorrentSession) -> Result<Vec<String>, ReaderCoreError> {
        self.budget_bytes = budget_bytes;
        self.seeding_enabled = seeding_enabled;
        if !seeding_enabled {
            for (sha, hid) in self.seed_handles.drain() {
                let _ = session.remove_torrent(hid, false);
                if let Some(book) = self.books.get_mut(&sha) {
                    book.seeding_active = false;
                }
            }
        } else {
            self.restore_background_seeds(session);
        }
        let evicted = self.enforce_rolling_budget(session)?;
        self.save_index()?;
        Ok(evicted)
    }

    /// Detaches every active background-seeding handle from `session` and clears `seed_handles`.
    /// Must be invoked against the outgoing `LibtorrentSession` whenever the engine swaps sessions
    /// so stale handle IDs are never passed to the new session and `restore_background_seeds`
    /// re-attaches all local books cleanly.
    pub fn detach_all_seeds(&mut self, session: &LibtorrentSession) {
        for (sha, hid) in self.seed_handles.drain() {
            let _ = session.remove_torrent(hid, false);
            if let Some(book) = self.books.get_mut(&sha) {
                book.seeding_active = false;
            }
        }
        for book in self.books.values_mut() {
            book.seeding_active = false;
        }
    }

    #[cfg(test)]
    pub(crate) fn seed_handle_for(&self, sha: &str) -> Option<i64> {
        self.seed_handles.get(sha).copied()
    }

    /// Re-attaches all locally cached books with v2 `.torrent` files into the live `LibtorrentSession`.
    pub fn restore_background_seeds(&mut self, session: &LibtorrentSession) {
        if !self.seeding_enabled {
            return;
        }
        for (sha, entry) in &mut self.books {
            if self.seed_handles.contains_key(sha) {
                continue;
            }
            if let Some(ref tp) = entry.v2_torrent_path {
                if let (Ok(tbytes), Some(parent)) = (fs::read(tp), entry.file_path.parent()) {
                    match session.add_torrent_bytes(&tbytes, parent, true, false, false) {
                        Ok(hid) => {
                            self.seed_handles.insert(sha.clone(), hid);
                            entry.seeding_active = true;
                        }
                        Err(err) => {
                            warn!(sha = %sha, %err, "failed to restore hot-tier background seed");
                        }
                    }
                }
            }
        }
    }
}

/// Pre-hashed, atomically written book payload & optional BEP 52 `.torrent` prepared without
/// holding the `RollingCacheManager` mutex.
pub(crate) struct PreparedBookStorage {
    pub(crate) cache_dir: PathBuf,
    pub(crate) file_sha256: String,
    pub(crate) bt2_merkle_root: Option<String>,
    pub(crate) ext: String,
    pub(crate) size_bytes: u64,
    pub(crate) book_dir: PathBuf,
    pub(crate) file_path: PathBuf,
    pub(crate) v2_infohash: Option<String>,
    pub(crate) v2_torrent_path: Option<PathBuf>,
    pub(crate) torrent_bytes: Option<Vec<u8>>,
}

fn write_unique_temp_and_rename(
    dir: &Path,
    stem: &str,
    target: &Path,
    bytes: &[u8],
    chmod_644: bool,
) -> Result<(), ReaderCoreError> {
    fs::create_dir_all(dir)?;
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!("{stem}.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> Result<(), ReaderCoreError> {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if chmod_644 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644));
        }
    }
    if fs::symlink_metadata(target)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        let _ = fs::remove_file(target);
    }
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(&tmp_path, target) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let already_matches = fs::symlink_metadata(target).ok().is_some_and(|m| {
                    !m.file_type().is_symlink() && m.is_file() && m.len() == bytes.len() as u64
                }) && fs::read(target).ok().as_deref() == Some(bytes);
                if already_matches {
                    let _ = fs::remove_file(&tmp_path);
                    return Ok(());
                }
                last_err = Some(err);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp_path);
    Err(last_err.expect("rename loop records error").into())
}

/// Computes SHA-256 + BEP 52 Merkle root, writes `{sha256}.{ext}` atomically with a unique temp
/// filename, builds a standalone BEP 52 `.torrent`, and writes it atomically — all without holding
/// the `RollingCacheManager` lock.
pub(crate) fn prepare_book_storage(
    cache_dir: &Path,
    torrents_dir: &Path,
    bytes: &[u8],
    format: &str,
    title: &str,
    web_seeds: Vec<String>,
    precomputed_sha256: Option<&str>,
) -> Result<PreparedBookStorage, ReaderCoreError> {
    let file_sha256 = match precomputed_sha256 {
        Some(pre) if pre.len() == 64 && pre.bytes().all(|b| b.is_ascii_hexdigit()) => {
            pre.to_ascii_lowercase()
        }
        _ => {
            let mut sha = Sha256::new();
            sha.update(bytes);
            hex::encode(sha.finalize())
        }
    };

    let mut bep52 = Bep52Hasher::new();
    bep52.update(bytes);
    let bt2_merkle_root = bep52.finalize().map(hex::encode);

    // Strictly allowlist cached book extensions so untrusted catalog metadata can never
    // write executable/script files (e.g. `.exe`, `.bat`, `.command`, `.scpt`, `.sh`) or
    // traverse outside `book_dir`. Unrecognized formats are quarantined as inert `.bin`.
    let ext = crate::formats::sanitize_cached_book_extension(format).to_owned();

    let book_dir = cache_dir.join(&file_sha256[..2]).join(&file_sha256);
    fs::create_dir_all(&book_dir)?;
    let file_path = book_dir.join(format!("{file_sha256}.{ext}"));
    if file_path.parent() != Some(book_dir.as_path()) {
        return Err(ReaderCoreError::InvalidRequest(
            "refusing to write cached book outside content-addressed directory".into(),
        ));
    }
    write_unique_temp_and_rename(
        &book_dir,
        &format!("{file_sha256}.{ext}"),
        &file_path,
        bytes,
        true,
    )?;

    let mut v2_infohash = None;
    let mut v2_torrent_path = None;
    let mut torrent_bytes = None;
    if !bytes.is_empty() {
        let piece_size = choose_piece_size(bytes.len() as u64);
        match create_torrent(&file_path, piece_size, true, web_seeds, title) {
            Ok(created) => {
                let tp = torrents_dir.join(format!("{file_sha256}.torrent"));
                write_unique_temp_and_rename(
                    torrents_dir,
                    &format!("{file_sha256}.torrent"),
                    &tp,
                    &created.torrent_bytes,
                    false,
                )?;
                v2_infohash = Some(created.v2_infohash);
                v2_torrent_path = Some(tp);
                torrent_bytes = Some(created.torrent_bytes);
            }
            Err(err) => {
                warn!(%err, "failed to create BitTorrent v2 promotion torrent");
            }
        }
    }

    Ok(PreparedBookStorage {
        cache_dir: cache_dir.to_path_buf(),
        file_sha256,
        bt2_merkle_root,
        ext,
        size_bytes: bytes.len() as u64,
        book_dir,
        file_path,
        v2_infohash,
        v2_torrent_path,
        torrent_bytes,
    })
}

impl RollingCacheManager {
    pub(crate) fn storage_dirs(&self) -> (PathBuf, PathBuf) {
        (self.cache_dir.clone(), self.torrents_dir.clone())
    }

    /// Commits a previously prepared book under the cache lock, relocating the file if
    /// `books_storage_dir` changed concurrently while `prepare_book_storage` ran unlocked.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_prepared_book(
        &mut self,
        mut prepared: PreparedBookStorage,
        work_cluster_id: Option<String>,
        title: String,
        author: Option<String>,
        language: Option<String>,
        year: Option<i64>,
        source_tier: String,
        session: &LibtorrentSession,
        opts: StorePromoteOptions,
    ) -> Result<(CachedBookEntry, Vec<String>), ReaderCoreError> {
        if self.cache_dir != prepared.cache_dir {
            let new_book_dir = self
                .cache_dir
                .join(&prepared.file_sha256[..2])
                .join(&prepared.file_sha256);
            fs::create_dir_all(&new_book_dir)?;
            let new_file_path = new_book_dir.join(format!("{}.{}", prepared.file_sha256, prepared.ext));
            if new_file_path != prepared.file_path {
                if fs::rename(&prepared.file_path, &new_file_path).is_err() {
                    let data = fs::read(&prepared.file_path)?;
                    write_unique_temp_and_rename(
                        &new_book_dir,
                        &format!("{}.{}", prepared.file_sha256, prepared.ext),
                        &new_file_path,
                        &data,
                        true,
                    )?;
                    let _ = fs::remove_file(&prepared.file_path);
                }
                prepared.book_dir = new_book_dir;
                prepared.file_path = new_file_path;
            }
        }

        let mut seeding_active = false;
        if let Some(ref tb) = prepared.torrent_bytes {
            if self.seeding_enabled {
                if let Some(prev_hid) = self.seed_handles.remove(&prepared.file_sha256) {
                    let _ = session.remove_torrent(prev_hid, false);
                }
                if let Ok(hid) =
                    session.add_torrent_bytes(tb, &prepared.book_dir, true, false, false)
                {
                    self.seed_handles.insert(prepared.file_sha256.clone(), hid);
                    seeding_active = true;
                }
            }
        }

        let now = now_unix_secs();
        let prev = self.books.get(&prepared.file_sha256);
        let pending = if prev.is_none() {
            self.pending_metadata.remove(&prepared.file_sha256)
        } else {
            None
        };
        let (
            prev_pinned,
            reading_status,
            shelves,
            tags,
            series_name,
            series_index,
            isbn13,
            doi,
            metadata_updated_at,
        ) = if let Some(b) = prev {
            (
                b.pinned_by_user,
                b.reading_status,
                b.shelves.clone(),
                b.tags.clone(),
                b.series_name.clone(),
                b.series_index,
                b.isbn13.clone(),
                b.doi.clone(),
                b.metadata_updated_at,
            )
        } else if let Some(p) = pending {
            (
                p.pinned_by_user || opts.pin_by_default,
                p.reading_status,
                normalize_label_list(p.shelves),
                normalize_label_list(p.tags),
                p.series_name,
                p.series_index,
                p.isbn13,
                p.doi,
                p.updated_at,
            )
        } else {
            (
                opts.pin_by_default,
                ReadingStatus::Unread,
                Vec::new(),
                Vec::new(),
                None,
                None,
                None,
                None,
                0,
            )
        };
        let file_sha256 = prepared.file_sha256;
        let entry = CachedBookEntry {
            file_sha256: file_sha256.clone(),
            work_cluster_id,
            title,
            author,
            format: prepared.ext,
            language,
            year,
            size_bytes: prepared.size_bytes,
            bt2_merkle_root: prepared.bt2_merkle_root,
            v2_infohash: prepared.v2_infohash,
            v2_torrent_path: prepared.v2_torrent_path,
            file_path: prepared.file_path,
            acquired_at: now,
            last_accessed_at: now,
            pinned_by_user: prev_pinned,
            seeding_active,
            bytes_uploaded: 0,
            source_tier,
            reading_status,
            shelves,
            tags,
            series_name,
            series_index,
            isbn13,
            doi,
            metadata_updated_at,
        };
        self.books.insert(file_sha256, entry.clone());

        if opts.defer_persist {
            Ok((entry, Vec::new()))
        } else {
            let evicted = self.enforce_rolling_budget(session)?;
            self.save_index()?;
            Ok((entry, evicted))
        }
    }

    /// Stores verified book bytes in the rolling cache, builds a standalone `BEP 52` BitTorrent v2
    /// `.torrent`, starts background seeding (if enabled), and evicts oldest unpinned books if over budget.
    #[allow(clippy::too_many_arguments)]
    pub fn store_and_promote(
        &mut self,
        bytes: &[u8],
        work_cluster_id: Option<String>,
        title: String,
        author: Option<String>,
        format: String,
        language: Option<String>,
        year: Option<i64>,
        source_tier: String,
        web_seeds: Vec<String>,
        session: &LibtorrentSession,
    ) -> Result<(CachedBookEntry, Vec<String>), ReaderCoreError> {
        let opts = StorePromoteOptions {
            precomputed_sha256: None,
            pin_by_default: is_personal_import_tier(&source_tier),
            defer_persist: false,
        };
        self.store_and_promote_with_options(
            bytes,
            work_cluster_id,
            title,
            author,
            format,
            language,
            year,
            source_tier,
            web_seeds,
            session,
            opts,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn store_and_promote_with_options(
        &mut self,
        bytes: &[u8],
        work_cluster_id: Option<String>,
        title: String,
        author: Option<String>,
        format: String,
        language: Option<String>,
        year: Option<i64>,
        source_tier: String,
        web_seeds: Vec<String>,
        session: &LibtorrentSession,
        opts: StorePromoteOptions,
    ) -> Result<(CachedBookEntry, Vec<String>), ReaderCoreError> {
        let prepared = prepare_book_storage(
            &self.cache_dir,
            &self.torrents_dir,
            bytes,
            &format,
            &title,
            web_seeds,
            opts.precomputed_sha256.as_deref(),
        )?;
        self.commit_prepared_book(
            prepared,
            work_cluster_id,
            title,
            author,
            language,
            year,
            source_tier,
            session,
            opts,
        )
    }

    pub(crate) fn flush_index(&self) -> Result<(), ReaderCoreError> {
        self.save_index()
    }

    pub(crate) fn total_used_bytes(&self) -> u64 {
        self.books.values().map(|b| b.size_bytes).sum()
    }

    pub(crate) fn budget_bytes(&self) -> u64 {
        self.budget_bytes
    }

    /// Evicts oldest unpinned books (LRU by `last_accessed_at`) until total cache size `<= budget_bytes`.
    pub fn enforce_rolling_budget(
        &mut self,
        session: &LibtorrentSession,
    ) -> Result<Vec<String>, ReaderCoreError> {
        let mut used: u64 = self.books.values().map(|b| b.size_bytes).sum();
        if used <= self.budget_bytes {
            return Ok(Vec::new());
        }

        let mut unpinned: Vec<(String, u64, u64)> = self
            .books
            .values()
            .filter(|b| !b.pinned_by_user)
            .map(|b| (b.file_sha256.clone(), b.last_accessed_at, b.size_bytes))
            .collect();
        // Oldest last_accessed_at evicted first (tie-break: largest first)
        unpinned.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)));

        let mut evicted = Vec::new();
        for (sha, _, size) in unpinned {
            if used <= self.budget_bytes {
                break;
            }
            self.remove_internal(&sha, session);
            used = used.saturating_sub(size);
            info!(file_sha256 = %sha, freed_bytes = size, "evicted unpinned book from rolling cache");
            evicted.push(sha);
        }
        Ok(evicted)
    }

    pub fn get(&self, file_sha256: &str) -> Option<&CachedBookEntry> {
        self.books.get(&file_sha256.to_ascii_lowercase())
    }

    pub fn touch(&mut self, file_sha256: &str) -> Result<CachedBookEntry, ReaderCoreError> {
        let key = file_sha256.to_ascii_lowercase();
        let entry = self
            .books
            .get_mut(&key)
            .ok_or_else(|| ReaderCoreError::BookNotFound(file_sha256.to_owned()))?;
        entry.last_accessed_at = now_unix_secs();
        let cloned = entry.clone();
        self.save_index()?;
        Ok(cloned)
    }

    /// Touches and returns a cached book matching `work_cluster_id` (used when an open-access
    /// or magnet catalog entry did not pre-populate `file_sha256` before first download).
    pub fn touch_by_work_cluster_id(
        &mut self,
        work_cluster_id: &str,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        let target = work_cluster_id.trim();
        if target.is_empty() {
            return Err(ReaderCoreError::BookNotFound(String::new()));
        }
        let sha_key = self
            .books
            .iter()
            .find(|(_, b)| b.work_cluster_id.as_deref() == Some(target))
            .map(|(k, _)| k.clone())
            .ok_or_else(|| ReaderCoreError::BookNotFound(target.to_owned()))?;
        self.touch(&sha_key)
    }

    pub fn set_pinned(
        &mut self,
        file_sha256: &str,
        pinned: bool,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        let key = file_sha256.to_ascii_lowercase();
        let entry = self
            .books
            .get_mut(&key)
            .ok_or_else(|| ReaderCoreError::BookNotFound(file_sha256.to_owned()))?;
        entry.pinned_by_user = pinned;
        entry.metadata_updated_at = now_unix_secs();
        let cloned = entry.clone();
        self.save_index()?;
        Ok(cloned)
    }

    /// Updates bibliographic and personal-library metadata on a locally cached book.
    pub fn update_book_metadata(
        &mut self,
        req: UpdateBookMetadataRequest,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        self.update_book_metadata_inner(req, true)
    }

    pub(crate) fn update_book_metadata_deferred(
        &mut self,
        req: UpdateBookMetadataRequest,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        self.update_book_metadata_inner(req, false)
    }

    fn update_book_metadata_inner(
        &mut self,
        req: UpdateBookMetadataRequest,
        persist: bool,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        let key = req.file_sha256.trim().to_ascii_lowercase();
        let now = now_unix_secs();
        let mut new_custom_shelves = Vec::new();
        let cloned = {
            let entry = self
                .books
                .get_mut(&key)
                .ok_or_else(|| ReaderCoreError::BookNotFound(req.file_sha256.clone()))?;

            if let Some(title) = req.title {
                let t = title.trim();
                if !t.is_empty() {
                    entry.title = t.to_owned();
                }
            }
            if let Some(author) = req.author {
                let a = author.trim();
                entry.author = if a.is_empty() { None } else { Some(a.to_owned()) };
            }
            if let Some(lang) = req.language {
                let l = lang.trim().to_ascii_lowercase();
                entry.language = if l.is_empty() { None } else { Some(l) };
            }
            if req.clear_year {
                entry.year = None;
            } else if let Some(y) = req.year {
                entry.year = Some(y);
            }
            if let Some(status) = req.reading_status {
                entry.reading_status = status;
            }
            if let Some(shelves) = req.shelves {
                let norm = normalize_label_list(shelves);
                new_custom_shelves = norm.clone();
                entry.shelves = norm;
            }
            if let Some(tags) = req.tags {
                entry.tags = normalize_label_list(tags);
            }
            if let Some(series) = req.series_name {
                let s = series.trim();
                entry.series_name = if s.is_empty() { None } else { Some(s.to_owned()) };
            }
            if req.clear_series_index {
                entry.series_index = None;
            } else if let Some(idx) = req.series_index {
                if idx.is_finite() && idx >= 0.0 {
                    entry.series_index = Some(idx);
                }
            }
            if let Some(isbn) = req.isbn13 {
                let s = isbn.trim();
                entry.isbn13 = if s.is_empty() { None } else { Some(s.to_owned()) };
            }
            if let Some(doi) = req.doi {
                let s = doi.trim();
                entry.doi = if s.is_empty() { None } else { Some(s.to_owned()) };
            }
            entry.metadata_updated_at = now;
            entry.clone()
        };

        for shelf in new_custom_shelves {
            if !self.custom_shelves.iter().any(|s| s.eq_ignore_ascii_case(&shelf)) {
                self.custom_shelves.push(shelf);
            }
        }
        self.custom_shelves = normalize_label_list(std::mem::take(&mut self.custom_shelves));
        if persist {
            self.save_index()?;
        }
        Ok(cloned)
    }

    pub fn list_shelves(&self) -> Vec<String> {
        let mut all = self.custom_shelves.clone();
        for b in self.books.values() {
            all.extend(b.shelves.iter().cloned());
        }
        normalize_label_list(all)
    }

    pub fn create_shelf(&mut self, name: &str) -> Result<Vec<String>, ReaderCoreError> {
        let clean = name.trim();
        if clean.is_empty() {
            return Err(ReaderCoreError::InvalidRequest("shelf name cannot be empty".into()));
        }
        if !self.custom_shelves.iter().any(|s| s.eq_ignore_ascii_case(clean)) {
            self.custom_shelves.push(clean.to_owned());
            self.custom_shelves = normalize_label_list(std::mem::take(&mut self.custom_shelves));
            self.save_index()?;
        }
        Ok(self.list_shelves())
    }

    pub fn rename_shelf(
        &mut self,
        old_name: &str,
        new_name: &str,
    ) -> Result<Vec<String>, ReaderCoreError> {
        let old_clean = old_name.trim();
        let new_clean = new_name.trim();
        if old_clean.is_empty() || new_clean.is_empty() {
            return Err(ReaderCoreError::InvalidRequest("shelf name cannot be empty".into()));
        }
        let now = now_unix_secs();
        let mut changed = false;
        for s in &mut self.custom_shelves {
            if s.eq_ignore_ascii_case(old_clean) {
                *s = new_clean.to_owned();
                changed = true;
            }
        }
        self.custom_shelves = normalize_label_list(std::mem::take(&mut self.custom_shelves));
        for b in self.books.values_mut() {
            let mut touched = false;
            for s in &mut b.shelves {
                if s.eq_ignore_ascii_case(old_clean) {
                    *s = new_clean.to_owned();
                    touched = true;
                }
            }
            if touched {
                b.shelves = normalize_label_list(std::mem::take(&mut b.shelves));
                b.metadata_updated_at = now;
                changed = true;
            }
        }
        for p in self.pending_metadata.values_mut() {
            let mut touched = false;
            for s in &mut p.shelves {
                if s.eq_ignore_ascii_case(old_clean) {
                    *s = new_clean.to_owned();
                    touched = true;
                }
            }
            if touched {
                p.shelves = normalize_label_list(std::mem::take(&mut p.shelves));
                p.updated_at = now;
                changed = true;
            }
        }
        if changed {
            self.save_index()?;
        }
        Ok(self.list_shelves())
    }

    pub fn delete_shelf(&mut self, name: &str) -> Result<Vec<String>, ReaderCoreError> {
        let target = name.trim();
        if target.is_empty() {
            return Ok(self.list_shelves());
        }
        let now = now_unix_secs();
        let before = self.custom_shelves.len();
        self.custom_shelves.retain(|s| !s.eq_ignore_ascii_case(target));
        let mut changed = self.custom_shelves.len() != before;
        for b in self.books.values_mut() {
            let blen = b.shelves.len();
            b.shelves.retain(|s| !s.eq_ignore_ascii_case(target));
            if b.shelves.len() != blen {
                b.metadata_updated_at = now;
                changed = true;
            }
        }
        for p in self.pending_metadata.values_mut() {
            let plen = p.shelves.len();
            p.shelves.retain(|s| !s.eq_ignore_ascii_case(target));
            if p.shelves.len() != plen {
                p.updated_at = now;
                changed = true;
            }
        }
        if changed {
            self.save_index()?;
        }
        Ok(self.list_shelves())
    }

    pub fn batch_assign_shelf(
        &mut self,
        file_sha256s: &[String],
        shelf: &str,
        add: bool,
    ) -> Result<usize, ReaderCoreError> {
        let clean = shelf.trim();
        if clean.is_empty() {
            return Err(ReaderCoreError::InvalidRequest("shelf name cannot be empty".into()));
        }
        let now = now_unix_secs();
        let mut updated = 0usize;
        if add && !self.custom_shelves.iter().any(|s| s.eq_ignore_ascii_case(clean)) {
            self.custom_shelves.push(clean.to_owned());
            self.custom_shelves = normalize_label_list(std::mem::take(&mut self.custom_shelves));
        }
        for raw_sha in file_sha256s {
            let key = raw_sha.trim().to_ascii_lowercase();
            if let Some(book) = self.books.get_mut(&key) {
                if add {
                    if !book.shelves.iter().any(|s| s.eq_ignore_ascii_case(clean)) {
                        book.shelves.push(clean.to_owned());
                        book.shelves = normalize_label_list(std::mem::take(&mut book.shelves));
                        book.metadata_updated_at = now;
                        updated += 1;
                    }
                } else {
                    let prev_len = book.shelves.len();
                    book.shelves.retain(|s| !s.eq_ignore_ascii_case(clean));
                    if book.shelves.len() != prev_len {
                        book.metadata_updated_at = now;
                        updated += 1;
                    }
                }
            }
        }
        if updated > 0 || add {
            self.save_index()?;
        }
        Ok(updated)
    }

    /// Exports portable per-book metadata (both cached and pending) plus custom shelf names.
    pub fn export_metadata_map(&self) -> (HashMap<String, BookLibraryMetadata>, Vec<String>) {
        let mut map = self.pending_metadata.clone();
        for (sha, b) in &self.books {
            let has_user_data = b.pinned_by_user
                || b.reading_status != ReadingStatus::Unread
                || !b.shelves.is_empty()
                || !b.tags.is_empty()
                || b.series_name.is_some()
                || b.series_index.is_some()
                || b.isbn13.is_some()
                || b.doi.is_some()
                || b.metadata_updated_at > 0;
            if has_user_data {
                map.insert(
                    sha.clone(),
                    BookLibraryMetadata {
                        file_sha256: sha.clone(),
                        pinned_by_user: b.pinned_by_user,
                        reading_status: b.reading_status,
                        shelves: b.shelves.clone(),
                        tags: b.tags.clone(),
                        series_name: b.series_name.clone(),
                        series_index: b.series_index,
                        isbn13: b.isbn13.clone(),
                        doi: b.doi.clone(),
                        updated_at: b.metadata_updated_at,
                    },
                );
            }
        }
        (map, self.list_shelves())
    }

    /// Merges incoming reading progress (LWW by `updated_at`), custom shelves (set union),
    /// and per-book metadata (LWW by `updated_at`; stores offline records in `pending_metadata`).
    pub fn merge_metadata_and_progress(
        &mut self,
        incoming_progress: &HashMap<String, ReadingProgress>,
        incoming_metadata: &HashMap<String, BookLibraryMetadata>,
        incoming_shelves: &[String],
    ) -> Result<(usize, usize), ReaderCoreError> {
        let mut progress_merged = 0usize;
        for (sha, inc) in incoming_progress {
            let key = sha.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            let replace = match self.progress.get(&key) {
                Some(cur) => inc.updated_at > cur.updated_at,
                None => true,
            };
            if replace {
                let mut cloned = inc.clone();
                cloned.file_sha256 = key.clone();
                self.progress.insert(key, cloned);
                progress_merged += 1;
            }
        }
        if progress_merged > 0 {
            self.save_progress_file()?;
        }

        let mut meta_merged = 0usize;
        let prev_shelves_len = self.custom_shelves.len();
        let mut combined_shelves = self.custom_shelves.clone();
        combined_shelves.extend(incoming_shelves.iter().cloned());
        self.custom_shelves = normalize_label_list(combined_shelves);
        let mut index_dirty = self.custom_shelves.len() != prev_shelves_len;

        for (sha, inc) in incoming_metadata {
            let key = sha.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            if let Some(book) = self.books.get_mut(&key) {
                if inc.updated_at >= book.metadata_updated_at && inc.updated_at > 0 {
                    book.pinned_by_user = inc.pinned_by_user || book.pinned_by_user;
                    book.reading_status = inc.reading_status;
                    book.shelves = normalize_label_list(inc.shelves.clone());
                    book.tags = normalize_label_list(inc.tags.clone());
                    book.series_name = inc.series_name.clone();
                    book.series_index = inc.series_index;
                    book.isbn13 = inc.isbn13.clone();
                    book.doi = inc.doi.clone();
                    book.metadata_updated_at = inc.updated_at;
                    meta_merged += 1;
                    index_dirty = true;
                }
            } else {
                let replace = match self.pending_metadata.get(&key) {
                    Some(cur) => inc.updated_at > cur.updated_at,
                    None => true,
                };
                if replace {
                    let mut p = inc.clone();
                    p.file_sha256 = key.clone();
                    p.shelves = normalize_label_list(p.shelves);
                    p.tags = normalize_label_list(p.tags);
                    self.pending_metadata.insert(key, p);
                    meta_merged += 1;
                    index_dirty = true;
                }
            }
        }
        if index_dirty {
            self.save_index()?;
        }
        Ok((progress_merged, meta_merged))
    }

    pub fn delete_book(
        &mut self,
        file_sha256: &str,
        session: &LibtorrentSession,
    ) -> Result<bool, ReaderCoreError> {
        let key = file_sha256.to_ascii_lowercase();
        let existed = self.books.contains_key(&key);
        if existed {
            self.remove_internal(&key, session);
            self.save_index()?;
        }
        Ok(existed)
    }

    pub fn list_books(&mut self, session: &LibtorrentSession) -> Vec<CachedBookEntry> {
        self.refresh_upload_stats(session);
        let mut list: Vec<CachedBookEntry> = self.books.values().cloned().collect();
        list.sort_by(|a, b| {
            b.pinned_by_user
                .cmp(&a.pinned_by_user)
                .then_with(|| b.last_accessed_at.cmp(&a.last_accessed_at))
                .then_with(|| a.title.cmp(&b.title))
        });
        list
    }

    pub fn summary(&mut self, session: &LibtorrentSession) -> CacheSummary {
        self.refresh_upload_stats(session);
        CacheSummary {
            total_books: self.books.len(),
            pinned_books: self.books.values().filter(|b| b.pinned_by_user).count(),
            active_seeds: self.books.values().filter(|b| b.seeding_active).count(),
            used_bytes: self.books.values().map(|b| b.size_bytes).sum(),
            budget_bytes: self.budget_bytes,
            total_uploaded_bytes: self.books.values().map(|b| b.bytes_uploaded).sum(),
        }
    }

    pub fn save_progress(&mut self, mut p: ReadingProgress) -> Result<ReadingProgress, ReaderCoreError> {
        p.file_sha256 = p.file_sha256.to_ascii_lowercase();
        p.scroll_ratio = if p.scroll_ratio.is_finite() {
            p.scroll_ratio.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Some(pct) = p.progress_percent {
            p.progress_percent = Some(if pct.is_finite() {
                pct.clamp(0.0, 100.0)
            } else {
                0.0
            });
        } else if let Some(total_p) = p.total_pages.filter(|&t| t > 0) {
            let pct = ((p.pdf_page.min(total_p) as f64 / total_p as f64) * 100.0).clamp(0.0, 100.0);
            p.progress_percent = Some(pct as f32);
        } else if let Some(total_c) = p.total_chapters.filter(|&t| t > 0) {
            let ch = p.chapter_index.min(total_c.saturating_sub(1)) as f64;
            let pct = (((ch + p.scroll_ratio) / total_c as f64) * 100.0).clamp(0.0, 100.0);
            p.progress_percent = Some(pct as f32);
        }
        p.updated_at = now_unix_secs();
        self.progress.insert(p.file_sha256.clone(), p.clone());
        self.save_progress_file()?;

        // Auto-advance reading status based on real reading completion.
        if let Some(pct) = p.progress_percent {
            let mut status_changed = false;
            if let Some(book) = self.books.get_mut(&p.file_sha256) {
                if pct >= 98.0 && book.reading_status != ReadingStatus::Finished {
                    book.reading_status = ReadingStatus::Finished;
                    book.metadata_updated_at = p.updated_at;
                    status_changed = true;
                } else if pct > 0.0
                    && matches!(
                        book.reading_status,
                        ReadingStatus::Unread | ReadingStatus::WantToRead
                    )
                {
                    book.reading_status = ReadingStatus::Reading;
                    book.metadata_updated_at = p.updated_at;
                    status_changed = true;
                }
            }
            if status_changed {
                let _ = self.save_index();
            }
        }
        Ok(p)
    }

    pub fn get_progress(&self, file_sha256: &str) -> Option<ReadingProgress> {
        self.progress.get(&file_sha256.to_ascii_lowercase()).cloned()
    }

    pub fn list_progress(&self) -> HashMap<String, ReadingProgress> {
        self.progress.clone()
    }

    fn save_progress_file(&self) -> Result<(), ReaderCoreError> {
        let file = ProgressIndexFile {
            schema_version: 1,
            progress: self.progress.clone(),
        };
        let tmp = self.progress_path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        fs::rename(&tmp, &self.progress_path)?;
        Ok(())
    }

    fn refresh_upload_stats(&mut self, session: &LibtorrentSession) {
        for (sha, &hid) in &self.seed_handles {
            if let (Some(book), Ok(st)) = (self.books.get_mut(sha), session.status(hid)) {
                book.bytes_uploaded = st.total_payload_upload;
                book.seeding_active = st.is_seeding;
            }
        }
    }

    pub fn seeding_live_rates(&self, session: &LibtorrentSession) -> (u64, u32) {
        let mut up_bps = 0u64;
        let mut peers = 0u32;
        for &hid in self.seed_handles.values() {
            if let Ok(st) = session.status(hid) {
                up_bps = up_bps.saturating_add(st.upload_payload_rate.max(0) as u64);
                peers = peers.saturating_add(st.num_peers.max(0) as u32);
            }
        }
        (up_bps, peers)
    }

    fn remove_internal(&mut self, sha: &str, session: &LibtorrentSession) {
        if let Some(hid) = self.seed_handles.remove(sha) {
            let _ = session.remove_torrent(hid, false);
        }
        if let Some(entry) = self.books.remove(sha) {
            if let Some(parent) = entry.file_path.parent() {
                let _ = fs::remove_dir_all(parent);
            }
            if let Some(ref tp) = entry.v2_torrent_path {
                let _ = fs::remove_file(tp);
            }
        }
    }

    fn save_index(&self) -> Result<(), ReaderCoreError> {
        let mut books: Vec<CachedBookEntry> = self.books.values().cloned().collect();
        books.sort_by(|a, b| a.file_sha256.cmp(&b.file_sha256));
        let file = CacheIndexFile {
            schema_version: 1,
            books,
            custom_shelves: self.custom_shelves.clone(),
            pending_metadata: self.pending_metadata.clone(),
        };
        let tmp = self.index_path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        fs::rename(&tmp, &self.index_path)?;
        Ok(())
    }
}

/// Trims, drops empties, deduplicates case-insensitively (preserving first-seen casing), and sorts labels.
pub fn normalize_label_list(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for raw in items {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.insert(lower) {
            out.push(trimmed.to_owned());
        }
    }
    out.sort_by_key(|a| a.to_ascii_lowercase());
    out
}

fn verify_writable_directory(dir: &Path) -> Result<(), ReaderCoreError> {
    let probe = dir.join(format!(".raivo_write_probe_{}", std::process::id()));
    fs::write(&probe, b"ok")?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn move_file_cross_device(src: &Path, dst: &Path) -> Result<(), ReaderCoreError> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dst)?;
            fs::remove_file(src)?;
            Ok(())
        }
    }
}

fn choose_piece_size(size: u64) -> i32 {
    if size <= 256 * 1024 {
        16_384
    } else if size <= 4 * 1024 * 1024 {
        65_536
    } else {
        262_144
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use libtorrent_bridge::loopback_session_config;
    use tempfile::tempdir;

    #[test]
    fn rolling_cache_evicts_oldest_unpinned_and_protects_pinned_favorites() {
        let tmp = tempdir().unwrap();
        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();

        // Budget strictly fits 2 x 40 KiB books (85 KiB)
        let mut mgr = RollingCacheManager::open(tmp.path(), 85_000, true).unwrap();

        let b1 = vec![0x11u8; 40_000];
        let b2 = vec![0x22u8; 40_000];
        let b3 = vec![0x33u8; 40_000];

        let (e1, ev1) = mgr
            .store_and_promote(
                &b1,
                None,
                "Book One (Pinned Favorite)".into(),
                Some("Author A".into()),
                "epub".into(),
                Some("en".into()),
                Some(2020),
                "hot-v2".into(),
                vec![],
                &session,
            )
            .unwrap();
        assert!(ev1.is_empty());
        assert!(e1.v2_infohash.is_some());

        // Pin Book One so it is protected from LRU eviction!
        mgr.set_pinned(&e1.file_sha256, true).unwrap();

        // Make Book One appear older, Book Two newer (unpinned)
        let (e2, ev2) = mgr
            .store_and_promote(
                &b2,
                None,
                "Book Two (Unpinned)".into(),
                Some("Author B".into()),
                "epub".into(),
                Some("en".into()),
                Some(2021),
                "hot-v2".into(),
                vec![],
                &session,
            )
            .unwrap();
        assert!(ev2.is_empty());
        // Force e2 to be strictly older than e3
        mgr.books.get_mut(&e2.file_sha256).unwrap().last_accessed_at = 100;

        // Storing Book Three exceeds 85 KiB -> MUST evict unpinned Book Two, NOT pinned Book One!
        let (e3, ev3) = mgr
            .store_and_promote(
                &b3,
                None,
                "Book Three (Fresh)".into(),
                Some("Author C".into()),
                "pdf".into(),
                Some("en".into()),
                Some(2024),
                "cold-v1-promoted".into(),
                vec![],
                &session,
            )
            .unwrap();
        assert_eq!(ev3, vec![e2.file_sha256.clone()]);
        assert!(mgr.get(&e1.file_sha256).is_some(), "pinned book must survive eviction");
        assert!(mgr.get(&e2.file_sha256).is_none(), "oldest unpinned book must be evicted");
        assert!(mgr.get(&e3.file_sha256).is_some());
        assert!(mgr.summary(&session).used_bytes <= 85_000);
    }

    #[test]
    fn custom_books_storage_dir_and_cross_folder_migration_preserves_books_and_seeds() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("app_data");
        let custom_dir = tmp.path().join("external_books_drive");
        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();

        let mut mgr = RollingCacheManager::open(&data_dir, 10 * 1024 * 1024, true).unwrap();
        let payload = b"%PDF-1.4\nhello custom storage world\n%%EOF".to_vec();
        let (entry, _) = mgr
            .store_and_promote(
                &payload,
                Some("W-CUSTOM-1".into()),
                "Storage Test PDF".into(),
                Some("Tester".into()),
                "pdf".into(),
                Some("en".into()),
                Some(2026),
                "local-import".into(),
                vec![],
                &session,
            )
            .unwrap();
        assert!(entry.file_path.starts_with(data_dir.join("books")));

        let moved = mgr.set_books_dir(&custom_dir, true, &session).unwrap();
        assert_eq!(moved, 1);
        let updated = mgr.get(&entry.file_sha256).unwrap();
        assert!(updated.file_path.starts_with(&custom_dir));
        assert_eq!(fs::read(&updated.file_path).unwrap(), payload);

        // Re-opening RollingCacheManager with custom_dir preserves the migrated book!
        drop(mgr);
        let reopened =
            RollingCacheManager::open_with_books_dir(&data_dir, Some(&custom_dir), 10 * 1024 * 1024, true)
                .unwrap();
        assert_eq!(reopened.books_dir(), custom_dir.as_path());
        assert!(reopened.get(&entry.file_sha256).is_some());
    }

    #[test]
    fn shelves_metadata_pending_inheritance_and_auto_status_advancement() {
        let tmp = tempdir().unwrap();
        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let mut mgr = RollingCacheManager::open(tmp.path(), 10 * 1024 * 1024, false).unwrap();

        // Create empty custom shelf and verify persistence
        assert_eq!(mgr.create_shelf("STEM Classics").unwrap(), vec!["STEM Classics"]);

        let payload = b"Foundation volume 1 content".to_vec();
        let (entry, _) = mgr
            .store_and_promote(
                &payload,
                None,
                "Foundation".into(),
                Some("Isaac Asimov".into()),
                "txt".into(),
                Some("en".into()),
                Some(1951),
                "local-import".into(),
                vec![],
                &session,
            )
            .unwrap();

        let edited = mgr
            .update_book_metadata(UpdateBookMetadataRequest {
                file_sha256: entry.file_sha256.clone(),
                shelves: Some(vec!["Sci-Fi".into(), "sci-fi".into()]),
                tags: Some(vec!["classic".into(), "space".into()]),
                series_name: Some("Foundation".into()),
                series_index: Some(1.0),
                reading_status: Some(ReadingStatus::WantToRead),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(edited.shelves, vec!["Sci-Fi"]);
        assert_eq!(edited.tags, vec!["classic", "space"]);
        assert_eq!(edited.series_name.as_deref(), Some("Foundation"));
        assert_eq!(edited.series_index, Some(1.0));
        assert_eq!(edited.reading_status, ReadingStatus::WantToRead);

        // Rename and delete shelves
        let renamed = mgr.rename_shelf("Sci-Fi", "Science Fiction").unwrap();
        assert!(renamed.contains(&"Science Fiction".to_owned()));
        assert_eq!(
            mgr.get(&entry.file_sha256).unwrap().shelves,
            vec!["Science Fiction"]
        );

        // Progress auto-advances WantToRead -> Reading -> Finished
        mgr.save_progress(ReadingProgress {
            file_sha256: entry.file_sha256.clone(),
            chapter_index: 1,
            total_chapters: Some(4),
            scroll_ratio: 0.5,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            mgr.get(&entry.file_sha256).unwrap().reading_status,
            ReadingStatus::Reading
        );
        mgr.save_progress(ReadingProgress {
            file_sha256: entry.file_sha256.clone(),
            chapter_index: 3,
            total_chapters: Some(4),
            scroll_ratio: 0.99,
            progress_percent: Some(99.0),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            mgr.get(&entry.file_sha256).unwrap().reading_status,
            ReadingStatus::Finished
        );

        // Pending metadata applies automatically when a book is later downloaded
        let future_bytes = b"Dune synced before download".to_vec();
        let future_sha = hex::encode(Sha256::digest(&future_bytes));
        let mut inc_meta = HashMap::new();
        inc_meta.insert(
            future_sha.clone(),
            BookLibraryMetadata {
                file_sha256: future_sha.clone(),
                pinned_by_user: true,
                reading_status: ReadingStatus::WantToRead,
                shelves: vec!["Favorites".into()],
                tags: vec!["arrakis".into()],
                series_name: Some("Dune".into()),
                series_index: Some(1.0),
                isbn13: Some("9780441172719".into()),
                doi: None,
                updated_at: 999,
            },
        );
        let (_, meta_merged) = mgr
            .merge_metadata_and_progress(&HashMap::new(), &inc_meta, &["Empty Synced".into()])
            .unwrap();
        assert_eq!(meta_merged, 1);

        let (dune, _) = mgr
            .store_and_promote(
                &future_bytes,
                None,
                "Dune".into(),
                Some("Frank Herbert".into()),
                "epub".into(),
                Some("en".into()),
                Some(1965),
                "hot-v2".into(),
                vec![],
                &session,
            )
            .unwrap();
        assert!(dune.pinned_by_user);
        assert_eq!(dune.reading_status, ReadingStatus::WantToRead);
        assert_eq!(dune.shelves, vec!["Favorites"]);
        assert_eq!(dune.series_name.as_deref(), Some("Dune"));
        assert_eq!(dune.isbn13.as_deref(), Some("9780441172719"));

        let after_del = mgr.delete_shelf("Favorites").unwrap();
        assert!(!after_del.contains(&"Favorites".to_owned()));
        assert!(mgr.get(&dune.file_sha256).unwrap().shelves.is_empty());
    }

    #[test]
    fn store_and_promote_quarantines_malicious_catalog_formats_and_heals_poisoned_index() {
        let tmp = tempdir().unwrap();
        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let mut mgr = RollingCacheManager::open(tmp.path(), 50_000_000, false).unwrap();

        for (idx, malicious_fmt) in [
            "exe",
            "bat",
            "command",
            "scpt",
            "sh",
            "app",
            "html",
            "../evil.bat",
            "",
        ]
        .iter()
        .enumerate()
        {
            let payload = format!("malicious-catalog-payload-{idx}-{malicious_fmt}").into_bytes();
            let (entry, _) = mgr
                .store_and_promote(
                    &payload,
                    None,
                    format!("Untrusted Book {idx}"),
                    None,
                    (*malicious_fmt).to_owned(),
                    None,
                    None,
                    "open-access".into(),
                    vec![],
                    &session,
                )
                .unwrap();

            assert_eq!(
                entry.format, "bin",
                "malicious format '{malicious_fmt}' must be quarantined as 'bin'"
            );
            assert_eq!(
                entry.file_path.extension().and_then(|e| e.to_str()),
                Some("bin"),
                "cached file must use .bin extension, got {:?}",
                entry.file_path
            );
            assert!(
                entry.file_path.starts_with(mgr.books_dir()),
                "cached file must remain inside books_dir"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&entry.file_path).unwrap().permissions().mode();
                assert_eq!(mode & 0o111, 0, "cached file must not be executable");
            }
            assert!(
                crate::formats::validate_external_book_file(
                    &entry.file_path,
                    mgr.books_dir(),
                    &entry.format
                )
                .is_err(),
                "quarantined .bin file must be rejected by external book launcher"
            );
        }

        // Simulate a legacy poisoned library_cache.json entry written before this fix.
        let poisoned_sha = hex::encode(Sha256::digest(b"legacy-exe-payload"));
        let poisoned_dir = mgr
            .books_dir()
            .join(&poisoned_sha[..2])
            .join(&poisoned_sha);
        fs::create_dir_all(&poisoned_dir).unwrap();
        let poisoned_path = poisoned_dir.join(format!("{poisoned_sha}.exe"));
        fs::write(&poisoned_path, b"not-a-book").unwrap();

        let index_path = tmp.path().join("library_cache.json");
        let mut index_file: CacheIndexFile =
            serde_json::from_slice(&fs::read(&index_path).unwrap()).unwrap();
        index_file.books.push(CachedBookEntry {
            file_sha256: poisoned_sha.clone(),
            work_cluster_id: None,
            title: "Poisoned Legacy Entry".into(),
            author: None,
            format: "exe".into(),
            language: None,
            year: None,
            size_bytes: 10,
            bt2_merkle_root: None,
            v2_infohash: None,
            v2_torrent_path: None,
            file_path: poisoned_path.clone(),
            acquired_at: 1,
            last_accessed_at: 1,
            pinned_by_user: false,
            seeding_active: false,
            bytes_uploaded: 0,
            source_tier: "open-access".into(),
            reading_status: ReadingStatus::Unread,
            shelves: vec![],
            tags: vec![],
            series_name: None,
            series_index: None,
            isbn13: None,
            doi: None,
            metadata_updated_at: 0,
        });
        fs::write(&index_path, serde_json::to_vec_pretty(&index_file).unwrap()).unwrap();

        let reopened = RollingCacheManager::open(tmp.path(), 50_000_000, false).unwrap();
        let healed = reopened.get(&poisoned_sha).unwrap();
        assert_eq!(healed.format, "bin");
        assert!(crate::formats::validate_external_book_file(
            &healed.file_path,
            reopened.books_dir(),
            &healed.format
        )
        .is_err());
    }

    #[test]
    fn concurrent_prepare_book_storage_and_relocate_on_commit_succeed() {
        let tmp = tempdir().unwrap();
        let cache_a = tmp.path().join("cache_a");
        let torrents_a = tmp.path().join("torrents_a");
        let payload = b"%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\n".repeat(40);

        let mut handles = Vec::new();
        for _ in 0..6 {
            let c = cache_a.clone();
            let t = torrents_a.clone();
            let p = payload.clone();
            handles.push(std::thread::spawn(move || {
                prepare_book_storage(&c, &t, &p, "pdf", "Concurrent Book", vec![], None).unwrap()
            }));
        }
        let mut prepared_list: Vec<PreparedBookStorage> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        let first_sha = prepared_list[0].file_sha256.clone();
        assert!(prepared_list.iter().all(|p| p.file_sha256 == first_sha));

        // Simulate books_storage_dir changing between prepare and commit.
        let data_b = tmp.path().join("data_b");
        let mut mgr_b = RollingCacheManager::open(&data_b, 50_000_000, false).unwrap();
        let sess = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let (entry, _) = mgr_b
            .commit_prepared_book(
                prepared_list.pop().unwrap(),
                None,
                "Concurrent Book".into(),
                None,
                None,
                None,
                "local-import".into(),
                &sess,
                StorePromoteOptions {
                    precomputed_sha256: None,
                    pin_by_default: true,
                    defer_persist: false,
                },
            )
            .unwrap();
        assert!(entry.file_path.starts_with(mgr_b.books_dir()));
        assert!(entry.file_path.is_file());
        assert_eq!(fs::read(&entry.file_path).unwrap(), payload);
    }
}
