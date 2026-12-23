//! Builds the offline air-gapped SQLite FTS5 catalog (`core_catalog.sqlite`)
//! and compresses it using a domain-trained Zstandard dictionary (`catalog.zdict`)
//! into `core_catalog.sqlite.zst` for compact desktop/mobile syncing.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tantivy_p2p_vfs::{normalize_language_code, tokenize_multilingual, CatalogDocument};
use thiserror::Error;
use tracing::info;

/// Maximum allowed decompressed offline SQLite catalog size (`4 GiB`).
pub const MAX_OFFLINE_SQLITE_UNCOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum allowed offline catalog Zstd dictionary size (`64 MiB`).
pub const MAX_OFFLINE_SQLITE_DICT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum SqliteBuildError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("SHA-256 verification failed decompressing offline catalog: expected {expected}, got {actual}")]
    Sha256Mismatch { expected: String, actual: String },
    #[error("offline catalog exceeded decompression limit of {limit} bytes")]
    DecompressionLimitExceeded { limit: u64 },
    #[error("offline catalog dictionary ({size} bytes) exceeds limit of {limit} bytes")]
    DictionaryTooLarge { size: u64, limit: u64 },
}

/// Metadata manifest emitted alongside `core_catalog.sqlite.zst` and `catalog.zdict`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineBundleManifest {
    pub document_count: u64,
    pub uncompressed_bytes: u64,
    pub compressed_bytes: u64,
    pub compression_ratio: f64,
    pub dictionary_bytes: u64,
    pub used_trained_dictionary: bool,
    pub sqlite_sha256: String,
    pub compressed_sha256: String,
    pub dict_sha256: Option<String>,
}

/// Result of compiling and compressing an offline SQLite FTS5 catalog bundle.
#[derive(Debug, Clone)]
pub struct CompiledOfflineCatalog {
    pub sqlite_path: PathBuf,
    pub compressed_path: PathBuf,
    pub dict_path: Option<PathBuf>,
    pub manifest_path: PathBuf,
    pub manifest: OfflineBundleManifest,
}

