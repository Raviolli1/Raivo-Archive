//! Compiles [`CatalogDocument`] collections into immutable, single-segment
//! Tantivy search indexes partitioned into fixed-size (`128 KiB`) content-addressed
//! chunks, with optional BitTorrent v2/hybrid shard packaging via `libtorrent-rasterbar`.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use libtorrent_bridge::create_torrent;
use sha2::{Digest, Sha256};
use tantivy::{Index, TantivyDocument};
use tantivy_p2p_vfs::{
    chunk_disk_path, normalize_language_code, register_multilingual_tokenizer, CatalogDocument,
    CatalogSchema, ChunkedFileEntry, ShardIndexManifest, DEFAULT_CHUNK_SIZE,
    SHARD_MANIFEST_VERSION,
};
use tempfile::tempdir;
use thiserror::Error;
use tracing::info;

#[derive(Debug, Error)]
pub enum CompileError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Tantivy indexing error: {0}")]
    Tantivy(#[from] tantivy::TantivyError),
    #[error("shard manifest error: {0}")]
    Manifest(#[from] tantivy_p2p_vfs::ManifestError),
    #[error("libtorrent packaging error: {0}")]
    Libtorrent(#[from] libtorrent_bridge::BridgeError),
    #[error("invalid chunk_size {0}: must be >= 16384 and a power of two")]
    InvalidChunkSize(u32),
}

/// Options controlling static Tantivy shard compilation.
#[derive(Debug, Clone)]
pub struct ShardCompileOptions {
    pub shard_id: String,
    pub is_delta: bool,
    pub base_shard_id: Option<String>,
    pub chunk_size: u32,
    pub writer_memory_bytes: usize,
    pub tombstones: Vec<String>,
    /// If true, package `<output_dir>/chunks` into a hybrid v1+v2 `.torrent`
    /// with `piece_size == chunk_size` so P2P queries fetch 1 piece per chunk!
    pub build_torrent: bool,
}

impl Default for ShardCompileOptions {
    fn default() -> Self {
        Self {
            shard_id: "base-0001".to_string(),
            is_delta: false,
            base_shard_id: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
            writer_memory_bytes: 64 * 1024 * 1024,
            tombstones: Vec::new(),
            build_torrent: true,
        }
    }
}

/// Result of compiling a base or delta content-addressed Tantivy shard.
#[derive(Debug, Clone)]
pub struct CompiledShard {
    pub manifest: ShardIndexManifest,
    pub manifest_path: PathBuf,
    pub chunks_dir: PathBuf,
    pub torrent_path: Option<PathBuf>,
}

/// Compiles `docs` into a single-segment immutable Tantivy shard split into
/// fixed `opts.chunk_size` (`128 KiB`) SHA-256 content-addressed chunks.
pub fn compile_tantivy_shard(
    docs: &[CatalogDocument],
    output_dir: &Path,
    opts: &ShardCompileOptions,
) -> Result<CompiledShard, CompileError> {
    if opts.chunk_size < 16_384 || !opts.chunk_size.is_power_of_two() {
        return Err(CompileError::InvalidChunkSize(opts.chunk_size));
    }

    fs::create_dir_all(output_dir)?;
    let scratch = tempdir()?;
    let fields = CatalogSchema::build();
    let index = Index::create_in_dir(scratch.path(), fields.schema.clone())?;
    register_multilingual_tokenizer(&index);

    {
        let mut writer = index.writer(opts.writer_memory_bytes.max(15 * 1024 * 1024))?;
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for doc in docs {
            let mut tdoc = TantivyDocument::new();
            tdoc.add_text(fields.work_cluster_id, &doc.work_cluster_id);
            tdoc.add_text(fields.title, &doc.title);
            if let Some(ref v) = doc.author {
                tdoc.add_text(fields.author, v);
            }
            if let Some(ref v) = doc.isbn13 {
                tdoc.add_text(fields.isbn13, v);
            }
            if let Some(ref v) = doc.doi {
                tdoc.add_text(fields.doi, v);
            }
            if let Some(ref v) = doc.language {
                if let Some(norm) = normalize_language_code(v) {
                    tdoc.add_text(fields.language, &norm);
                }
            }
            tdoc.add_text(fields.format, doc.format.trim().to_ascii_lowercase());
            if let Some(y) = doc.year {
                tdoc.add_i64(fields.year, y);
            }
            tdoc.add_bool(fields.is_stem, doc.is_stem);
            tdoc.add_u64(fields.filesize, doc.filesize);
            tdoc.add_f64(fields.demand_score, doc.demand_score);
            if let Some(ref v) = doc.file_sha256 {
                tdoc.add_text(fields.file_sha256, v);
            }
            if let Some(ref v) = doc.file_md5 {
                tdoc.add_text(fields.file_md5, v);
            }
            if let Some(ref v) = doc.bt2_merkle_root {
                tdoc.add_text(fields.bt2_merkle_root, v);
            }
            if let Some(ref v) = doc.v1_infohash {
                tdoc.add_text(fields.v1_infohash, v);
            }
            if let Some(ref v) = doc.v2_infohash {
                tdoc.add_text(fields.v2_infohash, v);
            }
            if let Some(ref v) = doc.collection_name {
                tdoc.add_text(fields.collection_name, v);
            }
            if let Some(ref v) = doc.oa_pdf_url {
                tdoc.add_text(fields.oa_pdf_url, v);
            }
            if let Some(ref v) = doc.retrieval_json {
                tdoc.add_text(fields.retrieval_json, v);
            }
            writer.add_document(tdoc)?;
        }
        writer.commit()?;

        // Merge into 1 immutable segment deterministically (NoMergePolicy prevents background
        // LogMergePolicy races), then garbage-collect pre-merge segment files before chunking.
        let segment_ids = index.searchable_segment_ids()?;
        if segment_ids.len() > 1 {
            writer.merge(&segment_ids).wait()?;
        }
        writer.garbage_collect_files().wait()?;
        writer.wait_merging_threads()?;
    }

    // Collect and chunk every immutable Tantivy file (skipping transient `.tantivy-*.lock` files).
    let mut files_map: BTreeMap<String, ChunkedFileEntry> = BTreeMap::new();
    let mut unique_chunks: HashSet<String> = HashSet::new();
    let mut total_index_bytes = 0u64;
    let chunk_size = opts.chunk_size as usize;
    let mut chunk_buf = vec![0u8; chunk_size];

    let mut dir_entries: Vec<_> = fs::read_dir(scratch.path())?
        .collect::<Result<Vec<_>, _>>()?;
    dir_entries.sort_by_key(|e| e.file_name());

    for entry in dir_entries {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.ends_with(".lock") {
            continue;
        }

        let mut f = File::open(&path)?;
        let mut file_hasher = Sha256::new();
        let mut file_size = 0u64;
        let mut chunk_hashes = Vec::new();

        loop {
            let mut filled = 0usize;
            while filled < chunk_size {
                let n = f.read(&mut chunk_buf[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }

            let slice = &chunk_buf[..filled];
            file_hasher.update(slice);
            file_size += filled as u64;

            let c_sha256 = hex::encode(Sha256::digest(slice));
            let chunk_dest = chunk_disk_path(output_dir, &c_sha256);
            if !chunk_dest.is_file() {
                if let Some(parent) = chunk_dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&chunk_dest, slice)?;
            }
            unique_chunks.insert(c_sha256.clone());
            chunk_hashes.push(c_sha256);
        }

        total_index_bytes += file_size;
        files_map.insert(
            fname,
            ChunkedFileEntry {
                size: file_size,
                file_sha256: hex::encode(file_hasher.finalize()),
                chunks: chunk_hashes,
            },
        );
    }

    let chunks_dir = output_dir.join("chunks");
    fs::create_dir_all(&chunks_dir)?;

    let mut chunks_v2_infohash = None;
    let mut chunks_v1_infohash = None;
    let mut torrent_path = None;

    if opts.build_torrent && !unique_chunks.is_empty() {
        // Hybrid v1+v2 torrent with piece_size == chunk_size aligns every 128 KiB
        // chunk onto its own torrent piece via BEP 47 padding!
        let created = create_torrent(
            &chunks_dir,
            opts.chunk_size as i32,
            false,
            vec![],
            format!("Decentralized Library Search Shard: {}", opts.shard_id),
        )?;
        let tpath = output_dir.join(format!("{}.torrent", opts.shard_id));
        fs::write(&tpath, &created.torrent_bytes)?;
        chunks_v2_infohash = Some(created.v2_infohash);
        if !created.v1_infohash.is_empty() {
            chunks_v1_infohash = Some(created.v1_infohash);
        }
        torrent_path = Some(tpath);
    }

    let manifest = ShardIndexManifest {
        schema_version: SHARD_MANIFEST_VERSION,
        shard_id: opts.shard_id.clone(),
        is_delta: opts.is_delta,
        base_shard_id: opts.base_shard_id.clone(),
        chunk_size: opts.chunk_size,
        document_count: docs.len() as u64,
        total_index_bytes,
        unique_chunks: unique_chunks.len() as u64,
        files: files_map,
        tombstones: opts.tombstones.clone(),
        chunks_v2_infohash,
        chunks_v1_infohash,
    };

    let manifest_path = output_dir.join("index_manifest.json");
    manifest.write_to_file(&manifest_path)?;

    info!(
        shard_id = %manifest.shard_id,
        docs = manifest.document_count,
        total_bytes = manifest.total_index_bytes,
        unique_chunks = manifest.unique_chunks,
        is_delta = manifest.is_delta,
        "compiled content-addressed Tantivy search shard"
    );

    Ok(CompiledShard {
        manifest,
        manifest_path,
        chunks_dir,
        torrent_path,
    })
}
