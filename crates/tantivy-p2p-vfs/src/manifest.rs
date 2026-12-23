//! Immutable manifest format describing a content-addressed `128 KiB` chunked
//! Tantivy index shard (either a base catalog shard or an incremental delta).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default fixed chunk size for content-addressed index shards (128 KiB).
pub const DEFAULT_CHUNK_SIZE: u32 = 128 * 1024;

/// Hard upper bound on `chunk_size` (`16 MiB`) matching `MAX_CHUNK_DOWNLOAD_BYTES`.
pub const MAX_CHUNK_SIZE: u32 = 16 * 1024 * 1024;

/// Current semantic schema version of `index_manifest.json`.
pub const SHARD_MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("I/O error reading/writing shard manifest: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error parsing shard manifest: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported shard manifest version {0} (expected {SHARD_MANIFEST_VERSION})")]
    UnsupportedVersion(u32),
    #[error("invalid chunk_size 0 in shard manifest")]
    ZeroChunkSize,
    #[error("chunk_size {0} exceeds maximum allowed {MAX_CHUNK_SIZE} bytes")]
    ChunkSizeTooLarge(u32),
    #[error("invalid shard_id '{0}' in shard manifest")]
    InvalidShardId(String),
    #[error("invalid virtual file path '{0}' in shard manifest")]
    InvalidVirtualPath(String),
    #[error("invalid chunk SHA-256 digest '{0}' (expected 64 ASCII hex chars)")]
    InvalidChunkDigest(String),
    #[error("invalid file SHA-256 digest '{digest}' for '{path}' (expected 64 ASCII hex chars)")]
    InvalidFileDigest { path: String, digest: String },
}

/// Returns `true` iff `s` is an exact 64-character ASCII hexadecimal SHA-256 digest.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` iff `id` is a safe single-segment shard identifier without path separators or
/// traversal sequences.
pub fn is_safe_shard_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && !id.starts_with('-')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_safe_virtual_file_path(path: &str) -> bool {
    if path.is_empty()
        || path.len() > 256
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains("..")
        || path.contains('\\')
        || path.bytes().any(|b| b == 0 || b.is_ascii_control())
    {
        return false;
    }
    !path
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

/// Content-addressed chunk list representing a single immutable Tantivy file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkedFileEntry {
    pub size: u64,
    pub file_sha256: String,
    /// Ordered 64-char lowercase hex SHA-256 digests of each `<= chunk_size` slice.
    pub chunks: Vec<String>,
}

/// Complete manifest for one immutable base or incremental delta Tantivy shard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardIndexManifest {
    pub schema_version: u32,
    pub shard_id: String,
    pub is_delta: bool,
    pub base_shard_id: Option<String>,
    pub chunk_size: u32,
    pub document_count: u64,
    pub total_index_bytes: u64,
    pub unique_chunks: u64,
    /// Virtual relative Tantivy filename -> ordered chunk digests.
    pub files: BTreeMap<String, ChunkedFileEntry>,
    /// `work_cluster_id` or `file_sha256` keys tombstoned/superseded by this delta shard.
    #[serde(default)]
    pub tombstones: Vec<String>,
    /// Optional BitTorrent v2 infohash of the `.torrent` packaging `chunks/`.
    #[serde(default)]
    pub chunks_v2_infohash: Option<String>,
    /// Optional BitTorrent v1 infohash (when hybrid `.torrent` is generated).
    #[serde(default)]
    pub chunks_v1_infohash: Option<String>,
}

impl ShardIndexManifest {
    pub fn from_file(path: &Path) -> Result<Self, ManifestError> {
        let raw = fs::read_to_string(path)?;
        let manifest: Self = serde_json::from_str(&raw)?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn write_to_file(&self, path: &Path) -> Result<(), ManifestError> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let encoded = serde_json::to_string_pretty(self)? + "\n";
        fs::write(path, encoded)?;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != SHARD_MANIFEST_VERSION {
            return Err(ManifestError::UnsupportedVersion(self.schema_version));
        }
        if self.chunk_size == 0 {
            return Err(ManifestError::ZeroChunkSize);
        }
        if self.chunk_size > MAX_CHUNK_SIZE {
            return Err(ManifestError::ChunkSizeTooLarge(self.chunk_size));
        }
        if !is_safe_shard_id(&self.shard_id) {
            return Err(ManifestError::InvalidShardId(self.shard_id.clone()));
        }
        if let Some(ref base_id) = self.base_shard_id {
            if !is_safe_shard_id(base_id) {
                return Err(ManifestError::InvalidShardId(base_id.clone()));
            }
        }
        for (vpath, entry) in &self.files {
            if !is_safe_virtual_file_path(vpath) {
                return Err(ManifestError::InvalidVirtualPath(vpath.clone()));
            }
            if !is_valid_sha256_hex(&entry.file_sha256) {
                return Err(ManifestError::InvalidFileDigest {
                    path: vpath.clone(),
                    digest: entry.file_sha256.clone(),
                });
            }
            for chunk_sha in &entry.chunks {
                if !is_valid_sha256_hex(chunk_sha) {
                    return Err(ManifestError::InvalidChunkDigest(chunk_sha.clone()));
                }
            }
        }
        Ok(())
    }
}