/// Builds `core_catalog.sqlite` (contentless multilingual FTS5 + B-tree identifier/facet indexes),
/// trains a domain-specific Zstandard dictionary over SQLite pages, and writes
/// `core_catalog.sqlite.zst` + `catalog.zdict` + `offline_bundle_manifest.json`.
pub fn build_offline_sqlite_bundle(
    docs: &[CatalogDocument],
    output_dir: &Path,
    zstd_level: i32,
) -> Result<CompiledOfflineCatalog, SqliteBuildError> {
    fs::create_dir_all(output_dir)?;
    let sqlite_path = output_dir.join("core_catalog.sqlite");
    if sqlite_path.exists() {
        fs::remove_file(&sqlite_path)?;
    }

    {
        let mut conn = Connection::open(&sqlite_path)?;
        conn.execute_batch(
            "
            PRAGMA page_size = 4096;
            PRAGMA journal_mode = MEMORY;
            PRAGMA synchronous = OFF;
            PRAGMA temp_store = MEMORY;

            CREATE TABLE catalog_docs (
                rowid INTEGER PRIMARY KEY,
                work_cluster_id TEXT NOT NULL,
                title TEXT NOT NULL,
                author TEXT,
                isbn13 TEXT,
                doi TEXT,
                language TEXT,
                format TEXT NOT NULL,
                year INTEGER,
                is_stem INTEGER NOT NULL,
                filesize INTEGER NOT NULL,
                demand_score REAL NOT NULL,
                file_sha256 TEXT,
                file_md5 TEXT,
                bt2_merkle_root TEXT,
                v1_infohash TEXT,
                v2_infohash TEXT,
                collection_name TEXT,
                oa_pdf_url TEXT,
                retrieval_json TEXT
            );

            CREATE VIRTUAL TABLE catalog_fts USING fts5(
                title,
                author,
                isbn13,
                doi,
                content='',
                tokenize='unicode61 remove_diacritics 2'
            );
            ",
        )?;

        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO catalog_docs (
                    work_cluster_id, title, author, isbn13, doi,
                    language, format, year, is_stem, filesize, demand_score,
                    file_sha256, file_md5, bt2_merkle_root, v1_infohash, v2_infohash,
                    collection_name, oa_pdf_url, retrieval_json
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?;
            let mut fts_stmt = tx.prepare(
                "INSERT INTO catalog_fts (rowid, title, author, isbn13, doi) VALUES (?, ?, ?, ?, ?)",
            )?;
            for doc in docs {
                let norm_lang = doc.language.as_deref().and_then(normalize_language_code);
                let norm_fmt = doc.format.trim().to_ascii_lowercase();
                stmt.execute(params![
                    doc.work_cluster_id,
                    doc.title,
                    doc.author,
                    doc.isbn13,
                    doc.doi,
                    norm_lang,
                    norm_fmt,
                    doc.year,
                    if doc.is_stem { 1i64 } else { 0i64 },
                    doc.filesize as i64,
                    doc.demand_score,
                    doc.file_sha256,
                    doc.file_md5,
                    doc.bt2_merkle_root,
                    doc.v1_infohash,
                    doc.v2_infohash,
                    doc.collection_name,
                    doc.oa_pdf_url,
                    doc.retrieval_json,
                ])?;
                let rowid = tx.last_insert_rowid();
                let fts_title = tokenize_multilingual(&doc.title).join(" ");
                let fts_author = doc
                    .author
                    .as_deref()
                    .map(|a| tokenize_multilingual(a).join(" "))
                    .unwrap_or_default();
                fts_stmt.execute(params![
                    rowid,
                    fts_title,
                    fts_author,
                    doc.isbn13.as_deref().unwrap_or(""),
                    doc.doi.as_deref().unwrap_or(""),
                ])?;
            }
        }
        tx.commit()?;

        // Optimize FTS5 inverted index + B-tree lookup indexes, then compact via VACUUM.
        conn.execute_batch(
            "
            INSERT INTO catalog_fts(catalog_fts) VALUES('optimize');
            CREATE INDEX idx_docs_work ON catalog_docs(work_cluster_id);
            CREATE INDEX idx_docs_isbn13 ON catalog_docs(isbn13) WHERE isbn13 IS NOT NULL;
            CREATE INDEX idx_docs_doi ON catalog_docs(doi) WHERE doi IS NOT NULL;
            CREATE INDEX idx_docs_sha256 ON catalog_docs(file_sha256) WHERE file_sha256 IS NOT NULL;
            CREATE INDEX idx_docs_facets ON catalog_docs(format, language, is_stem, year);
            PRAGMA journal_mode = DELETE;
            VACUUM;
            ",
        )?;
    }

    let raw_sqlite = fs::read(&sqlite_path)?;
    let uncompressed_bytes = raw_sqlite.len() as u64;
    let sqlite_sha256 = hex::encode(Sha256::digest(&raw_sqlite));

    // Train a Zstandard dictionary on 4 KiB SQLite pages (up to 512 sampled pages).
    let page_samples: Vec<&[u8]> = raw_sqlite
        .chunks(4096)
        .filter(|c| c.len() == 4096)
        .take(512)
        .collect();

    let trained_dict = if page_samples.len() >= 12 {
        let total_sample_bytes = page_samples.len() * 4096;
        let dict_cap = (total_sample_bytes / 12).clamp(1024, 65_536);
        zstd::dict::from_samples(&page_samples, dict_cap).ok()
    } else {
        None
    };

    let compressed_path = output_dir.join("core_catalog.sqlite.zst");
    let (dict_path, dict_sha256, dictionary_bytes, used_trained_dictionary) =
        if let Some(dict_bytes) = trained_dict {
            let dpath = output_dir.join("catalog.zdict");
            fs::write(&dpath, &dict_bytes)?;
            let dsha = hex::encode(Sha256::digest(&dict_bytes));

            let out_file = File::create(&compressed_path)?;
            let mut encoder = zstd::stream::Encoder::with_dictionary(
                out_file,
                zstd_level.clamp(1, 19),
                &dict_bytes,
            )?;
            encoder.write_all(&raw_sqlite)?;
            encoder.finish()?;

            (Some(dpath), Some(dsha), dict_bytes.len() as u64, true)
        } else {
            let out_file = File::create(&compressed_path)?;
            let mut encoder = zstd::stream::Encoder::new(out_file, zstd_level.clamp(1, 19))?;
            encoder.write_all(&raw_sqlite)?;
            encoder.finish()?;
            (None, None, 0, false)
        };

    let compressed_bytes_vec = fs::read(&compressed_path)?;
    let compressed_bytes = compressed_bytes_vec.len() as u64;
    let compressed_sha256 = hex::encode(Sha256::digest(&compressed_bytes_vec));
    let compression_ratio = if compressed_bytes > 0 {
        (uncompressed_bytes as f64) / (compressed_bytes as f64)
    } else {
        1.0
    };

    let manifest = OfflineBundleManifest {
        document_count: docs.len() as u64,
        uncompressed_bytes,
        compressed_bytes,
        compression_ratio: (compression_ratio * 100.0).round() / 100.0,
        dictionary_bytes,
        used_trained_dictionary,
        sqlite_sha256,
        compressed_sha256,
        dict_sha256,
    };

    let manifest_path = output_dir.join("offline_bundle_manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest)? + "\n",
    )?;

    info!(
        docs = manifest.document_count,
        uncompressed_bytes,
        compressed_bytes,
        ratio = manifest.compression_ratio,
        trained_dict = manifest.used_trained_dictionary,
        "built compressed offline SQLite FTS5 catalog bundle"
    );

    Ok(CompiledOfflineCatalog {
        sqlite_path,
        compressed_path,
        dict_path,
        manifest_path,
        manifest,
    })
}

