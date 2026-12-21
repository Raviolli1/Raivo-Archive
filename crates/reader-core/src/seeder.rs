//! Rolling 10 GiB local cache, Hot-tier BitTorrent v2 background seeder, and reading progress store.
//!
//! Enforces a gentle default budget (`10 GiB`, configurable) by evicting the least-recently-used
//! unpinned books automatically while protecting user-pinned favorites, and promotes acquired
//! books into BitTorrent v2 (`BEP 52`) Hot swarms under the user's gentle upload rate cap.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use archive_schema::Bep52Hasher;
use libtorrent_bridge::{create_torrent, LibtorrentSession};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::error::ReaderCoreError;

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

/// Manages local downloaded books, rolling LRU eviction within `budget_bytes`,
/// automatic Hot-tier BitTorrent v2 promotion/seeding, and per-book reading bookmarks.
pub struct RollingCacheManager {
    cache_dir: PathBuf,
    torrents_dir: PathBuf,
    index_path: PathBuf,
    progress_path: PathBuf,
    books: HashMap<String, CachedBookEntry>,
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
        if index_path.exists() {
            let parsed: CacheIndexFile = serde_json::from_slice(&fs::read(&index_path)?)?;
            for mut b in parsed.books {
                if b.file_path.exists() {
                    b.seeding_active = false;
                    books.insert(b.file_sha256.to_ascii_lowercase(), b);
                }
            }
        }

        let progress = if progress_path.exists() {
            let parsed: ProgressIndexFile = serde_json::from_slice(&fs::read(&progress_path)?)?;
            parsed.progress
        } else {
            HashMap::new()
        };

        Ok(Self {
            cache_dir,
            torrents_dir,
            index_path,
            progress_path,
            books,
            progress,
            seed_handles: HashMap::new(),
            budget_bytes,
            seeding_enabled,
        })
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
                let target_dir = self.cache_dir.join(&sha[..2]).join(&sha);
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
        let mut sha = Sha256::new();
        sha.update(bytes);
        let file_sha256 = hex::encode(sha.finalize());

        let mut bep52 = Bep52Hasher::new();
        bep52.update(bytes);
        let bt2_merkle_root = bep52.finalize().map(hex::encode);

        let clean_ext = format
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        let ext = if clean_ext.is_empty() {
            "bin".to_owned()
        } else {
            clean_ext
        };

        let book_dir = self.cache_dir.join(&file_sha256[..2]).join(&file_sha256);
        fs::create_dir_all(&book_dir)?;
        let file_path = book_dir.join(format!("{file_sha256}.{ext}"));
        let tmp_path = book_dir.join(format!("{file_sha256}.{ext}.tmp"));
        fs::write(&tmp_path, bytes)?;
        fs::rename(&tmp_path, &file_path)?;

        // Promote to standalone BitTorrent v2 (BEP 52) torrent for Hot-tier background seeding
        let mut v2_infohash = None;
        let mut v2_torrent_path = None;
        let mut seeding_active = false;
        if !bytes.is_empty() {
            let piece_size = choose_piece_size(bytes.len() as u64);
            match create_torrent(&file_path, piece_size, true, web_seeds, &title) {
                Ok(created) => {
                    let tp = self.torrents_dir.join(format!("{file_sha256}.torrent"));
                    fs::write(&tp, &created.torrent_bytes)?;
                    v2_infohash = Some(created.v2_infohash);
                    v2_torrent_path = Some(tp);
                    if self.seeding_enabled {
                        if let Some(prev_hid) = self.seed_handles.remove(&file_sha256) {
                            let _ = session.remove_torrent(prev_hid, false);
                        }
                        if let Ok(hid) =
                            session.add_torrent_bytes(&created.torrent_bytes, &book_dir, true, false, false)
                        {
                            self.seed_handles.insert(file_sha256.clone(), hid);
                            seeding_active = true;
                        }
                    }
                }
                Err(err) => {
                    warn!(%err, "failed to create BitTorrent v2 promotion torrent");
                }
            }
        }

        let now = now_unix_secs();
        let prev_pinned = self
            .books
            .get(&file_sha256)
            .map(|b| b.pinned_by_user)
            .unwrap_or(false);
        let entry = CachedBookEntry {
            file_sha256: file_sha256.clone(),
            work_cluster_id,
            title,
            author,
            format: ext,
            language,
            year,
            size_bytes: bytes.len() as u64,
            bt2_merkle_root,
            v2_infohash,
            v2_torrent_path,
            file_path,
            acquired_at: now,
            last_accessed_at: now,
            pinned_by_user: prev_pinned,
            seeding_active,
            bytes_uploaded: 0,
            source_tier,
        };
        self.books.insert(file_sha256.clone(), entry.clone());

        let evicted = self.enforce_rolling_budget(session)?;
        self.save_index()?;
        Ok((entry, evicted))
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
        let cloned = entry.clone();
        self.save_index()?;
        Ok(cloned)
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
        let file = ProgressIndexFile {
            schema_version: 1,
            progress: self.progress.clone(),
        };
        let tmp = self.progress_path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        fs::rename(&tmp, &self.progress_path)?;
        Ok(p)
    }

    pub fn get_progress(&self, file_sha256: &str) -> Option<ReadingProgress> {
        self.progress.get(&file_sha256.to_ascii_lowercase()).cloned()
    }

    pub fn list_progress(&self) -> HashMap<String, ReadingProgress> {
        self.progress.clone()
    }

    fn refresh_upload_stats(&mut self, session: &LibtorrentSession) {
        for (sha, &hid) in &self.seed_handles {
            if let (Some(book), Ok(st)) = (self.books.get_mut(sha), session.status(hid)) {
                book.bytes_uploaded = st.total_payload_upload;
                book.seeding_active = st.is_seeding;
            }
        }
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
        };
        let tmp = self.index_path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        fs::rename(&tmp, &self.index_path)?;
        Ok(())
    }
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
}
