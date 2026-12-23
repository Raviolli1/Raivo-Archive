//! Tier 2 Global Content-Addressed Asset Pool (`GlobalAssetPool`).
//!
//! Stores deduplicated book cover images, figures, SVG diagrams, and rare custom fonts
//! once by SHA-256 digest using 2-level directory sharding (`assets/<ab>/<cd>/<sha256>.<ext>`,
//! 65,536 leaf directories matching `CasStore`) backed by an indexed WAL-mode SQLite metadata
//! store (`asset_index.sqlite`) instead of rewriting a flat `asset_index.json` file.
//!
//! Read paths also provide zero-index `O(1)` direct disk lookup ([`GlobalAssetPool::read_asset_direct`])
//! probing both 2-level (`assets/<ab>/<cd>/<sha256>.<ext>`) and legacy 1-level
//! (`assets/<ab>/<sha256>.<ext>`) layouts with strict SHA-256 verification and magic-byte MIME
//! inference.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use canonical_ir::{AssetBlob, AssetKind, AssetRef, ExtractedAsset};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::CorpusPackError;

static ASSET_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// SQLite index filename stored at the root of a [`GlobalAssetPool`].
pub const ASSET_INDEX_SQLITE_FILE: &str = "asset_index.sqlite";
/// Legacy JSON index filename (migrated once on open when present and SQLite table is empty).
pub const LEGACY_ASSET_INDEX_JSON_FILE: &str = "asset_index.json";

/// Aggregate deduplication telemetry for a [`GlobalAssetPool`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetPoolStats {
    pub unique_assets: u64,
    pub duplicate_hits: u64,
    pub unique_bytes: u64,
    pub dedup_bytes_saved: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyAssetIndexEntry {
    pub meta: AssetRef,
    pub rel_path: String,
    pub ref_count: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LegacyAssetIndexManifest {
    pub schema_version: u32,
    pub stats: AssetPoolStats,
    pub entries: BTreeMap<String, LegacyAssetIndexEntry>,
}

/// Content-addressed Tier 2 media pool on disk backed by 2-level SHA-256 sharded paths
/// and a WAL-mode SQLite metadata index (`asset_index.sqlite`).
pub struct GlobalAssetPool {
    root: PathBuf,
    conn: Connection,
    stats: AssetPoolStats,
}

fn write_asset_file_atomic(abs_path: &Path, ext: &str, bytes: &[u8]) -> Result<(), CorpusPackError> {
    if let Some(parent) = abs_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if abs_path.is_file() {
        return Ok(());
    }
    let seq = ASSET_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        "{}.{}.{}.{ext}.tmp",
        abs_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("asset"),
        std::process::id(),
        seq
    );
    let tmp_path = abs_path.with_file_name(tmp_name);
    let write_res = (|| -> Result<(), CorpusPackError> {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, abs_path) {
        let _ = fs::remove_file(&tmp_path);
        if abs_path.is_file() {
            return Ok(());
        }
        return Err(err.into());
    }
    Ok(())
}

fn put_asset_in_tx(
    tx: &rusqlite::Transaction<'_>,
    asset: &ExtractedAsset,
    actual_sha: &str,
    rel_path: &str,
) -> Result<bool, CorpusPackError> {
    let byte_len = asset.bytes.len() as u64;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO assets
         (sha256, kind, mime_type, byte_len, width, height, original_name, font_family_token, rel_path, ref_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)",
        params![
            actual_sha,
            asset_kind_to_str(asset.meta.kind),
            asset.meta.mime_type,
            byte_len as i64,
            asset.meta.width.map(i64::from),
            asset.meta.height.map(i64::from),
            asset.meta.original_name,
            asset.meta.font_family_token,
            rel_path,
        ],
    )?;

    if inserted == 0 {
        tx.execute(
            "UPDATE assets SET ref_count = ref_count + 1 WHERE sha256 = ?1",
            params![actual_sha],
        )?;
        tx.execute(
            "UPDATE pool_stats
             SET duplicate_hits = duplicate_hits + 1, dedup_bytes_saved = dedup_bytes_saved + ?1
             WHERE id = 1",
            params![byte_len as i64],
        )?;
        Ok(false)
    } else {
        tx.execute(
            "UPDATE pool_stats
             SET unique_assets = unique_assets + 1, unique_bytes = unique_bytes + ?1
             WHERE id = 1",
            params![byte_len as i64],
        )?;
        Ok(true)
    }
}

