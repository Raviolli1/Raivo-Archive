//! Parquet ingestion adapter reading Phase 1's `core_manifest.parquet` (and
//! optionally enriching with Phase 2's `v2_collections_manifest.parquet`) into
//! [`CatalogDocument`] rows ready for Tantivy and SQLite FTS5 indexing.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result};
use arrow_array::{
    Array, BinaryArray, BooleanArray, Float64Array, Int32Array, Int64Array, RecordBatch,
    StringArray, UInt16Array, UInt32Array, UInt64Array, UInt8Array,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use tantivy_p2p_vfs::CatalogDocument;

struct V2Enrichment {
    bt2_merkle_root: String,
    collection_name: String,
    collection_v2_infohash: String,
    collection_rel_path: String,
}

/// Loads [`CatalogDocument`] entries from Phase 1's `core_manifest.parquet`,
/// optionally joining Phase 2's `v2_collections_manifest.parquet` by `file_sha256`.
pub fn load_documents_from_parquet(
    core_manifest_path: &Path,
    v2_manifest_path: Option<&Path>,
) -> Result<Vec<CatalogDocument>> {
    let v2_map = if let Some(v2p) = v2_manifest_path {
        load_v2_enrichment(v2p)?
    } else {
        HashMap::new()
    };

    let file = File::open(core_manifest_path).with_context(|| {
        format!(
            "failed to open core_manifest.parquet at '{}'",
            core_manifest_path.display()
        )
    })?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)?.build()?;
    let mut docs = Vec::new();

    for batch_res in reader {
        let batch = batch_res?;
        let schema = batch.schema();
        let idx = |name: &str| schema.index_of(name).ok();

        let c_wid = idx("work_cluster_id");
        let c_title = idx("title");
        let c_author = idx("author");
        let c_isbn13 = idx("isbn13");
        let c_doi = idx("doi");
        let c_lang = idx("language");
        let c_fmt = idx("format");
        let c_year = idx("year");
        let c_stem = idx("is_stem");
        let c_fsize = idx("filesize");
        let c_demand = idx("demand_score");
        let c_sha256 = idx("file_sha256");
        let c_md5 = idx("file_md5");
        let c_bt2 = idx("bt2_merkle_root");
        let c_v1 = idx("v1_infohash");
        let c_v2 = idx("v2_infohash");
        let c_col = idx("collection");
        let c_oa = idx("oa_pdf_url");

        // Optional Cold Tier container slice fields embedded into `retrieval_json`.
        let c_has_off = idx("has_container_offset");
        let c_tname = idx("torrent_name");
        let c_tpath = idx("torrent_file_path");
        let c_inner = idx("inner_path");
        let c_ctype = idx("container_type");
        let c_plen = idx("piece_length");
        let c_ttotal = idx("torrent_total_length");
        let c_spiece = idx("start_piece");
        let c_epiece = idx("end_piece");
        let c_blob = idx("piece_sha1_blob");
        let c_goff = idx("global_byte_offset");
        let c_intra = idx("intra_piece_offset");
        let c_blen = idx("byte_length");
        let c_ulen = idx("uncompressed_length");
        let c_cflag = idx("compression_flag");
        let c_rmeth = idx("raw_compression_method");
        let c_crc = idx("crc32");

        for row in 0..batch.num_rows() {
            let file_sha256 = opt_str_col(&batch, c_sha256, row);
            let enrich = file_sha256
                .as_deref()
                .and_then(|s| v2_map.get(&s.to_ascii_lowercase()));

            let bt2_merkle_root = enrich
                .map(|e| e.bt2_merkle_root.clone())
                .or_else(|| opt_str_col(&batch, c_bt2, row));
            let v2_infohash = enrich
                .map(|e| e.collection_v2_infohash.clone())
                .or_else(|| opt_str_col(&batch, c_v2, row));
            let collection_name = enrich
                .map(|e| e.collection_name.clone())
                .or_else(|| opt_str_col(&batch, c_col, row));

            let has_cold = opt_bool_col(&batch, c_has_off, row).unwrap_or(false);
            let retrieval_json = if has_cold || enrich.is_some() {
                let mut obj = serde_json::Map::new();
                if has_cold {
                    if let Some(v) = opt_str_col(&batch, c_tname, row) {
                        obj.insert("torrent_name".into(), v.into());
                    }
                    if let Some(v) = opt_str_col(&batch, c_tpath, row) {
                        obj.insert("torrent_file_path".into(), v.into());
                    }
                    if let Some(v) = opt_str_col(&batch, c_inner, row) {
                        obj.insert("inner_path".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_ctype, row) {
                        obj.insert("container_type".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_plen, row) {
                        obj.insert("piece_length".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_ttotal, row) {
                        obj.insert("torrent_total_length".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_spiece, row) {
                        obj.insert("start_piece".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_epiece, row) {
                        obj.insert("end_piece".into(), v.into());
                    }
                    if let Some(blob) = opt_bin_col(&batch, c_blob, row) {
                        obj.insert("piece_sha1_hex".into(), hex::encode(blob).into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_goff, row) {
                        obj.insert("global_byte_offset".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_intra, row) {
                        obj.insert("intra_piece_offset".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_blen, row) {
                        obj.insert("byte_length".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_ulen, row) {
                        obj.insert("uncompressed_length".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_cflag, row) {
                        obj.insert("compression_flag".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_rmeth, row) {
                        obj.insert("raw_compression_method".into(), v.into());
                    }
                    if let Some(v) = opt_u64_col(&batch, c_crc, row) {
                        obj.insert("crc32".into(), v.into());
                    }
                }
                if let Some(e) = enrich {
                    obj.insert("v2_collection_rel_path".into(), e.collection_rel_path.clone().into());
                }
                Some(serde_json::Value::Object(obj).to_string())
            } else {
                None
            };

            docs.push(CatalogDocument {
                work_cluster_id: opt_str_col(&batch, c_wid, row).unwrap_or_default(),
                title: opt_str_col(&batch, c_title, row).unwrap_or_default(),
                author: opt_str_col(&batch, c_author, row),
                isbn13: opt_str_col(&batch, c_isbn13, row),
                doi: opt_str_col(&batch, c_doi, row),
                language: opt_str_col(&batch, c_lang, row),
                format: opt_str_col(&batch, c_fmt, row).unwrap_or_else(|| "unknown".into()),
                year: opt_i64_col(&batch, c_year, row),
                is_stem: opt_bool_col(&batch, c_stem, row).unwrap_or(false),
                filesize: opt_u64_col(&batch, c_fsize, row).unwrap_or(0),
                demand_score: opt_f64_col(&batch, c_demand, row).unwrap_or(0.0),
                file_sha256,
                file_md5: opt_str_col(&batch, c_md5, row),
                bt2_merkle_root,
                v1_infohash: opt_str_col(&batch, c_v1, row),
                v2_infohash,
                collection_name,
                oa_pdf_url: opt_str_col(&batch, c_oa, row),
                retrieval_json,
            });
        }
    }

    Ok(docs)
}

fn load_v2_enrichment(path: &Path) -> Result<HashMap<String, V2Enrichment>> {
    let file = File::open(path).with_context(|| {
        format!(
            "failed to open v2_collections_manifest.parquet at '{}'",
            path.display()
        )
    })?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)?.build()?;
    let mut map = HashMap::new();
    for batch_res in reader {
        let batch = batch_res?;
        let schema = batch.schema();
        let c_sha = schema.index_of("file_sha256").ok();
        let c_bt2 = schema.index_of("bt2_merkle_root").ok();
        let c_cname = schema.index_of("collection_name").ok();
        let c_cv2 = schema.index_of("collection_v2_infohash").ok();
        let c_rel = schema.index_of("collection_rel_path").ok();

        for row in 0..batch.num_rows() {
            let (Some(sha), Some(bt2), Some(cname), Some(cv2), Some(rel)) = (
                opt_str_col(&batch, c_sha, row),
                opt_str_col(&batch, c_bt2, row),
                opt_str_col(&batch, c_cname, row),
                opt_str_col(&batch, c_cv2, row),
                opt_str_col(&batch, c_rel, row),
            ) else {
                continue;
            };
            map.insert(
                sha.to_ascii_lowercase(),
                V2Enrichment {
                    bt2_merkle_root: bt2,
                    collection_name: cname,
                    collection_v2_infohash: cv2,
                    collection_rel_path: rel,
                },
            );
        }
    }
    Ok(map)
}

fn opt_str_col(batch: &RecordBatch, col: Option<usize>, row: usize) -> Option<String> {
    let arr = batch.column(col?).as_any().downcast_ref::<StringArray>()?;
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row).to_string())
    }
}

fn opt_bool_col(batch: &RecordBatch, col: Option<usize>, row: usize) -> Option<bool> {
    let arr = batch.column(col?).as_any().downcast_ref::<BooleanArray>()?;
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row))
    }
}

fn opt_f64_col(batch: &RecordBatch, col: Option<usize>, row: usize) -> Option<f64> {
    let arr = batch.column(col?).as_any().downcast_ref::<Float64Array>()?;
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row))
    }
}

fn opt_bin_col(batch: &RecordBatch, col: Option<usize>, row: usize) -> Option<&[u8]> {
    let arr = batch.column(col?).as_any().downcast_ref::<BinaryArray>()?;
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row))
    }
}

