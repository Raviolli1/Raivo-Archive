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
use crate::manifest::{
    is_valid_sha256_hex, try_chunk_disk_path, ChunkedFileEntry, ShardIndexManifest,
};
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
        if !is_valid_sha256_hex(chunk_sha256) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing invalid index chunk SHA-256 digest '{chunk_sha256}' (expected 64 hex chars)"
                ),
            ));
        }
        let digest_lower = chunk_sha256.to_ascii_lowercase();

        self.telemetry
            .chunks_requested
            .fetch_add(1, Ordering::Relaxed);

        // 1. In-memory LRU cache check.
        {
            let mut lru = self
                .mem_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(hit) = lru.get(&digest_lower) {
                self.telemetry
                    .mem_cache_hits
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(Arc::clone(hit));
            }
        }

        // 2. Persistent on-disk cache check (always verified against SHA-256 and strictly
        //    contained inside `disk_cache_dir` with zero symlink traversal!).
        if let Some(ref cache_dir) = self.disk_cache_dir {
            let cached_path = try_chunk_disk_path(cache_dir, &digest_lower)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            if let Ok(meta) = fs::symlink_metadata(&cached_path) {
                if !meta.file_type().is_symlink() && meta.file_type().is_file() {
                    if let (Ok(canon_root), Ok(canon_cached)) =
                        (fs::canonicalize(cache_dir), fs::canonicalize(&cached_path))
                    {
                        if canon_cached.starts_with(&canon_root) {
                            if let Ok(bytes) = fs::read(&canon_cached) {
                                if verify_sha256(&bytes, &digest_lower) {
                                    self.telemetry
                                        .disk_cache_hits
                                        .fetch_add(1, Ordering::Relaxed);
                                    let arc = Arc::new(bytes);
                                    self.mem_cache
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                                        .put(digest_lower, Arc::clone(&arc));
                                    return Ok(arc);
                                }
                                // Corrupt cached file strictly inside `cache_dir` -> remove and refetch cleanly.
                                let _ = fs::remove_file(&canon_cached);
                            }
                        }
                    }
                }
            }
        }

        // 3. Fetch over configured ChunkFetcher (Local / HTTP / Live Libtorrent P2P).
        let bytes = self.fetcher.fetch_chunk(&digest_lower).map_err(|e| {
            io::Error::other(format!("failed fetching index chunk {digest_lower}: {e}"))
        })?;

        // 4. Cryptographic integrity check: untrusted peers/mirrors can NEVER poison search!
        if !verify_sha256(&bytes, &digest_lower) {
            let actual = hex::encode(Sha256::digest(&bytes));
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "index chunk SHA-256 mismatch: expected {digest_lower}, got {actual}"
                ),
            ));
        }

        self.telemetry
            .remote_fetches
            .fetch_add(1, Ordering::Relaxed);
        self.telemetry
            .remote_bytes_fetched
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);

        // Persist to disk cache atomically if configured (verifying canonical containment).
        if let Some(ref cache_dir) = self.disk_cache_dir {
            if let Ok(dest) = try_chunk_disk_path(cache_dir, &digest_lower) {
                if let Some(parent) = dest.parent() {
                    if fs::create_dir_all(parent).is_ok() {
                        if let (Ok(canon_root), Ok(canon_parent)) =
                            (fs::canonicalize(cache_dir), fs::canonicalize(parent))
                        {
                            if canon_parent.starts_with(&canon_root) {
                                let safe_dest = canon_parent.join(&digest_lower);
                                let is_symlink = fs::symlink_metadata(&safe_dest)
                                    .map(|m| m.file_type().is_symlink())
                                    .unwrap_or(false);
                                if !is_symlink {
                                    let tmp = canon_parent
                                        .join(format!("{digest_lower}.{}.tmp", std::process::id()));
                                    if fs::write(&tmp, &bytes).is_ok() {
                                        let _ = fs::rename(&tmp, &safe_dest);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let arc = Arc::new(bytes);
        self.mem_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .put(digest_lower, Arc::clone(&arc));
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
    if !is_valid_sha256_hex(expected_hex) {
        return false;
    }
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
        usize::try_from(self.entry.size).unwrap_or(usize::MAX)
    }
}

impl FileHandle for ChunkedFileHandle {
    fn read_bytes(&self, byte_range: Range<usize>) -> io::Result<OwnedBytes> {
        let file_len = usize::try_from(self.entry.size).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("virtual file size {} overflows usize", self.entry.size),
            )
        })?;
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
        if self.chunk_size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid chunk_size 0 in shard manifest",
            ));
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
            let chunk_global_start = chunk_idx.checked_mul(self.chunk_size).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("chunk offset overflow for chunk index {chunk_idx}"),
                )
            })?;
            let slice_start = byte_range.start.saturating_sub(chunk_global_start);
            let expected_end = byte_range
                .end
                .checked_sub(chunk_global_start)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("chunk range underflow for chunk index {chunk_idx}"),
                    )
                })?
                .min(self.chunk_size);
            if chunk_bytes.len() < expected_end || slice_start > expected_end {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "chunk {chunk_idx} ({digest}) is shorter ({} bytes) than required range {slice_start}..{expected_end}",
                        chunk_bytes.len()
                    ),
                ));
            }
            out.extend_from_slice(&chunk_bytes[slice_start..expected_end]);
        }
        if out.len() != byte_range.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "short read assembling virtual range {:?}: got {} bytes, expected {}",
                    byte_range,
                    out.len(),
                    byte_range.len()
                ),
            ));
        }

        Ok(OwnedBytes::new(out))
    }
}