impl GlobalAssetPool {
    /// Returns `true` if `root` appears to contain a Tier 2 asset pool (SQLite index,
    /// `assets/` directory, or legacy `asset_index.json`).
    pub fn has_pool(root: impl AsRef<Path>) -> bool {
        let root = root.as_ref();
        root.join(ASSET_INDEX_SQLITE_FILE).is_file()
            || root.join("assets").is_dir()
            || root.join(LEGACY_ASSET_INDEX_JSON_FILE).is_file()
    }

    /// Performs a zero-index `O(1)` direct disk read for `sha256` without opening SQLite or
    /// parsing any index file. Probes 2-level `assets/<ab>/<cd>/<sha256>.<ext>` first, then
    /// legacy 1-level `assets/<ab>/<sha256>.<ext>`, strictly verifies SHA-256, and infers MIME
    /// type from magic bytes (falling back to `mime_hint` / extension).
    pub fn read_asset_direct(
        root: impl AsRef<Path>,
        sha256: &str,
        mime_hint: Option<&str>,
    ) -> Result<Option<AssetBlob>, CorpusPackError> {
        let key = sha256.trim().to_ascii_lowercase();
        if !is_valid_sha256_hex(&key) {
            return Ok(None);
        }
        let assets_dir = root.as_ref().join("assets");
        if !assets_dir.is_dir() {
            return Ok(None);
        }
        let ab = &key[0..2];
        let cd = &key[2..4];

        let mut exts: Vec<&str> = Vec::with_capacity(16);
        if let Some(hint) = mime_hint {
            let hinted = ext_for_mime(hint, AssetKind::Other);
            if hinted != "bin" {
                exts.push(hinted);
            }
        }
        for ext in [
            "png", "jpg", "webp", "gif", "avif", "jxl", "svg", "woff2", "woff", "ttf", "otf",
            "mp3", "ogg", "pdf", "bin",
        ] {
            if !exts.contains(&ext) {
                exts.push(ext);
            }
        }

        // Probe 2-level sharded layout first, then legacy 1-level layout.
        let mut found: Option<(PathBuf, &str)> = None;
        for ext in &exts {
            let p2 = assets_dir.join(ab).join(cd).join(format!("{key}.{ext}"));
            if let Some(safe) = resolve_contained_asset_file(&assets_dir, &p2)? {
                found = Some((safe, ext));
                break;
            }
        }
        if found.is_none() {
            for ext in &exts {
                let p1 = assets_dir.join(ab).join(format!("{key}.{ext}"));
                if let Some(safe) = resolve_contained_asset_file(&assets_dir, &p1)? {
                    found = Some((safe, ext));
                    break;
                }
            }
        }

        let Some((path, ext)) = found else {
            return Ok(None);
        };
        let bytes = fs::read(&path)?;
        let actual = hex::encode(Sha256::digest(&bytes));
        if actual != key {
            return Err(CorpusPackError::IntegrityMismatch {
                expected: key,
                actual,
            });
        }
        let mime_type = infer_mime_from_magic_or_ext(&bytes, ext, mime_hint);
        Ok(Some(AssetBlob { mime_type, bytes }))
    }

    /// Opens an existing Tier 2 asset pool or initializes a new SQLite-indexed pool at `root`.
    /// Automatically imports a legacy `asset_index.json` once if present and SQLite is empty.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CorpusPackError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("assets"))?;
        let db_path = root.join(ASSET_INDEX_SQLITE_FILE);
        let mut conn = Connection::open(&db_path)?;
        // Set busy_timeout FIRST so concurrent openers wait instead of failing WAL/DDL setup.
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS assets (
                 sha256 TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 mime_type TEXT NOT NULL,
                 byte_len INTEGER NOT NULL,
                 width INTEGER,
                 height INTEGER,
                 original_name TEXT,
                 font_family_token TEXT,
                 rel_path TEXT NOT NULL,
                 ref_count INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS pool_stats (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 unique_assets INTEGER NOT NULL,
                 duplicate_hits INTEGER NOT NULL,
                 unique_bytes INTEGER NOT NULL,
                 dedup_bytes_saved INTEGER NOT NULL
             );
             INSERT OR IGNORE INTO pool_stats (id, unique_assets, duplicate_hits, unique_bytes, dedup_bytes_saved)
             VALUES (1, 0, 0, 0, 0);",
        )?;