/// Validated canonical sharded relative path for a chunk digest: `chunks/<ab>/<cd>/<sha256>`.
///
/// Rejects any `chunk_sha256` that is not an exact 64-character ASCII hex digest so untrusted
/// manifests can never construct path-traversal segments (`../`, `\`, etc.).
pub fn try_chunk_rel_path(chunk_sha256: &str) -> Result<String, ManifestError> {
    if !is_valid_sha256_hex(chunk_sha256) {
        return Err(ManifestError::InvalidChunkDigest(chunk_sha256.to_owned()));
    }
    let lower = chunk_sha256.to_ascii_lowercase();
    Ok(format!("chunks/{}/{}/{}", &lower[0..2], &lower[2..4], lower))
}

/// Validated canonical on-disk path under `root` for a chunk digest.
pub fn try_chunk_disk_path(root: &Path, chunk_sha256: &str) -> Result<PathBuf, ManifestError> {
    Ok(root.join(try_chunk_rel_path(chunk_sha256)?))
}

/// Canonical sharded relative path for a verified 64-char hex chunk digest:
/// `chunks/<ab>/<cd>/<sha256>`.
///
/// Panics if `chunk_sha256` is not a valid 64-char ASCII hex digest; callers handling untrusted
/// input should use [`try_chunk_rel_path`].
pub fn chunk_rel_path(chunk_sha256: &str) -> String {
    try_chunk_rel_path(chunk_sha256)
        .expect("chunk_rel_path called with invalid (non-64-hex) SHA-256 digest")
}

/// Canonical on-disk path under `root` for a verified 64-char hex chunk digest.
///
/// Panics if `chunk_sha256` is not a valid 64-char ASCII hex digest; callers handling untrusted
/// input should use [`try_chunk_disk_path`].
pub fn chunk_disk_path(root: &Path, chunk_sha256: &str) -> PathBuf {
    try_chunk_disk_path(root, chunk_sha256)
        .expect("chunk_disk_path called with invalid (non-64-hex) SHA-256 digest")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_manifest() -> ShardIndexManifest {
        let mut files = BTreeMap::new();
        files.insert(
            "meta.json".to_owned(),
            ChunkedFileEntry {
                size: 16,
                file_sha256: "a".repeat(64),
                chunks: vec!["b".repeat(64)],
            },
        );
        ShardIndexManifest {
            schema_version: SHARD_MANIFEST_VERSION,
            shard_id: "base-v1".to_owned(),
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
        }
    }

    #[test]
    fn manifest_validate_rejects_traversal_digests_shard_ids_and_paths() {
        assert!(valid_manifest().validate().is_ok());

        for bad_digest in [
            "../../../../target",
            "../../../../etc/passwd",
            "..\\..\\victim.txt",
            "ab/cd/../../victim",
            "a".repeat(63).as_str(),
            "a".repeat(65).as_str(),
            &format!("{}g", "a".repeat(63)),
            "",
        ] {
            let mut m = valid_manifest();
            m.files.get_mut("meta.json").unwrap().chunks = vec![bad_digest.to_owned()];
            assert!(
                m.validate().is_err(),
                "must reject invalid chunk_sha256 '{bad_digest}'"
            );
            assert!(try_chunk_rel_path(bad_digest).is_err());
            assert!(try_chunk_disk_path(Path::new("/tmp/cache"), bad_digest).is_err());

            let mut m_file = valid_manifest();
            m_file.files.get_mut("meta.json").unwrap().file_sha256 = bad_digest.to_owned();
            assert!(
                m_file.validate().is_err(),
                "must reject invalid file_sha256 '{bad_digest}'"
            );
        }

        for bad_shard_id in ["..", "../escape", "a/b", r"a\b", ".hidden", "-flag", ""] {
            let mut m = valid_manifest();
            m.shard_id = bad_shard_id.to_owned();
            assert!(m.validate().is_err(), "must reject shard_id '{bad_shard_id}'");

            let mut m2 = valid_manifest();
            m2.base_shard_id = Some(bad_shard_id.to_owned());
            assert!(
                m2.validate().is_err(),
                "must reject base_shard_id '{bad_shard_id}'"
            );
        }

        for bad_vpath in ["../escape", "/abs/path", r"win\path", "a/../b", ""] {
            let mut m = valid_manifest();
            m.files.insert(
                bad_vpath.to_owned(),
                ChunkedFileEntry {
                    size: 1,
                    file_sha256: "a".repeat(64),
                    chunks: vec!["b".repeat(64)],
                },
            );
            assert!(m.validate().is_err(), "must reject virtual path '{bad_vpath}'");
        }

        let mut huge = valid_manifest();
        huge.chunk_size = MAX_CHUNK_SIZE + 1;
        assert!(huge.validate().is_err());
    }
}