/// Decompresses `core_catalog.sqlite.zst` (optionally with `catalog.zdict`) into
/// `dest_sqlite`, enforcing [`MAX_OFFLINE_SQLITE_UNCOMPRESSED_BYTES`] and verifying the
/// decompressed SHA-256 in a sibling temp file before atomically replacing `dest_sqlite`.
pub fn decompress_offline_sqlite_bundle(
    compressed_path: &Path,
    dict_path: Option<&Path>,
    dest_sqlite: &Path,
    expected_sha256: Option<&str>,
) -> Result<u64, SqliteBuildError> {
    decompress_offline_sqlite_bundle_with_limit(
        compressed_path,
        dict_path,
        dest_sqlite,
        expected_sha256,
        MAX_OFFLINE_SQLITE_UNCOMPRESSED_BYTES,
    )
}

/// Same as [`decompress_offline_sqlite_bundle`], with an explicit `max_uncompressed_bytes` limit.
///
/// Writes exclusively to a sibling temporary file and atomically persists to `dest_sqlite` only
/// after decompression completes within bounds and passes `expected_sha256` verification, so any
/// bomb or tampered bundle leaves any pre-existing `dest_sqlite` untouched.
pub fn decompress_offline_sqlite_bundle_with_limit(
    compressed_path: &Path,
    dict_path: Option<&Path>,
    dest_sqlite: &Path,
    expected_sha256: Option<&str>,
    max_uncompressed_bytes: u64,
) -> Result<u64, SqliteBuildError> {
    let dest_parent = dest_sqlite
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dest_parent)?;

    let in_file = File::open(compressed_path)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dest_parent)?;
    let mut hasher = Sha256::new();
    let mut total_written = 0u64;
    let mut buf = vec![0u8; 64 * 1024];

    let mut drain = |reader: &mut dyn Read| -> Result<(), SqliteBuildError> {
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let next_total = total_written
                .checked_add(n as u64)
                .ok_or(SqliteBuildError::DecompressionLimitExceeded {
                    limit: max_uncompressed_bytes,
                })?;
            if next_total > max_uncompressed_bytes {
                return Err(SqliteBuildError::DecompressionLimitExceeded {
                    limit: max_uncompressed_bytes,
                });
            }
            tmp.as_file_mut().write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            total_written = next_total;
        }
        Ok(())
    };

    if let Some(dp) = dict_path {
        let dict_len = fs::metadata(dp)?.len();
        if dict_len > MAX_OFFLINE_SQLITE_DICT_BYTES {
            return Err(SqliteBuildError::DictionaryTooLarge {
                size: dict_len,
                limit: MAX_OFFLINE_SQLITE_DICT_BYTES,
            });
        }
        let dict = fs::read(dp)?;
        let mut decoder =
            zstd::stream::Decoder::with_dictionary(io::BufReader::new(in_file), &dict)?;
        drain(&mut decoder)?;
    } else {
        let mut decoder = zstd::stream::Decoder::new(in_file)?;
        drain(&mut decoder)?;
    }
    tmp.as_file_mut().flush()?;
    tmp.as_file_mut().sync_all()?;

    if let Some(exp) = expected_sha256 {
        let actual = hex::encode(hasher.finalize());
        if !actual.eq_ignore_ascii_case(exp) {
            return Err(SqliteBuildError::Sha256Mismatch {
                expected: exp.to_string(),
                actual,
            });
        }
    }

    tmp.persist(dest_sqlite)
        .map_err(|e| SqliteBuildError::Io(e.error))?;
    Ok(total_written)
}
