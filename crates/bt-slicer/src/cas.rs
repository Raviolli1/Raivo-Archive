//! Immutable Content-Addressed Store (CAS) for verified books/papers and their
//! promoted standalone BitTorrent v2 (`BEP 52`) `.torrent` files.
//!
//! Layout on disk:
//! - `<root>/sha256/<ab>/<cd>/<64-hex-sha256>` — verified uncompressed payload
//! - `<root>/torrents/<64-hex-bt2-root>.torrent` — standalone v2 `.torrent`
//! - `<root>/hot_catalog.jsonl` — append-only log of promoted Hot Tier items

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use archive_schema::MultiHasher;
use serde::{Deserialize, Serialize};
use thiserror::Error;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum CasError {
    #[error("I/O error in content-addressed store: {0}")]
    Io(#[from] io::Error),
    #[error("JSON error reading/writing hot catalog: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid hex digest '{0}': expected {1} lowercase hex characters")]
    InvalidDigest(String, usize),
    #[error("SHA-256 verification failed: expected {expected}, got {actual}")]
    Sha256Mismatch { expected: String, actual: String },
    #[error("MD5 verification failed: expected {expected}, got {actual}")]
    Md5Mismatch { expected: String, actual: String },
}

/// Metadata for a verified payload stored inside [`CasStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredFile {
    pub file_sha256: String,
    pub file_md5: String,
    pub bt2_merkle_root: Option<String>,
    pub byte_len: u64,
    pub path: PathBuf,
}

/// Append-only record persisted in `hot_catalog.jsonl` whenever a file is
/// promoted to the Hot Tier standalone BitTorrent v2 swarm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotSwarmEntry {
    pub file_sha256: String,
    pub file_md5: String,
    pub bt2_merkle_root: String,
    pub v2_infohash: String,
    pub byte_len: u64,
    pub torrent_path: PathBuf,
    pub payload_path: PathBuf,
}

/// Thread-safe, crash-consistent Content-Addressed Store.
#[derive(Debug, Clone)]
pub struct CasStore {
    root: PathBuf,
}

