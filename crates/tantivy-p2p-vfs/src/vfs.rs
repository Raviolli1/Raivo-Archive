//! Read-only range-fetching [`tantivy::Directory`] implementation over
//! `128 KiB` content-addressed chunks with bounded in-memory LRU cache,
//! persistent disk cache, and cryptographic SHA-256 verification on every chunk.

use std::fmt;
use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use lru::LruCache;
use sha2::{Digest, Sha256};
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, Lock, OwnedBytes, WatchCallback, WatchHandle, WritePtr,
};
use tantivy::HasLen;

use crate::fetcher::ChunkFetcher;
use crate::manifest::{chunk_disk_path, ChunkedFileEntry, ShardIndexManifest};
use crate::schema::TelemetrySnapshot;

/// Atomic telemetry counters tracking cache efficiency and network bytes fetched.
#[derive(Debug, Default)]
pub struct VfsTelemetry {
    chunks_requested: AtomicU64,
    mem_cache_hits: AtomicU64,
    disk_cache_hits: AtomicU64,
    remote_fetches: AtomicU64,
    remote_bytes_fetched: AtomicU64,
    total_index_bytes: AtomicU64,
}

impl VfsTelemetry {
    pub fn new(total_index_bytes: u64) -> Self {
        Self {
            total_index_bytes: AtomicU64::new(total_index_bytes),
            ..Default::default()
        }
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            chunks_requested: self.chunks_requested.load(Ordering::Relaxed),
            mem_cache_hits: self.mem_cache_hits.load(Ordering::Relaxed),
            disk_cache_hits: self.disk_cache_hits.load(Ordering::Relaxed),
            remote_fetches: self.remote_fetches.load(Ordering::Relaxed),
            remote_bytes_fetched: self.remote_bytes_fetched.load(Ordering::Relaxed),
            total_index_bytes: self.total_index_bytes.load(Ordering::Relaxed),
        }
    }
}

struct VfsInner {
    manifest: ShardIndexManifest,
    fetcher: Arc<dyn ChunkFetcher>,
    mem_cache: Mutex<LruCache<String, Arc<Vec<u8>>>>,
    disk_cache_dir: Option<PathBuf>,
    telemetry: Arc<VfsTelemetry>,
}

impl fmt::Debug for VfsInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VfsInner")
            .field("shard_id", &self.manifest.shard_id)
            .field("files", &self.manifest.files.len())
            .field("disk_cache_dir", &self.disk_cache_dir)
            .finish()
    }
}

impl VfsInner {
    fn get_verified_chunk(&self, chunk_sha256: &str) -> io::Result<Arc<Vec<u8>>> {
        self.telemetry
            .chunks_requested
            .fetch_add(1, Ordering::Relaxed);

        // 1. In-memory LRU cache check.
        {
            let mut lru = self.mem_cache.lock().unwrap();
            if let Some(hit) = lru.get(chunk_sha256) {
                self.telemetry
                    .mem_cache_hits
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(Arc::clone(hit));
            }
        }

        // 2. Persistent on-disk cache check (always verified against SHA-256!).
        if let Some(ref cache_dir) = self.disk_cache_dir {
            let cached_path = chunk_disk_path(cache_dir, chunk_sha256);
            if cached_path.is_file() {
                if let Ok(bytes) = fs::read(&cached_path) {
                    if verify_sha256(&bytes, chunk_sha256) {
                        self.telemetry
                            .disk_cache_hits
                            .fetch_add(1, Ordering::Relaxed);
                        let arc = Arc::new(bytes);
                        self.mem_cache
                            .lock()
                            .unwrap()
                            .put(chunk_sha256.to_string(), Arc::clone(&arc));
                        return Ok(arc);
                    }
                    // Corrupt cached file on disk -> remove and refetch cleanly.
                    let _ = fs::remove_file(&cached_path);
                }
            }
        }

        // 3. Fetch over configured ChunkFetcher (Local / HTTP / Live Libtorrent P2P).
        let bytes = self.fetcher.fetch_chunk(chunk_sha256).map_err(|e| {
            io::Error::other(format!("failed fetching index chunk {chunk_sha256}: {e}"))
        })?;

        // 4. Cryptographic integrity check: untrusted peers/mirrors can NEVER poison search!
        if !verify_sha256(&bytes, chunk_sha256) {
            let actual = hex::encode(Sha256::digest(&bytes));
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "index chunk SHA-256 mismatch: expected {chunk_sha256}, got {actual}"
                ),
            ));
        }

        self.telemetry
            .remote_fetches
            .fetch_add(1, Ordering::Relaxed);
        self.telemetry
            .remote_bytes_fetched
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);

        // Persist to disk cache atomically if configured.
        if let Some(ref cache_dir) = self.disk_cache_dir {
            let dest = chunk_disk_path(cache_dir, chunk_sha256);
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let tmp = dest.with_extension("tmp");
            if fs::write(&tmp, &bytes).is_ok() {
                let _ = fs::rename(&tmp, &dest);
            }
        }

        let arc = Arc::new(bytes);
        self.mem_cache
            .lock()
            .unwrap()
            .put(chunk_sha256.to_string(), Arc::clone(&arc));
        Ok(arc)
    }

    fn normalize_key(path: &Path) -> String {
        path.to_string_lossy()
            .trim_start_matches("./")
            .trim_start_matches('/')
            .replace('\\', "/")
    }
}

fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let actual: [u8; 32] = Sha256::digest(bytes).into();
    hex::encode(actual).eq_ignore_ascii_case(expected_hex)
}

/// Content-addressed read-only [`tantivy::Directory`] implementation fetching
/// strictly the `128 KiB` chunks overlapping Tantivy's requested byte ranges.
#[derive(Clone, Debug)]
pub struct ChunkedVfsDirectory {
    inner: Arc<VfsInner>,
}

impl ChunkedVfsDirectory {
    /// Creates a new VFS directory backed by `fetcher`.
    /// - `mem_cache_chunks`: maximum chunks held in RAM (e.g. `256` chunks = 32 MiB).
    /// - `disk_cache_dir`: optional persistent disk cache directory.
    pub fn new(
        manifest: ShardIndexManifest,
        fetcher: Arc<dyn ChunkFetcher>,
        mem_cache_chunks: usize,
        disk_cache_dir: Option<PathBuf>,
    ) -> Self {
        let cap = NonZeroUsize::new(mem_cache_chunks.max(16)).unwrap();
        let telemetry = Arc::new(VfsTelemetry::new(manifest.total_index_bytes));
        Self {
            inner: Arc::new(VfsInner {
                manifest,
                fetcher,
                mem_cache: Mutex::new(LruCache::new(cap)),
                disk_cache_dir,
                telemetry,
            }),
        }
    }

    pub fn manifest(&self) -> &ShardIndexManifest {
        &self.inner.manifest
    }

    pub fn telemetry(&self) -> Arc<VfsTelemetry> {
        Arc::clone(&self.inner.telemetry)
    }
}

#[derive(Debug)]
struct ChunkedFileHandle {
    inner: Arc<VfsInner>,
    entry: ChunkedFileEntry,
    chunk_size: usize,
}

impl HasLen for ChunkedFileHandle {
    fn len(&self) -> usize {
        self.entry.size as usize
    }
}

impl FileHandle for ChunkedFileHandle {
    fn read_bytes(&self, byte_range: Range<usize>) -> io::Result<OwnedBytes> {
        let file_len = self.entry.size as usize;
        if byte_range.start > byte_range.end || byte_range.end > file_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "read_bytes range {:?} out of bounds for virtual file len {}",
                    byte_range, file_len
                ),
            ));
        }
        if byte_range.is_empty() {
            return Ok(OwnedBytes::empty());
        }

        let first_chunk = byte_range.start / self.chunk_size;
        let last_chunk = (byte_range.end - 1) / self.chunk_size;

        let mut out = Vec::with_capacity(byte_range.len());
        for chunk_idx in first_chunk..=last_chunk {
            let digest = self.entry.chunks.get(chunk_idx).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("missing chunk index {chunk_idx} in manifest"),
                )
            })?;
            let chunk_bytes = self.inner.get_verified_chunk(digest)?;
            let chunk_global_start = chunk_idx * self.chunk_size;
            let slice_start = byte_range.start.saturating_sub(chunk_global_start);
            let slice_end = (byte_range.end - chunk_global_start).min(chunk_bytes.len());
            out.extend_from_slice(&chunk_bytes[slice_start..slice_end]);
        }

        Ok(OwnedBytes::new(out))
    }
}

impl Directory for ChunkedVfsDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let key = VfsInner::normalize_key(path);
        let entry = self
            .inner
            .manifest
            .files
            .get(&key)
            .cloned()
            .ok_or_else(|| OpenReadError::FileDoesNotExist(path.to_path_buf()))?;
        Ok(Arc::new(ChunkedFileHandle {
            inner: Arc::clone(&self.inner),
            entry,
            chunk_size: self.inner.manifest.chunk_size as usize,
        }))
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        Err(DeleteError::IoError {
            io_error: Arc::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "ChunkedVfsDirectory is read-only",
            )),
            filepath: path.to_path_buf(),
        })
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        let key = VfsInner::normalize_key(path);
        Ok(self.inner.manifest.files.contains_key(&key))
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        Err(OpenWriteError::IoError {
            io_error: Arc::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "ChunkedVfsDirectory is read-only",
            )),
            filepath: path.to_path_buf(),
        })
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        let handle = self.get_file_handle(path)?;
        let len = handle.len();
        let bytes = handle
            .read_bytes(0..len)
            .map_err(|e| OpenReadError::IoError {
                io_error: Arc::new(e),
                filepath: path.to_path_buf(),
            })?;
        Ok(bytes.as_slice().to_vec())
    }

    fn atomic_write(&self, _path: &Path, _data: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "ChunkedVfsDirectory is read-only",
        ))
    }

    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }

    fn acquire_lock(&self, _lock: &Lock) -> Result<DirectoryLock, LockError> {
        // Content-addressed shards are strictly immutable (WORM), so no filesystem lock file is needed.
        Ok(DirectoryLock::from(Box::new(())))
    }

    fn watch(&self, _watch_callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        // Immutable content-addressed shards never mutate in place; updates arrive as new delta shards.
        Ok(WatchHandle::empty())
    }
}
