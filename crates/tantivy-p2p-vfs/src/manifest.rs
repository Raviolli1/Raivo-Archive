//! Immutable manifest format describing a content-addressed `128 KiB` chunked
//! Tantivy index shard (either a base catalog shard or an incremental delta).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default fixed chunk size for content-addressed index shards (128 KiB).
pub const DEFAULT_CHUNK_SIZE: u32 = 128 * 1024;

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
        Ok(())
    }
}

/// Canonical sharded relative path for a chunk digest: `chunks/<ab>/<cd>/<sha256>`.
pub fn chunk_rel_path(chunk_sha256: &str) -> String {
    let lower = chunk_sha256.to_ascii_lowercase();
    if lower.len() >= 4 {
        format!("chunks/{}/{}/{}", &lower[0..2], &lower[2..4], lower)
    } else {
        format!("chunks/{lower}")
    }
}

/// Canonical on-disk path under `root` for a chunk digest.
pub fn chunk_disk_path(root: &Path, chunk_sha256: &str) -> PathBuf {
    root.join(chunk_rel_path(chunk_sha256))
}