fn opt_i64_col(batch: &RecordBatch, col: Option<usize>, row: usize) -> Option<i64> {
    let c = batch.column(col?);
    if c.is_null(row) {
        return None;
    }
    if let Some(a) = c.as_any().downcast_ref::<Int64Array>() {
        return Some(a.value(row));
    }
    if let Some(a) = c.as_any().downcast_ref::<Int32Array>() {
        return Some(a.value(row) as i64);
    }
    if let Some(a) = c.as_any().downcast_ref::<UInt32Array>() {
        return Some(a.value(row) as i64);
    }
    if let Some(a) = c.as_any().downcast_ref::<UInt64Array>() {
        return Some(a.value(row) as i64);
    }
    None
}

fn opt_u64_col(batch: &RecordBatch, col: Option<usize>, row: usize) -> Option<u64> {
    let c = batch.column(col?);
    if c.is_null(row) {
        return None;
    }
    if let Some(a) = c.as_any().downcast_ref::<UInt64Array>() {
        return Some(a.value(row));
    }
    if let Some(a) = c.as_any().downcast_ref::<UInt32Array>() {
        return Some(a.value(row) as u64);
    }
    if let Some(a) = c.as_any().downcast_ref::<UInt16Array>() {
        return Some(a.value(row) as u64);
    }
    if let Some(a) = c.as_any().downcast_ref::<UInt8Array>() {
        return Some(a.value(row) as u64);
    }
    if let Some(a) = c.as_any().downcast_ref::<Int64Array>() {
        return Some(a.value(row).max(0) as u64);
    }
    if let Some(a) = c.as_any().downcast_ref::<Int32Array>() {
        return Some(a.value(row).max(0) as u64);
    }
    None
}