impl CasStore {
    /// Opens or initializes a CAS directory tree at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CasError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("sha256"))?;
        fs::create_dir_all(root.join("torrents"))?;
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Computes canonical sharded path `<root>/sha256/<ab>/<cd>/<sha256>`.
    pub fn sha256_path(&self, sha256_hex: &str) -> Result<PathBuf, CasError> {
        let norm = sha256_hex.to_ascii_lowercase();
        if norm.len() != 64 || !norm.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CasError::InvalidDigest(norm, 64));
        }
        Ok(self
            .root
            .join("sha256")
            .join(&norm[0..2])
            .join(&norm[2..4])
            .join(&norm))
    }

    /// Computes canonical path `<root>/torrents/<bt2_root>.torrent`.
    pub fn v2_torrent_path(&self, bt2_root_hex: &str) -> Result<PathBuf, CasError> {
        let norm = bt2_root_hex.to_ascii_lowercase();
        if norm.len() != 64 || !norm.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CasError::InvalidDigest(norm, 64));
        }
        Ok(self.root.join("torrents").join(format!("{norm}.torrent")))
    }

    /// Returns the on-disk payload path if `sha256_hex` is already present in the CAS.
    pub fn get_by_sha256(&self, sha256_hex: &str) -> Result<Option<PathBuf>, CasError> {
        let path = self.sha256_path(sha256_hex)?;
        if path.is_file() {
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }

    /// Verifies and atomically writes `bytes` into the CAS, computing SHA-256,
    /// MD5, and `BEP 52` Merkle root in a single pass.
    pub fn put_bytes(
        &self,
        bytes: &[u8],
        expected_sha256: Option<&str>,
        expected_md5: Option<&str>,
    ) -> Result<StoredFile, CasError> {
        let mut hasher = MultiHasher::new();
        hasher.update(bytes);
        let digests = hasher.finalize();

        let sha256_hex = digests.sha256_hex();
        let md5_hex = digests.md5_hex();
        let bt2_hex = digests.bt2_merkle_root_hex();

        if let Some(exp) = expected_sha256 {
            if !exp.eq_ignore_ascii_case(&sha256_hex) {
                return Err(CasError::Sha256Mismatch {
                    expected: exp.to_ascii_lowercase(),
                    actual: sha256_hex,
                });
            }
        }
        if let Some(exp) = expected_md5 {
            if !exp.eq_ignore_ascii_case(&md5_hex) {
                return Err(CasError::Md5Mismatch {
                    expected: exp.to_ascii_lowercase(),
                    actual: md5_hex,
                });
            }
        }

        let target = self.sha256_path(&sha256_hex)?;
        if !target.is_file() {
            self.atomic_write(&target, bytes)?;
        }

        Ok(StoredFile {
            file_sha256: sha256_hex,
            file_md5: md5_hex,
            bt2_merkle_root: bt2_hex,
            byte_len: digests.byte_len,
            path: target,
        })
    }

    /// Atomically persists a standalone BitTorrent v2 `.torrent` file keyed by its
    /// 64-char hex `BEP 52` Merkle root.
    pub fn put_v2_torrent(
        &self,
        bt2_root_hex: &str,
        torrent_bytes: &[u8],
    ) -> Result<PathBuf, CasError> {
        let target = self.v2_torrent_path(bt2_root_hex)?;
        self.atomic_write(&target, torrent_bytes)?;
        Ok(target)
    }

    pub fn get_v2_torrent(&self, bt2_root_hex: &str) -> Result<Option<Vec<u8>>, CasError> {
        let path = self.v2_torrent_path(bt2_root_hex)?;
        if path.is_file() {
            Ok(Some(fs::read(path)?))
        } else {
            Ok(None)
        }
    }

    /// Appends a promoted Hot Tier entry to `hot_catalog.jsonl`.
    pub fn record_hot_entry(&self, entry: &HotSwarmEntry) -> Result<(), CasError> {
        let catalog_path = self.root.join("hot_catalog.jsonl");
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(catalog_path)?;
        serde_json::to_writer(&mut f, entry)?;
        f.write_all(b"\n")?;
        f.flush()?;
        Ok(())
    }

    /// Reads all persisted Hot Tier entries so a restarted node can resume seeding.
    pub fn list_hot_entries(&self) -> Result<Vec<HotSwarmEntry>, CasError> {
        let catalog_path = self.root.join("hot_catalog.jsonl");
        if !catalog_path.is_file() {
            return Ok(Vec::new());
        }
        let file = File::open(catalog_path)?;
        let reader = BufReader::new(file);
        let mut out = Vec::new();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            out.push(serde_json::from_str(&line)?);
        }
        Ok(out)
    }

    fn atomic_write(&self, target: &Path, data: &[u8]) -> Result<(), CasError> {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self
            .root
            .join("tmp")
            .join(format!("write_{}_{}.tmp", std::process::id(), seq));
        {
            let mut f = File::create(&tmp_path)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        fs::rename(&tmp_path, target)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn cas_atomic_put_verify_and_hot_catalog_roundtrip() {
        let dir = tempdir().unwrap();
        let cas = CasStore::open(dir.path()).unwrap();

        let payload = b"Public domain monograph bytes";
        let stored = cas.put_bytes(payload, None, None).unwrap();
        assert_eq!(stored.byte_len, payload.len() as u64);
        assert_eq!(cas.get_by_sha256(&stored.file_sha256).unwrap(), Some(stored.path.clone()));
        assert_eq!(fs::read(&stored.path).unwrap(), payload);

        // Wrong expected SHA-256 is rejected before writing
        let err = cas.put_bytes(payload, Some(&"0".repeat(64)), None);
        assert!(matches!(err, Err(CasError::Sha256Mismatch { .. })));

        let bt2 = stored.bt2_merkle_root.clone().unwrap();
        let tpath = cas.put_v2_torrent(&bt2, b"d4:infod1:ai1eee").unwrap();
        let entry = HotSwarmEntry {
            file_sha256: stored.file_sha256.clone(),
            file_md5: stored.file_md5.clone(),
            bt2_merkle_root: bt2.clone(),
            v2_infohash: "a".repeat(64),
            byte_len: stored.byte_len,
            torrent_path: tpath,
            payload_path: stored.path,
        };
        cas.record_hot_entry(&entry).unwrap();
        let loaded = cas.list_hot_entries().unwrap();
        assert_eq!(loaded, vec![entry]);
    }
}