impl Directory for ChunkedVfsDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        if self.inner.manifest.chunk_size == 0 {
            return Err(OpenReadError::IoError {
                io_error: Arc::new(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "manifest chunk_size must be > 0",
                )),
                filepath: path.to_path_buf(),
            });
        }
        let key = VfsInner::normalize_key(path);
        let entry = self
            .inner
            .manifest
            .files
            .get(&key)
            .cloned()
            .ok_or_else(|| OpenReadError::FileDoesNotExist(path.to_path_buf()))?;
        if usize::try_from(entry.size).is_err() {
            return Err(OpenReadError::IoError {
                io_error: Arc::new(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("virtual file size {} overflows usize", entry.size),
                )),
                filepath: path.to_path_buf(),
            });
        }
        let chunk_size = usize::try_from(self.inner.manifest.chunk_size).map_err(|_| {
            OpenReadError::IoError {
                io_error: Arc::new(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "manifest chunk_size overflows usize",
                )),
                filepath: path.to_path_buf(),
            }
        })?;
        Ok(Arc::new(ChunkedFileHandle {
            inner: Arc::clone(&self.inner),
            entry,
            chunk_size,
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use super::*;
    use crate::fetcher::{FetchError, HttpChunkFetcher, LocalChunkFetcher};
    use crate::manifest::{DEFAULT_CHUNK_SIZE, SHARD_MANIFEST_VERSION};

    #[derive(Debug)]
    struct FailingFetcher;

    impl ChunkFetcher for FailingFetcher {
        fn fetch_chunk(&self, chunk_sha256: &str) -> Result<Vec<u8>, FetchError> {
            Err(FetchError::NotFound(chunk_sha256.to_owned()))
        }
    }

    #[test]
    fn traversal_chunk_digest_cannot_delete_host_file_outside_disk_cache() {
        let base = std::env::temp_dir().join(format!(
            "raivo-vfs-traversal-del-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("a").join("b").join("cache");
        fs::create_dir_all(&cache_dir).unwrap();

        let victim = base.join("victim.txt");
        fs::write(&victim, b"precious-host-data-must-survive").unwrap();

        // Construct an UNVALIDATED malicious manifest directly in memory (bypassing from_file)
        // targeting `victim.txt` via `../../../../../../victim.txt`.
        let mut files = BTreeMap::new();
        files.insert(
            "meta.json".to_owned(),
            ChunkedFileEntry {
                size: 16,
                file_sha256: "a".repeat(64),
                chunks: vec!["../../../../../../victim.txt".to_owned()],
            },
        );
        let malicious_manifest = ShardIndexManifest {
            schema_version: SHARD_MANIFEST_VERSION,
            shard_id: "evil".to_owned(),
            is_delta: false,
            base_shard_id: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
            document_count: 1,
            total_index_bytes: 16,
            unique_chunks: 1,
            files,
            tombstones: Vec::new(),
            chunks_v2_infohash: None,
            chunks_v1_infohash: None,
        };

        let vfs = ChunkedVfsDirectory::new(
            malicious_manifest,
            Arc::new(FailingFetcher),
            16,
            Some(cache_dir.clone()),
        );
        let res = vfs.atomic_read(Path::new("meta.json"));
        assert!(res.is_err(), "traversal chunk digest must fail cleanly");
        assert!(
            victim.is_file(),
            "host file outside disk_cache_dir MUST NOT be deleted!"
        );
        assert_eq!(fs::read(&victim).unwrap(), b"precious-host-data-must-survive");

        // LocalChunkFetcher and HttpChunkFetcher must also refuse traversal digests cleanly.
        let local_fetcher = LocalChunkFetcher::new(&cache_dir);
        assert!(matches!(
            local_fetcher.fetch_chunk("../../../../../../victim.txt"),
            Err(FetchError::InvalidChunkDigest(_))
        ));
        let http_fetcher = HttpChunkFetcher::new("https://example.invalid/catalog", Duration::from_secs(1)).unwrap();
        assert!(matches!(
            http_fetcher.fetch_chunk("../../../../../../victim.txt"),
            Err(FetchError::InvalidChunkDigest(_))
        ));

        // Even with a valid 64-hex digest, a symlink inside disk_cache_dir pointing to `victim`
        // MUST NOT delete `victim` when hash verification fails.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let valid_hex = "c".repeat(64);
            let link_path = try_chunk_disk_path(&cache_dir, &valid_hex).unwrap();
            fs::create_dir_all(link_path.parent().unwrap()).unwrap();
            symlink(&victim, &link_path).unwrap();

            let mut files2 = BTreeMap::new();
            files2.insert(
                "meta.json".to_owned(),
                ChunkedFileEntry {
                    size: 16,
                    file_sha256: "a".repeat(64),
                    chunks: vec![valid_hex.clone()],
                },
            );
            let m2 = ShardIndexManifest {
                schema_version: SHARD_MANIFEST_VERSION,
                shard_id: "symlink-test".to_owned(),
                is_delta: false,
                base_shard_id: None,
                chunk_size: DEFAULT_CHUNK_SIZE,
                document_count: 1,
                total_index_bytes: 16,
                unique_chunks: 1,
                files: files2,
                tombstones: Vec::new(),
                chunks_v2_infohash: None,
                chunks_v1_infohash: None,
            };
            let vfs2 = ChunkedVfsDirectory::new(m2, Arc::new(FailingFetcher), 16, Some(cache_dir));
            assert!(vfs2.atomic_read(Path::new("meta.json")).is_err());
            assert!(
                victim.is_file(),
                "symlinked victim outside disk_cache_dir MUST NOT be deleted!"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn vfs_rejects_zero_chunk_size_and_short_chunks_cleanly() {
        #[derive(Debug)]
        struct ShortChunkFetcher(Vec<u8>);
        impl ChunkFetcher for ShortChunkFetcher {
            fn fetch_chunk(&self, _chunk_sha256: &str) -> Result<Vec<u8>, FetchError> {
                Ok(self.0.clone())
            }
        }

        let short_data = b"short".to_vec();
        let short_digest = hex::encode(Sha256::digest(&short_data));

        // 1. chunk_size == 0 must fail cleanly at get_file_handle without div-by-zero panic.
        let mut files = BTreeMap::new();
        files.insert(
            "meta.json".to_owned(),
            ChunkedFileEntry {
                size: 5,
                file_sha256: short_digest.clone(),
                chunks: vec![short_digest.clone()],
            },
        );
        let zero_manifest = ShardIndexManifest {
            schema_version: SHARD_MANIFEST_VERSION,
            shard_id: "zero".to_owned(),
            is_delta: false,
            base_shard_id: None,
            chunk_size: 0,
            document_count: 1,
            total_index_bytes: 5,
            unique_chunks: 1,
            files: files.clone(),
            tombstones: Vec::new(),
            chunks_v2_infohash: None,
            chunks_v1_infohash: None,
        };
        let vfs_zero = ChunkedVfsDirectory::new(
            zero_manifest,
            Arc::new(ShortChunkFetcher(short_data.clone())),
            16,
            None,
        );
        assert!(vfs_zero.get_file_handle(Path::new("meta.json")).is_err());

        // 2. Short chunk (5 bytes returned when 16 bytes requested) must return UnexpectedEof, not silent short read.
        let mut files_short = BTreeMap::new();
        files_short.insert(
            "meta.json".to_owned(),
            ChunkedFileEntry {
                size: 16,
                file_sha256: short_digest.clone(),
                chunks: vec![short_digest],
            },
        );
        let short_manifest = ShardIndexManifest {
            schema_version: SHARD_MANIFEST_VERSION,
            shard_id: "short".to_owned(),
            is_delta: false,
            base_shard_id: None,
            chunk_size: 16,
            document_count: 1,
            total_index_bytes: 16,
            unique_chunks: 1,
            files: files_short,
            tombstones: Vec::new(),
            chunks_v2_infohash: None,
            chunks_v1_infohash: None,
        };
        let vfs_short = ChunkedVfsDirectory::new(
            short_manifest,
            Arc::new(ShortChunkFetcher(short_data)),
            16,
            None,
        );
        let err = vfs_short.atomic_read(Path::new("meta.json")).unwrap_err();
        assert!(matches!(err, OpenReadError::IoError { .. }), "expected IoError, got {err:?}");
    }
}
