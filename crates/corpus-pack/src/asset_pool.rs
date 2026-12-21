//! Tier 2 Global Content-Addressed Asset Pool (`GlobalAssetPool`).
//!
//! Stores deduplicated book cover images, figures, SVG diagrams, and rare custom fonts
//! once by SHA-256 digest (`assets/<ab>/<sha256>.<ext>`) so 50 million books never repeat
//! publisher logos, common diagrams, or cover art across shards.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use canonical_ir::{AssetBlob, AssetKind, AssetRef, ExtractedAsset};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::CorpusPackError;

/// Aggregate deduplication telemetry for a [`GlobalAssetPool`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetPoolStats {
    pub unique_assets: u64,
    pub duplicate_hits: u64,
    pub unique_bytes: u64,
    pub dedup_bytes_saved: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AssetIndexEntry {
    pub meta: AssetRef,
    pub rel_path: String,
    pub ref_count: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AssetIndexManifest {
    pub schema_version: u32,
    pub stats: AssetPoolStats,
    pub entries: BTreeMap<String, AssetIndexEntry>,
}

/// Content-addressed Tier 2 media pool on disk backed by SHA-256 sharded paths.
pub struct GlobalAssetPool {
    root: PathBuf,
    manifest: AssetIndexManifest,
}

impl GlobalAssetPool {
    /// Opens an existing Tier 2 asset pool or initializes a new one at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CorpusPackError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("assets"))?;
        let manifest_path = root.join("asset_index.json");
        let manifest = if manifest_path.is_file() {
            let raw = fs::read(&manifest_path)?;
            serde_json::from_slice(&raw)?
        } else {
            AssetIndexManifest {
                schema_version: 1,
                stats: AssetPoolStats::default(),
                entries: BTreeMap::new(),
            }
        };
        Ok(Self { root, manifest })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn stats(&self) -> &AssetPoolStats {
        &self.manifest.stats
    }

    /// Inserts an [`ExtractedAsset`] into the content-addressed pool, deduplicating by SHA-256.
    /// Returns `Ok(true)` if newly stored, or `Ok(false)` if already present (dedup hit).
    pub fn put_asset(&mut self, asset: &ExtractedAsset) -> Result<bool, CorpusPackError> {
        if asset.bytes.is_empty() {
            return Ok(false);
        }
        let actual_sha = hex::encode(Sha256::digest(&asset.bytes));
        if !asset.meta.sha256.is_empty() && !actual_sha.eq_ignore_ascii_case(&asset.meta.sha256) {
            return Err(CorpusPackError::IntegrityMismatch {
                expected: asset.meta.sha256.clone(),
                actual: actual_sha,
            });
        }

        if let Some(existing) = self.manifest.entries.get_mut(&actual_sha) {
            existing.ref_count += 1;
            self.manifest.stats.duplicate_hits += 1;
            self.manifest.stats.dedup_bytes_saved += asset.bytes.len() as u64;
            return Ok(false);
        }

        let ext = ext_for_mime(&asset.meta.mime_type, asset.meta.kind);
        let shard = &actual_sha[0..2];
        let rel_path = format!("assets/{shard}/{actual_sha}.{ext}");
        let abs_path = self.root.join(&rel_path);
        if let Some(parent) = abs_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !abs_path.is_file() {
            let tmp_path = abs_path.with_extension(format!("{ext}.tmp"));
            fs::write(&tmp_path, &asset.bytes)?;
            fs::rename(&tmp_path, &abs_path)?;
        }

        let mut meta = asset.meta.clone();
        meta.sha256 = actual_sha.clone();
        meta.byte_len = asset.bytes.len() as u64;

        self.manifest.stats.unique_assets += 1;
        self.manifest.stats.unique_bytes += meta.byte_len;
        self.manifest.entries.insert(
            actual_sha,
            AssetIndexEntry {
                meta,
                rel_path,
                ref_count: 1,
            },
        );
        Ok(true)
    }

    /// Reads and SHA-256-verifies a single Tier 2 asset blob by digest.
    pub fn get_asset(&self, sha256: &str) -> Result<Option<AssetBlob>, CorpusPackError> {
        let key = sha256.to_ascii_lowercase();
        let Some(entry) = self.manifest.entries.get(&key) else {
            return Ok(None);
        };
        let path = self.root.join(&entry.rel_path);
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(&path)?;
        let actual = hex::encode(Sha256::digest(&bytes));
        if actual != key {
            return Err(CorpusPackError::IntegrityMismatch {
                expected: key,
                actual,
            });
        }
        Ok(Some(AssetBlob {
            mime_type: entry.meta.mime_type.clone(),
            bytes,
        }))
    }

    /// Loads all referenced Tier 2 assets for a list of [`AssetRef`]s into an in-memory map
    /// ready for on-the-fly HTML or EPUB 3 rendering.
    pub fn load_assets_for_refs(
        &self,
        refs: &[AssetRef],
    ) -> Result<HashMap<String, AssetBlob>, CorpusPackError> {
        let mut out = HashMap::new();
        for r in refs {
            if let Some(blob) = self.get_asset(&r.sha256)? {
                out.insert(r.sha256.clone(), blob);
            }
        }
        Ok(out)
    }

    /// Atomically persists `asset_index.json` to disk.
    pub fn flush(&self) -> Result<(), CorpusPackError> {
        let path = self.root.join("asset_index.json");
        let tmp = self.root.join("asset_index.json.tmp");
        let json = serde_json::to_vec_pretty(&self.manifest)?;
        fs::write(&tmp, json)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }
}

fn ext_for_mime(mime: &str, kind: AssetKind) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "image/jxl" => "jxl",
        "font/woff2" => "woff2",
        "font/woff" => "woff",
        "font/otf" => "otf",
        "font/ttf" => "ttf",
        _ => match kind {
            AssetKind::VectorDiagram => "svg",
            AssetKind::FontSubset => "ttf",
            _ => "bin",
        },
    }
}