        let legacy_path = root.join(LEGACY_ASSET_INDEX_JSON_FILE);
        if legacy_path.is_file() {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let asset_count: i64 =
                tx.query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0))?;
            if asset_count == 0 {
                let raw = fs::read(&legacy_path)?;
                if let Ok(legacy) = serde_json::from_slice::<LegacyAssetIndexManifest>(&raw) {
                    for (sha, entry) in &legacy.entries {
                        let key = sha.trim().to_ascii_lowercase();
                        if !is_valid_sha256_hex(&key)
                            || validate_safe_asset_rel_path(&entry.rel_path).is_err()
                        {
                            continue;
                        }
                        tx.execute(
                            "INSERT OR IGNORE INTO assets
                             (sha256, kind, mime_type, byte_len, width, height, original_name, font_family_token, rel_path, ref_count)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                            params![
                                key,
                                asset_kind_to_str(entry.meta.kind),
                                entry.meta.mime_type,
                                entry.meta.byte_len as i64,
                                entry.meta.width.map(i64::from),
                                entry.meta.height.map(i64::from),
                                entry.meta.original_name,
                                entry.meta.font_family_token,
                                entry.rel_path,
                                entry.ref_count as i64,
                            ],
                        )?;
                    }
                    tx.execute(
                        "UPDATE pool_stats
                         SET unique_assets = ?1, duplicate_hits = ?2, unique_bytes = ?3, dedup_bytes_saved = ?4
                         WHERE id = 1",
                        params![
                            legacy.stats.unique_assets as i64,
                            legacy.stats.duplicate_hits as i64,
                            legacy.stats.unique_bytes as i64,
                            legacy.stats.dedup_bytes_saved as i64,
                        ],
                    )?;
                }
            }
            tx.commit()?;
        }

        let stats = load_stats(&conn)?;
        Ok(Self { root, conn, stats })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn stats(&self) -> &AssetPoolStats {
        &self.stats
    }

    fn prepare_asset(
        &self,
        asset: &ExtractedAsset,
    ) -> Result<Option<(String, String)>, CorpusPackError> {
        if asset.bytes.is_empty() {
            return Ok(None);
        }
        let actual_sha = hex::encode(Sha256::digest(&asset.bytes));
        if !asset.meta.sha256.is_empty() && !actual_sha.eq_ignore_ascii_case(&asset.meta.sha256) {
            return Err(CorpusPackError::IntegrityMismatch {
                expected: asset.meta.sha256.clone(),
                actual: actual_sha,
            });
        }
        let ext = ext_for_mime(&asset.meta.mime_type, asset.meta.kind);
        let ab = &actual_sha[0..2];
        let cd = &actual_sha[2..4];
        let rel_path = format!("assets/{ab}/{cd}/{actual_sha}.{ext}");
        let abs_path = self.root.join(&rel_path);
        write_asset_file_atomic(&abs_path, ext, &asset.bytes)?;
        Ok(Some((actual_sha, rel_path)))
    }

    /// Inserts a batch of [`ExtractedAsset`]s inside a single SQLite transaction.
    /// Disk writes happen atomically before acquiring the SQLite write lock.
    pub fn put_all(&mut self, assets: &[ExtractedAsset]) -> Result<usize, CorpusPackError> {
        if assets.is_empty() {
            return Ok(0);
        }
        let mut prepared = Vec::with_capacity(assets.len());
        for asset in assets {
            if let Some((actual_sha, rel_path)) = self.prepare_asset(asset)? {
                prepared.push((asset, actual_sha, rel_path));
            }
        }
        if prepared.is_empty() {
            return Ok(0);
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stored = 0usize;
        for (asset, actual_sha, rel_path) in &prepared {
            if put_asset_in_tx(&tx, asset, actual_sha, rel_path)? {
                stored += 1;
            }
        }
        tx.commit()?;
        self.stats = load_stats(&self.conn)?;
        Ok(stored)
    }

    /// Inserts an [`ExtractedAsset`] into the 2-level sharded pool, deduplicating by SHA-256.
    /// Returns `Ok(true)` if newly stored, or `Ok(false)` if already present (dedup hit).
    pub fn put_asset(&mut self, asset: &ExtractedAsset) -> Result<bool, CorpusPackError> {
        let Some((actual_sha, rel_path)) = self.prepare_asset(asset)? else {
            return Ok(false);
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = put_asset_in_tx(&tx, asset, &actual_sha, &rel_path)?;
        tx.commit()?;
        self.stats = load_stats(&self.conn)?;
        Ok(inserted)
    }

    /// Reads and SHA-256-verifies a single Tier 2 asset blob by digest using an `O(1)` SQLite
    /// primary-key lookup, falling back to direct disk probe if not recorded in SQLite.
    pub fn get_asset(&self, sha256: &str) -> Result<Option<AssetBlob>, CorpusPackError> {
        let key = sha256.trim().to_ascii_lowercase();
        if !is_valid_sha256_hex(&key) {
            return Ok(None);
        }
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT mime_type, rel_path FROM assets WHERE sha256 = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        if let Some((mime_type, rel_path)) = row {
            let safe_rel = validate_safe_asset_rel_path(&rel_path)?;
            let path = self.root.join(&safe_rel);
            let assets_dir = self.root.join("assets");
            if let Some(safe_path) = resolve_contained_asset_file(&assets_dir, &path)? {
                let bytes = fs::read(&safe_path)?;
                let actual = hex::encode(Sha256::digest(&bytes));
                if actual != key {
                    return Err(CorpusPackError::IntegrityMismatch {
                        expected: key,
                        actual,
                    });
                }
                return Ok(Some(AssetBlob { mime_type, bytes }));
            }
        }
        Self::read_asset_direct(&self.root, &key, None)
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

    /// Checkpoints SQLite WAL frames cleanly into `asset_index.sqlite`.
    pub fn flush(&self) -> Result<(), CorpusPackError> {
        self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }
}

fn validate_safe_asset_rel_path(rel_path: &str) -> Result<PathBuf, CorpusPackError> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.contains('\\')
        || rel_path.contains('\0')
        || rel_path.as_bytes().get(1) == Some(&b':')
    {
        return Err(CorpusPackError::InvalidConfig(format!(
            "unsafe asset rel_path '{rel_path}'"
        )));
    }
    let mut clean = PathBuf::new();
    let mut parts = Vec::new();
    for comp in Path::new(rel_path).components() {
        match comp {
            std::path::Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().into_owned());
                clean.push(seg);
            }
            _ => {
                return Err(CorpusPackError::InvalidConfig(format!(
                    "disallowed path component in asset rel_path '{rel_path}'"
                )));
            }
        }
    }
    if parts.len() < 2 || parts[0] != "assets" {
        return Err(CorpusPackError::InvalidConfig(format!(
            "asset rel_path '{rel_path}' must reside under 'assets/'"
        )));
    }
    Ok(clean)
}

