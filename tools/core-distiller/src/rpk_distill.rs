//! `core-distiller distill-rpk` — Converts legacy books (from Phase 1's `core_manifest.parquet`
//! or a local `--input-dir`) into **Piece-Aligned Seekable Solid Packs (`.rpk`)**:
//!
//! 1. Semantic deconstruction into deterministic CBOR `.rbk` ([`canonical_ir`]) + Tier 2
//!    media deduplication into [`GlobalAssetPool`].
//! 2. Thematic sharding by `(domain, language)` into bounded-size `.rpk` shards.
//! 3. Locality sorting by `(language, domain, author, work_cluster_id, simhash)` +
//!    intra-frame structural `EditionDelta` coding + per-shard `ZstdDictV1` dictionary training.
//! 4. Piece-aligned solid frame packing (`256 KiB–2 MiB` frames aligned to BitTorrent pieces).
//! 5. Hybrid BitTorrent v1+v2 `.torrent` packaging via `libtorrent-rasterbar` 2.0 +
//!    `container-index` `.rpk` indexing -> `rpk_container_offsets.parquet` (`ContainerType::RaivoPack`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use archive_schema::ContainerOffsetRecord;
use bt_slicer::{FetchRequest, HybridArchiveClient};
use canonical_ir::{ingest_book_bytes, ingest_book_file, CanonicalBook};
use container_index::{
    extract_and_verify_from_stream, index_torrent, write_records_parquet, IndexOptions,
    TorrentMeta, VirtualTorrentStream,
};
use corpus_pack::{
    build_rpk_file_with_policy, write_dictionary_file, CodecRegistry, ExternalCodecDict,
    ExternalNeuralCodec, GlobalAssetPool, NeuralFallbackPolicy, RpkBuildOptions,
};
use libtorrent_bridge::{create_torrent, default_session_config, loopback_session_config};
use neural_codec::RnlmModel;
use tracing::{info, warn};
use walkdir::WalkDir;

use crate::manifest::{
    read_core_manifest_parquet, write_v2_manifest_parquet, CoreManifestRow, V2CollectionEntry,
};
use crate::{load_torrents_by_v1_hash, sanitize_tag};

/// Configuration parameters for `core-distiller distill-rpk`.
pub struct DistillRpkArgs {
    pub manifest: Option<PathBuf>,
    pub input_dir: Option<PathBuf>,
    pub output_dir: PathBuf,
    pub torrents_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub cold_peers: Vec<SocketAddr>,
    pub enable_dht: bool,
    pub collection_max_bytes: u64,
    pub piece_size: u32,
    pub max_books_per_frame: usize,
    pub zstd_level: i32,
    pub use_zstd_dict: bool,
    /// Optional directory containing verified Stage A `*.pin.json` + `<codec_id>.zdict` AND/OR
    /// Stage B `*.pin.json` + `<codec_id>.rnlm` artifacts (auto-matched per `(language, domain)`).
    pub dict_dir: Option<PathBuf>,
    /// Optional explicit external Stage A `.zdict` file to pin across all shards.
    pub dict_file: Option<PathBuf>,
    /// Optional explicit external Stage B frozen integer `.rnlm` model to use across all shards.
    pub neural_model: Option<PathBuf>,
    /// Prefer Stage B `NeuralAns` models loaded from `--dict-dir` over Stage A `ZstdDict`.
    pub use_neural_ans: bool,
    /// Independent chapter-chunk size in bytes for Stage B `NeuralAns` (`8–32 KiB`, default `16 KiB`).
    pub neural_chunk_size: usize,
    /// Per-frame safety fallback policy for Stage B `NeuralAns` (`auto`, `always`, or `never`).
    pub neural_fallback: NeuralFallbackPolicy,
    /// Optional immutable codec ID paired with `--dict-file` or `--neural-model`.
    pub codec_id: Option<String>,
    pub enable_edition_deltas: bool,
    pub v2_only: bool,
    pub skip_missing: bool,
}

struct IngestedEntry {
    book: CanonicalBook,
    oa_pdf_url: Option<String>,
}

/// Runs the end-to-end canonical `.rpk` solid-pack distillation pipeline.
pub fn run_distill_rpk(args: &DistillRpkArgs) -> Result<()> {
    if args.manifest.is_none() && args.input_dir.is_none() {
        bail!("distill-rpk requires either --manifest <core_manifest.parquet> or --input-dir <dir>");
    }
    if args.piece_size < 16_384 || !args.piece_size.is_power_of_two() {
        bail!(
            "--piece-size must be a power of two >= 16384 bytes (e.g. 262144, 524288, 1048576), got {}",
            args.piece_size
        );
    }

    let packs_root = args.output_dir.join("packs");
    let torrents_out_dir = args.output_dir.join("torrents");
    let tier2_pool_dir = args.output_dir.join("tier2_assets");
    fs::create_dir_all(&packs_root)?;
    fs::create_dir_all(&torrents_out_dir)?;

    let mut asset_pool = GlobalAssetPool::open(&tier2_pool_dir)?;
    let mut ingested_books: Vec<IngestedEntry> = Vec::new();
    let mut skipped_count = 0usize;
    let mut scanned_vlm_ocr_needed = 0usize;

    // 1a. Ingest books from Phase 1 `core_manifest.parquet` (local containers or live BEP 3 slicing)
    if let Some(ref manifest_path) = args.manifest {
        let rows = read_core_manifest_parquet(manifest_path)?;
        let local_torrents = if let Some(ref tdir) = args.torrents_dir {
            load_torrents_by_v1_hash(tdir)?
        } else {
            HashMap::new()
        };
        let net_client = if !args.cold_peers.is_empty() || args.enable_dht {
            let mut cfg = if args.enable_dht {
                default_session_config()
            } else {
                loopback_session_config()
            };
            cfg.enable_dht = args.enable_dht;
            Some(HybridArchiveClient::new(
                args.output_dir.join("cas_scratch"),
                &cfg,
            )?)
        } else {
            None
        };

        let mut grouped: BTreeMap<String, Vec<CoreManifestRow>> = BTreeMap::new();
        for row in rows {
            let key = row
                .container
                .as_ref()
                .and_then(|c| c.v1_infohash.clone())
                .unwrap_or_else(|| "_unindexed".to_string());
            grouped.entry(key).or_default().push(row);
        }

        for (v1_key, batch_rows) in grouped {
            let mut local_vstream = if let (Some(meta), Some(ddir)) =
                (local_torrents.get(&v1_key), args.data_dir.as_deref())
            {
                VirtualTorrentStream::open(meta, ddir)
                    .ok()
                    .map(|vs| (meta.total_v1_stream_length, vs))
            } else {
                None
            };

            for row in batch_rows {
                let Some(ref container_rec) = row.container else {
                    if args.skip_missing {
                        skipped_count += 1;
                        continue;
                    }
                    bail!("work '{}' has no container offset record", row.title);
                };

                let raw_bytes = if let Some((total_len, ref mut vstream)) = local_vstream {
                    extract_and_verify_from_stream(vstream, total_len, container_rec)
                        .with_context(|| format!("local extraction failed for '{}'", row.title))?
                        .bytes
                } else if let Some(ref client) = net_client {
                    let mut req = FetchRequest::from_record(container_rec.clone());
                    req.cold_peers = args.cold_peers.clone();
                    req.auto_promote = false;
                    match client.fetch_or_promote(&req) {
                        Ok(out) => fs::read(&out.saved_path)?,
                        Err(err) if args.skip_missing => {
                            warn!(title = %row.title, error = %err, "skipping unreachable item");
                            skipped_count += 1;
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    }
                } else if args.skip_missing {
                    skipped_count += 1;
                    continue;
                } else {
                    bail!(
                        "no local payload or cold peer available for '{}' ({})",
                        row.title,
                        v1_key
                    );
                };

                match ingest_book_bytes(&raw_bytes, &row.format, &row.title) {
                    Ok(mut ingested) => {
                        // Enrich canonical metadata from curated Phase 1 manifest row
                        if !row.work_cluster_id.trim().is_empty() {
                            ingested.book.work_cluster_id = row.work_cluster_id.clone();
                        }
                        if ingested.book.metadata.language.is_none() {
                            ingested.book.metadata.language = row.language.clone();
                        }
                        if ingested.book.metadata.authors.is_empty() {
                            if let Some(ref a) = row.author {
                                ingested.book.metadata.authors.push(a.clone());
                            }
                        }
                        ingested.book.metadata.is_stem |= row.is_stem;
                        ingested.book.provenance.tier3_facsimile_infohash =
                            container_rec.v1_infohash.clone().or_else(|| container_rec.v2_infohash.clone());
                        ingested.book.finalize_edition_id()?;

                        if ingested.book.provenance.needs_vlm_ocr {
                            scanned_vlm_ocr_needed += 1;
                        }
                        for asset in &ingested.assets {
                            asset_pool.put_asset(asset)?;
                        }
                        ingested_books.push(IngestedEntry {
                            book: ingested.book,
                            oa_pdf_url: row.oa_pdf_url,
                        });
                    }
                    Err(err) if args.skip_missing => {
                        warn!(title = %row.title, format = %row.format, error = %err, "skipping unsupported/unreadable book");
                        skipped_count += 1;
                    }
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("failed canonical ingestion for '{}' ({})", row.title, row.format)
                        });
                    }
                }
            }
        }
    }

    // 1b. Ingest books directly from a local directory (`--input-dir`)
    if let Some(ref input_dir) = args.input_dir {
        let mut files: Vec<PathBuf> = WalkDir::new(input_dir)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .filter(|p| is_supported_canonical_input(p))
            .collect();
        files.sort();

        for path in files {
            match ingest_book_file(&path, None, None) {
                Ok(ingested) => {
                    if ingested.book.provenance.needs_vlm_ocr {
                        scanned_vlm_ocr_needed += 1;
                    }
                    for asset in &ingested.assets {
                        asset_pool.put_asset(asset)?;
                    }
                    // When ingesting pre-compiled `.rbk` books (e.g. emitted by `raivo-ocr-worker`),
                    // also carry over any referenced Tier 2 blobs from adjacent `tier2_assets/` pools.
                    if ingested.assets.is_empty() && !ingested.book.assets.is_empty() {
                        merge_adjacent_tier2_assets(&path, &ingested.book, &mut asset_pool);
                    }
                    ingested_books.push(IngestedEntry {
                        book: ingested.book,
                        oa_pdf_url: None,
                    });
                }
                Err(err) if args.skip_missing => {
                    warn!(path = %path.display(), error = %err, "skipping file during canonical ingestion");
                    skipped_count += 1;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed canonical ingestion for '{}'", path.display())
                    });
                }
            }
        }
    }

    if ingested_books.is_empty() {
        bail!("distill-rpk ingested 0 canonical books (skipped: {skipped_count})");
    }

    asset_pool.flush()?;

    // 2. Load optional Stage A/B external pinned codecs (`--dict-dir` / `--dict-file` / `--neural-model`)
    let mut codec_registry = CodecRegistry::new();
    if let Some(ref ddir) = args.dict_dir {
        let count = codec_registry
            .load_verified_from_dir(ddir, args.zstd_level)
            .with_context(|| {
                format!(
                    "failed loading pinned Stage A/B codecs from '{}'",
                    ddir.display()
                )
            })?;
        info!(dict_dir = %ddir.display(), loaded = count, "loaded verified Stage A/B pinned codecs");
    }
    let explicit_external_dict: Option<ExternalCodecDict> = if let Some(ref dpath) = args.dict_file
    {
        let dict_bytes = fs::read(dpath)
            .with_context(|| format!("failed reading --dict-file '{}'", dpath.display()))?;
        let cid = args.codec_id.clone().unwrap_or_else(|| {
            dpath
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("raivo-dict-custom-v1")
                .to_owned()
        });
        Some(ExternalCodecDict {
            codec_id: cid,
            dict_bytes,
        })
    } else {
        None
    };
    let explicit_external_neural: Option<ExternalNeuralCodec> =
        if let Some(ref mpath) = args.neural_model {
            let model_bytes = fs::read(mpath)
                .with_context(|| format!("failed reading --neural-model '{}'", mpath.display()))?;
            let model = Arc::new(
                RnlmModel::from_bytes(&model_bytes)
                    .with_context(|| format!("invalid .rnlm model '{}'", mpath.display()))?,
            );
            let cid = args.codec_id.clone().unwrap_or_else(|| {
                mpath
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("raivo-rwkv-int8-custom-v1")
                    .to_owned()
            });
            Some(ExternalNeuralCodec {
                codec_id: cid,
                model,
                chunk_size: args.neural_chunk_size,
            })
        } else {
            None
        };

    // 3. Bucket ingested books by thematic `(stem|prose, language)` shard with bounded byte size
    struct ShardBucket {
        shard_num: u32,
        current_bytes: u64,
    }
    let mut bucket_states: HashMap<String, ShardBucket> = HashMap::new();
    let mut shards: BTreeMap<String, Vec<IngestedEntry>> = BTreeMap::new();
    let mut shard_bucket_meta: HashMap<String, (String, String)> = HashMap::new();

    for entry in ingested_books {
        let theme = if entry.book.metadata.is_stem {
            "stem"
        } else {
            "prose"
        };
        let lang = sanitize_tag(entry.book.metadata.language.as_deref().unwrap_or("und"));
        let prefix = format!("rpk-{theme}-{lang}");
        let est_bytes = entry.book.provenance.source_byte_len.max(4_096);

        let st = bucket_states.entry(prefix.clone()).or_insert(ShardBucket {
            shard_num: 1,
            current_bytes: 0,
        });
        if st.current_bytes > 0 && st.current_bytes + est_bytes > args.collection_max_bytes {
            st.shard_num += 1;
            st.current_bytes = 0;
        }
        st.current_bytes += est_bytes;

        let shard_name = format!("{prefix}-{:04}", st.shard_num);
        shard_bucket_meta
            .entry(shard_name.clone())
            .or_insert_with(|| (lang.clone(), theme.to_owned()));
        shards.entry(shard_name).or_default().push(entry);
    }

    // 4. Build each piece-aligned `.rpk` shard, package into BitTorrent v2/hybrid `.torrent`,
    //    and index with `container-index::index_torrent` -> `ContainerOffsetRecord`s!
    let mut all_offset_records: Vec<ContainerOffsetRecord> = Vec::new();
    let mut all_manifest_entries: Vec<V2CollectionEntry> = Vec::new();
    let mut shard_summaries = Vec::new();

    let mut total_source_bytes = 0u64;
    let mut total_raw_rbk_bytes = 0u64;
    let mut total_solid_compressed_bytes = 0u64;
    let mut total_final_rpk_bytes = 0u64;
    let mut total_deltas = 0u64;
    let mut total_frames = 0u64;
    let mut total_neural_frames = 0u64;
    let mut total_neural_fallback_frames = 0u64;
    let mut total_books = 0u64;

    for (shard_name, entries) in shards {
        let (shard_lang, shard_domain) = shard_bucket_meta
            .get(&shard_name)
            .cloned()
            .unwrap_or_else(|| ("und".into(), "prose".into()));

        let external_neural = if let Some(ref explicit) = explicit_external_neural {
            Some(explicit.clone())
        } else if args.use_neural_ans {
            codec_registry
                .find_neural_for_bucket(&shard_lang, &shard_domain)
                .map(|c| ExternalNeuralCodec {
                    codec_id: c.codec_id.clone(),
                    model: Arc::clone(&c.model),
                    chunk_size: args.neural_chunk_size,
                })
        } else {
            None
        };

        let external_dict = if external_neural.is_some() {
            // Preserve an explicitly passed --dict-file as an optional ZstdDict fallback candidate.
            explicit_external_dict.clone()
        } else if let Some(ref explicit) = explicit_external_dict {
            Some(explicit.clone())
        } else {
            codec_registry
                .find_for_bucket(&shard_lang, &shard_domain)
                .map(|c| ExternalCodecDict {
                    codec_id: c.codec_id.clone(),
                    dict_bytes: c.dict_bytes.clone(),
                })
        };

        let oa_by_edition: HashMap<String, Option<String>> = entries
            .iter()
            .map(|e| (e.book.edition_id.clone(), e.oa_pdf_url.clone()))
            .collect();
        let is_stem_by_edition: HashMap<String, bool> = entries
            .iter()
            .map(|e| (e.book.edition_id.clone(), e.book.metadata.is_stem))
            .collect();
        let books: Vec<CanonicalBook> = entries.into_iter().map(|e| e.book).collect();

        let used_neural = external_neural.is_some();
        let rpk_filename = format!("{shard_name}.rpk");
        let rpk_path = packs_root.join(&rpk_filename);
        let build_opts = RpkBuildOptions {
            shard_name: shard_name.clone(),
            piece_length: args.piece_size,
            target_frame_pieces: 1,
            max_books_per_frame: args.max_books_per_frame,
            zstd_level: args.zstd_level,
            use_zstd_dict: args.use_zstd_dict,
            max_dict_bytes: corpus_pack::DEFAULT_MAX_DICT_BYTES,
            external_dict,
            external_neural,
            enable_edition_deltas: args.enable_edition_deltas,
        };

        let report =
            build_rpk_file_with_policy(&rpk_path, books, &build_opts, args.neural_fallback)
                .with_context(|| format!("failed building .rpk shard '{shard_name}'"))?;

        let dict_path_opt = if let Some(ref dict_bytes) = report.dictionary_bytes {
            let dp = packs_root.join(format!("{shard_name}.zdict"));
            write_dictionary_file(&dp, dict_bytes)?;
            Some(dp)
        } else {
            None
        };

        // Package `.rpk` into a BitTorrent v2/hybrid `.torrent` with EXACT matching `piece_size`!
        let created = create_torrent(
            &rpk_path,
            args.piece_size as i32,
            args.v2_only,
            vec![],
            format!("Raivo Archive Canonical Seekable Solid Pack (.rpk): {shard_name}"),
        )
        .with_context(|| format!("libtorrent failed packaging .rpk shard '{shard_name}'"))?;

        let torrent_path = torrents_out_dir.join(format!("{shard_name}.torrent"));
        fs::write(&torrent_path, &created.torrent_bytes)?;

        // Index the `.rpk` torrent with `container-index::index_torrent`!
        let tmeta = TorrentMeta::from_bytes(&created.torrent_bytes)?;
        let piece0_sha1_hex = tmeta.v1_pieces.first().map(hex::encode);
        let (records, idx_summary) = index_torrent(
            &tmeta,
            Some(&packs_root),
            &IndexOptions {
                inspect_containers: true,
                hash_payloads: false,
                require_containers: true,
                infer_md5_from_filename: false,
            },
        )?;
        all_offset_records.extend(records);

        let v1_ih_opt = (!created.v1_infohash.is_empty()).then(|| created.v1_infohash.clone());
        let st = &report.index.stats;
        total_source_bytes += st.total_source_bytes;
        total_raw_rbk_bytes += st.total_raw_rbk_bytes;
        total_solid_compressed_bytes += st.total_solid_compressed_bytes;
        total_final_rpk_bytes += st.final_rpk_bytes;
        total_deltas += u64::from(st.delta_book_count);
        total_frames += u64::from(st.frame_count);
        total_neural_frames += u64::from(st.neural_frame_count);
        total_neural_fallback_frames += u64::from(st.neural_fallback_frame_count);
        total_books += u64::from(st.book_count);

        for b in &report.index.books {
            all_manifest_entries.push(V2CollectionEntry {
                work_cluster_id: b.work_cluster_id.clone(),
                title: b.title.clone(),
                author: b.author.clone(),
                language: b.language.clone(),
                format: "rbk".to_owned(),
                is_stem: is_stem_by_edition
                    .get(&b.edition_id)
                    .copied()
                    .unwrap_or(false),
                file_sha256: b.rbk_sha256.clone(),
                file_md5: b.rbk_md5.clone(),
                bt2_merkle_root: b
                    .rbk_bt2_merkle_root
                    .clone()
                    .unwrap_or_else(|| b.rbk_sha256.clone()),
                byte_len: b.rbk_byte_len,
                collection_name: shard_name.clone(),
                collection_v1_infohash: v1_ih_opt.clone(),
                collection_v2_infohash: created.v2_infohash.clone(),
                collection_rel_path: format!("{rpk_filename}#{}.rbk", b.edition_id),
                collection_torrent_path: torrent_path.to_string_lossy().into_owned(),
                oa_pdf_url: oa_by_edition.get(&b.edition_id).cloned().flatten(),
            });
        }

        let compression_kind = if used_neural {
            "neural_ans"
        } else if report.index.dict_sha256.is_some() {
            "zstd_dict"
        } else {
            "zstd_solid"
        };

        info!(
            shard = %shard_name,
            compression = compression_kind,
            codec_id = ?report.index.codec_id,
            books = st.book_count,
            deltas = st.delta_book_count,
            frames = st.frame_count,
            neural_frames = st.neural_frame_count,
            neural_fallback_frames = st.neural_fallback_frame_count,
            rpk_records = idx_summary.rpk_records,
            raw_rbk_bytes = st.total_raw_rbk_bytes,
            rpk_bytes = st.final_rpk_bytes,
            piece_length = created.piece_length,
            "distilled piece-aligned .rpk swarm"
        );

        shard_summaries.push(serde_json::json!({
            "shard_name": shard_name,
            "rpk_path": rpk_path.to_string_lossy(),
            "torrent_path": torrent_path.to_string_lossy(),
            "compression": compression_kind,
            "codec_id": report.index.codec_id,
            "external_dict": report.index.dict_len == 0 && report.index.dict_sha256.is_some(),
            "dict_path": dict_path_opt.map(|p| p.to_string_lossy().into_owned()),
            "dict_sha256": report.index.dict_sha256,
            "v1_infohash": v1_ih_opt,
            "v2_infohash": created.v2_infohash,
            "piece0_sha1": piece0_sha1_hex,
            "piece_length": created.piece_length,
            "num_pieces": created.num_pieces,
            "books": st.book_count,
            "edition_deltas": st.delta_book_count,
            "solid_frames": st.frame_count,
            "neural_frames": st.neural_frame_count,
            "neural_fallback_frames": st.neural_fallback_frame_count,
            "source_bytes": st.total_source_bytes,
            "raw_rbk_bytes": st.total_raw_rbk_bytes,
            "solid_compressed_bytes": st.total_solid_compressed_bytes,
            "final_rpk_bytes": st.final_rpk_bytes,
        }));
    }

    let offsets_parquet_path = args.output_dir.join("rpk_container_offsets.parquet");
    let offset_rows_written = write_records_parquet(&offsets_parquet_path, &all_offset_records)?;

    let manifest_parquet_path = args.output_dir.join("rpk_collections_manifest.parquet");
    let manifest_rows_written =
        write_v2_manifest_parquet(&manifest_parquet_path, &all_manifest_entries)?;

    let pool_stats = asset_pool.stats();
    let ratio_vs_source = if total_final_rpk_bytes > 0 {
        (total_source_bytes as f64) / (total_final_rpk_bytes as f64)
    } else {
        0.0
    };
    let ratio_solid_vs_rbk = if total_solid_compressed_bytes > 0 {
        (total_raw_rbk_bytes as f64) / (total_solid_compressed_bytes as f64)
    } else {
        0.0
    };

    let summary = serde_json::json!({
        "libtorrent_version": libtorrent_bridge::version(),
        "books_distilled": total_books,
        "books_skipped": skipped_count,
        "edition_deltas_coded": total_deltas,
        "solid_frames_built": total_frames,
        "neural_frames_built": total_neural_frames,
        "neural_fallback_frames": total_neural_fallback_frames,
        "scanned_pdfs_flagged_for_vlm_ocr": scanned_vlm_ocr_needed,
        "rpk_shards_built": shard_summaries.len(),
        "rpk_offset_rows_written": offset_rows_written,
        "rpk_manifest_rows_written": manifest_rows_written,
        "total_source_bytes": total_source_bytes,
        "total_raw_rbk_bytes": total_raw_rbk_bytes,
        "total_solid_compressed_bytes": total_solid_compressed_bytes,
        "total_final_rpk_bytes": total_final_rpk_bytes,
        "solid_ratio_vs_rbk": (ratio_solid_vs_rbk * 100.0).round() / 100.0,
        "overall_ratio_vs_source": (ratio_vs_source * 100.0).round() / 100.0,
        "tier2_asset_pool": {
            "path": tier2_pool_dir.to_string_lossy(),
            "unique_assets": pool_stats.unique_assets,
            "duplicate_hits": pool_stats.duplicate_hits,
            "unique_bytes": pool_stats.unique_bytes,
            "dedup_bytes_saved": pool_stats.dedup_bytes_saved,
        },
        "rpk_container_offsets_parquet": offsets_parquet_path.to_string_lossy(),
        "rpk_collections_manifest_parquet": manifest_parquet_path.to_string_lossy(),
        "shards": shard_summaries,
    });

    let summary_path = args.output_dir.join("rpk_distill_summary.json");
    fs::write(&summary_path, serde_json::to_string_pretty(&summary)? + "\n")?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