fn resolve_contained_asset_file(
    assets_dir: &Path,
    candidate: &Path,
) -> Result<Option<PathBuf>, CorpusPackError> {
    let meta = match fs::symlink_metadata(candidate) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CorpusPackError::Io(err)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CorpusPackError::InvalidConfig(format!(
            "refusing symlink or non-regular asset path '{}'",
            candidate.display()
        )));
    }
    let canon_assets = fs::canonicalize(assets_dir)?;
    let canon_cand = fs::canonicalize(candidate)?;
    if !canon_cand.starts_with(&canon_assets) || canon_cand == canon_assets {
        return Err(CorpusPackError::InvalidConfig(format!(
            "asset path '{}' escapes canonical assets directory",
            candidate.display()
        )));
    }
    Ok(Some(canon_cand))
}

fn load_stats(conn: &Connection) -> Result<AssetPoolStats, CorpusPackError> {
    let (u_assets, dup_hits, u_bytes, saved): (i64, i64, i64, i64) = conn.query_row(
        "SELECT unique_assets, duplicate_hits, unique_bytes, dedup_bytes_saved FROM pool_stats WHERE id = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(AssetPoolStats {
        unique_assets: u_assets.max(0) as u64,
        duplicate_hits: dup_hits.max(0) as u64,
        unique_bytes: u_bytes.max(0) as u64,
        dedup_bytes_saved: saved.max(0) as u64,
    })
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn asset_kind_to_str(kind: AssetKind) -> &'static str {
    match kind {
        AssetKind::CoverImage => "cover_image",
        AssetKind::FigureImage => "figure_image",
        AssetKind::VectorDiagram => "vector_diagram",
        AssetKind::FontSubset => "font_subset",
        AssetKind::AudioClip => "audio_clip",
        AssetKind::Other => "other",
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
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "application/pdf" => "pdf",
        _ => match kind {
            AssetKind::VectorDiagram => "svg",
            AssetKind::FontSubset => "ttf",
            _ => "bin",
        },
    }
}

fn infer_mime_from_magic_or_ext(bytes: &[u8], ext: &str, mime_hint: Option<&str>) -> String {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png".to_owned();
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return "image/jpeg".to_owned();
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp".to_owned();
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif".to_owned();
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis") {
        return "image/avif".to_owned();
    }
    if bytes.starts_with(&[0xff, 0x0a])
        || bytes.starts_with(&[0x00, 0x00, 0x00, 0x0c, b'J', b'X', b'L', b' ', 0x0d, 0x0a, 0x87, 0x0a])
    {
        return "image/jxl".to_owned();
    }
    if bytes.starts_with(b"wOF2") {
        return "font/woff2".to_owned();
    }
    if bytes.starts_with(b"wOFF") {
        return "font/woff".to_owned();
    }
    if bytes.starts_with(b"OTTO") {
        return "font/otf".to_owned();
    }
    if bytes.starts_with(&[0x00, 0x01, 0x00, 0x00]) || bytes.starts_with(b"true") {
        return "font/ttf".to_owned();
    }
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf".to_owned();
    }
    if let Ok(head) = std::str::from_utf8(&bytes[..bytes.len().min(256)]) {
        let lower = head.to_ascii_lowercase();
        if lower.contains("<svg") {
            return "image/svg+xml".to_owned();
        }
    }
    if let Some(hint) = mime_hint {
        if !hint.trim().is_empty() {
            return hint.trim().to_owned();
        }
    }
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "jxl" => "image/jxl",
        "svg" => "image/svg+xml",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "otf" => "font/otf",
        "ttf" => "font/ttf",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn asset_pool_blocks_sqlite_rel_path_legacy_json_and_symlink_traversal() {
        let tmp = tempdir().unwrap();
        let pool_dir = tmp.path().join("tier2");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let secret_bytes = b"\x89PNG\r\n\x1a\nSECRET_OUTSIDE_ASSET";
        let secret_sha = hex::encode(Sha256::digest(secret_bytes));
        let secret_path = outside.join("secret.png");
        fs::write(&secret_path, secret_bytes).unwrap();

        // Legacy JSON with traversal entry must be ignored during migration.
        fs::create_dir_all(&pool_dir).unwrap();
        let legacy = serde_json::json!({
            "schema_version": 1,
            "stats": {
                "unique_assets": 1,
                "duplicate_hits": 0,
                "unique_bytes": secret_bytes.len(),
                "dedup_bytes_saved": 0
            },
            "entries": {
                secret_sha.clone(): {
                    "meta": {
                        "sha256": secret_sha.clone(),
                        "kind": "figure_image",
                        "mime_type": "image/png",
                        "byte_len": secret_bytes.len(),
                    },
                    "rel_path": "../outside/secret.png",
                    "ref_count": 1
                }
            }
        });
        fs::write(
            pool_dir.join(LEGACY_ASSET_INDEX_JSON_FILE),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();

        let pool = GlobalAssetPool::open(&pool_dir).unwrap();
        assert!(pool.get_asset(&secret_sha).unwrap().is_none());

        // Invalid SHA-256 must return None cleanly.
        assert!(pool.get_asset("../../etc/passwd").unwrap().is_none());

        // Tampered SQLite rel_path rows must return Err.
        for (idx, bad_rel) in [
            "../outside/secret.png",
            "/etc/passwd",
            "asset_index.sqlite",
            "assets/../../outside/secret.png",
        ]
        .iter()
        .enumerate()
        {
            let sha = format!("{:064x}", idx + 1);
            pool.conn
                .execute(
                    "INSERT INTO assets (sha256, kind, mime_type, byte_len, rel_path, ref_count)
                     VALUES (?1, 'figure_image', 'image/png', 10, ?2, 1)",
                    params![sha, bad_rel],
                )
                .unwrap();
            assert!(
                pool.get_asset(&sha).is_err(),
                "tampered rel_path={bad_rel:?} must be rejected"
            );
        }

        #[cfg(unix)]
        {
            let sharded = pool_dir
                .join("assets")
                .join(&secret_sha[0..2])
                .join(&secret_sha[2..4]);
            fs::create_dir_all(&sharded).unwrap();
            std::os::unix::fs::symlink(
                &secret_path,
                sharded.join(format!("{secret_sha}.png")),
            )
            .unwrap();
            assert!(GlobalAssetPool::read_asset_direct(&pool_dir, &secret_sha, None).is_err());
        }
    }

    #[test]
    fn concurrent_open_put_asset_and_put_all_deduplicates_safely() {
        let tmp = tempdir().unwrap();
        let pool_dir = tmp.path().join("concurrent_tier2");
        let shared_bytes = b"\x89PNG\r\n\x1a\nSHARED_CONCURRENT_ASSET_PAYLOAD".to_vec();
        let shared_sha = hex::encode(Sha256::digest(&shared_bytes));
        let shared_asset = ExtractedAsset {
            meta: AssetRef {
                sha256: shared_sha.clone(),
                kind: AssetKind::FigureImage,
                mime_type: "image/png".into(),
                byte_len: shared_bytes.len() as u64,
                width: Some(1),
                height: Some(1),
                original_name: Some("shared.png".into()),
                font_family_token: None,
            },
            bytes: shared_bytes.clone(),
        };

        let mut handles = Vec::new();
        for tid in 0..8usize {
            let dir = pool_dir.clone();
            let shared = shared_asset.clone();
            handles.push(std::thread::spawn(move || {
                let mut pool = GlobalAssetPool::open(&dir).unwrap();
                let mut uniq_bytes = b"\x89PNG\r\n\x1a\nUNIQUE_THREAD_".to_vec();
                uniq_bytes.extend_from_slice(tid.to_string().as_bytes());
                let uniq_sha = hex::encode(Sha256::digest(&uniq_bytes));
                let uniq = ExtractedAsset {
                    meta: AssetRef {
                        sha256: uniq_sha,
                        kind: AssetKind::FigureImage,
                        mime_type: "image/png".into(),
                        byte_len: uniq_bytes.len() as u64,
                        width: None,
                        height: None,
                        original_name: None,
                        font_family_token: None,
                    },
                    bytes: uniq_bytes,
                };
                if tid % 2 == 0 {
                    pool.put_asset(&shared).unwrap();
                    pool.put_asset(&uniq).unwrap();
                } else {
                    pool.put_all(&[shared, uniq]).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let final_pool = GlobalAssetPool::open(&pool_dir).unwrap();
        assert_eq!(final_pool.stats().unique_assets, 9);
        assert_eq!(final_pool.stats().duplicate_hits, 7);
        let ref_count: i64 = final_pool
            .conn
            .query_row(
                "SELECT ref_count FROM assets WHERE sha256 = ?1",
                params![shared_sha],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ref_count, 8);
    }
}