pub(crate) fn is_supported_canonical_input(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.ends_with(".rbk")
        || lower.ends_with(".rbook")
        || lower.ends_with(".epub")
        || lower.ends_with(".fb2")
        || lower.ends_with(".fb2.zip")
        || lower.ends_with(".pdf")
        || lower.ends_with(".txt")
        || lower.ends_with(".md")
        || lower.ends_with(".markdown")
        || lower.ends_with(".json")
        || lower.ends_with(".jsonl")
}

fn merge_adjacent_tier2_assets(
    book_path: &Path,
    book: &CanonicalBook,
    dest_pool: &mut GlobalAssetPool,
) {
    let mut candidate_dirs = Vec::new();
    if let Some(parent) = book_path.parent() {
        candidate_dirs.push(parent.join("tier2_assets"));
        if let Some(grandparent) = parent.parent() {
            candidate_dirs.push(grandparent.join("tier2_assets"));
        }
    }
    for pool_dir in candidate_dirs {
        if !pool_dir.join("asset_index.json").is_file() {
            continue;
        }
        let Ok(src_pool) = GlobalAssetPool::open(&pool_dir) else {
            continue;
        };
        for meta in &book.assets {
            if let Ok(Some(blob)) = src_pool.get_asset(&meta.sha256) {
                let extracted = canonical_ir::ExtractedAsset {
                    meta: meta.clone(),
                    bytes: blob.bytes,
                };
                let _ = dest_pool.put_asset(&extracted);
            }
        }
    }
}
