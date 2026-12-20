//! Parquet reader for Phase 1's `core_manifest.parquet` and ZSTD Parquet writer
//! for Phase 2's `v2_collections_manifest.parquet`.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use archive_schema::{CompressionFlag, ContainerOffsetRecord, ContainerType};
use arrow_array::builder::{BooleanBuilder, StringBuilder, UInt64Builder};
use arrow_array::{
    Array, BinaryArray, BooleanArray, Int64Array, RecordBatch, StringArray, UInt16Array,
    UInt32Array, UInt64Array, UInt8Array,
};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;
use serde::{Deserialize, Serialize};

/// A Phase 1 Core Library entry loaded from `core_manifest.parquet`.
#[derive(Debug, Clone)]
pub struct CoreManifestRow {
    pub work_cluster_id: String,
    pub title: String,
    pub author: Option<String>,
    pub language: Option<String>,
    pub format: String,
    pub is_stem: bool,
    pub oa_pdf_url: Option<String>,
    pub container: Option<ContainerOffsetRecord>,
}

/// Output row written to `v2_collections_manifest.parquet` after rolling extraction
/// and `libtorrent-rasterbar` BitTorrent v2 / hybrid collection packaging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct V2CollectionEntry {
    pub work_cluster_id: String,
    pub title: String,
    pub author: Option<String>,
    pub language: Option<String>,
    pub format: String,
    pub is_stem: bool,
    pub file_sha256: String,
    pub file_md5: String,
    pub bt2_merkle_root: String,
    pub byte_len: u64,
    pub collection_name: String,
    pub collection_v1_infohash: Option<String>,
    pub collection_v2_infohash: String,
    pub collection_rel_path: String,
    pub collection_torrent_path: String,
    pub oa_pdf_url: Option<String>,
}

/// Reads Phase 1's `core_manifest.parquet` (produced by DuckDB `distill-catalog`).
pub fn read_core_manifest_parquet(path: &Path) -> Result<Vec<CoreManifestRow>> {
    let file = File::open(path)
        .with_context(|| format!("failed to open core_manifest.parquet at '{}'", path.display()))?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)?.build()?;
    let mut rows = Vec::new();

    for batch_res in reader {
        let batch = batch_res?;
        let schema = batch.schema();
        let col_idx = |name: &str| -> Result<usize> {
            schema
                .index_of(name)
                .with_context(|| format!("missing expected column '{name}' in core_manifest.parquet"))
        };

        let work_cluster_id = col_str(&batch, col_idx("work_cluster_id")?)?;
        let title = col_str(&batch, col_idx("title")?)?;
        let author = col_str(&batch, col_idx("author")?)?;
        let language = col_str(&batch, col_idx("language")?)?;
        let format = col_str(&batch, col_idx("format")?)?;
        let filesize_arr = batch.column(col_idx("filesize")?);
        let is_stem = col_bool(&batch, col_idx("is_stem")?)?;
        let oa_pdf_url = col_str(&batch, col_idx("oa_pdf_url")?)?;
        let has_container = col_bool(&batch, col_idx("has_container_offset")?)?;

        let file_sha256 = col_str(&batch, col_idx("file_sha256")?)?;
        let file_md5 = col_str(&batch, col_idx("file_md5")?)?;
        let bt2_merkle_root = col_str(&batch, col_idx("bt2_merkle_root")?)?;
        let v1_infohash = col_str(&batch, col_idx("v1_infohash")?)?;
        let v2_infohash = col_str(&batch, col_idx("v2_infohash")?)?;
        let torrent_name = col_str(&batch, col_idx("torrent_name")?)?;
        let torrent_file_index = col_u32(&batch, col_idx("torrent_file_index")?)?;
        let torrent_file_path = col_str(&batch, col_idx("torrent_file_path")?)?;
        let inner_path = col_str(&batch, col_idx("inner_path")?)?;
        let container_type = col_u8(&batch, col_idx("container_type")?)?;
        let piece_length = col_u32(&batch, col_idx("piece_length")?)?;
        let torrent_total_length = schema
            .index_of("torrent_total_length")
            .ok()
            .map(|i| col_u64(&batch, i))
            .transpose()?;
        let start_piece = col_u32(&batch, col_idx("start_piece")?)?;
        let end_piece = col_u32(&batch, col_idx("end_piece")?)?;
        let piece_sha1_blob = col_bin(&batch, col_idx("piece_sha1_blob")?)?;
        let global_byte_offset = col_u64(&batch, col_idx("global_byte_offset")?)?;
        let intra_piece_offset = col_u32(&batch, col_idx("intra_piece_offset")?)?;
        let container_byte_offset = col_u64(&batch, col_idx("container_byte_offset")?)?;
        let byte_length = col_u64(&batch, col_idx("byte_length")?)?;
        let uncompressed_length = col_u64(&batch, col_idx("uncompressed_length")?)?;
        let compression_flag = col_u8(&batch, col_idx("compression_flag")?)?;
        let raw_compression_method = col_u16(&batch, col_idx("raw_compression_method")?)?;
        let crc32 = col_u32(&batch, col_idx("crc32")?)?;

        for row in 0..batch.num_rows() {
            let fs_val = read_int_as_u64(filesize_arr.as_ref(), row)?;
            let container = if !has_container.is_null(row) && has_container.value(row) {
                let blob = if piece_sha1_blob.is_null(row) {
                    &[][..]
                } else {
                    piece_sha1_blob.value(row)
                };
                if !blob.len().is_multiple_of(20) {
                    bail!("corrupt piece_sha1_blob length {} at row {row}", blob.len());
                }
                let piece_sha1_list = blob.as_chunks::<20>().0.to_vec();

                Some(ContainerOffsetRecord {
                    file_sha256: opt_str(file_sha256, row),
                    file_md5: opt_str(file_md5, row),
                    bt2_merkle_root: opt_str(bt2_merkle_root, row),
                    v1_infohash: opt_str(v1_infohash, row),
                    v2_infohash: opt_str(v2_infohash, row),
                    torrent_name: opt_str(torrent_name, row).unwrap_or_default(),
                    torrent_file_index: opt_u32(torrent_file_index, row).unwrap_or(0),
                    torrent_file_path: opt_str(torrent_file_path, row).unwrap_or_default(),
                    inner_path: opt_str(inner_path, row),
                    container_type: ContainerType::try_from_u8(
                        opt_u8(container_type, row).unwrap_or(0),
                    )?,
                    piece_length: opt_u32(piece_length, row).unwrap_or(0),
                    torrent_total_length: torrent_total_length
                        .and_then(|arr| opt_u64(arr, row))
                        .unwrap_or(0),
                    start_piece: opt_u32(start_piece, row).unwrap_or(0),
                    end_piece: opt_u32(end_piece, row).unwrap_or(0),
                    piece_sha1_list,
                    global_byte_offset: opt_u64(global_byte_offset, row).unwrap_or(0),
                    intra_piece_offset: opt_u32(intra_piece_offset, row).unwrap_or(0),
                    container_byte_offset: opt_u64(container_byte_offset, row).unwrap_or(0),
                    byte_length: opt_u64(byte_length, row).unwrap_or(fs_val),
                    uncompressed_length: opt_u64(uncompressed_length, row).unwrap_or(fs_val),
                    compression_flag: CompressionFlag::try_from_u8(
                        opt_u8(compression_flag, row).unwrap_or(0),
                    )?,
                    raw_compression_method: opt_u16(raw_compression_method, row).unwrap_or(0),
                    crc32: opt_u32(crc32, row),
                    local_header_offset: None,
                })
            } else {
                None
            };

            rows.push(CoreManifestRow {
                work_cluster_id: opt_str(work_cluster_id, row).unwrap_or_default(),
                title: opt_str(title, row).unwrap_or_default(),
                author: opt_str(author, row),
                language: opt_str(language, row),
                format: opt_str(format, row).unwrap_or_else(|| "bin".to_string()),
                is_stem: !is_stem.is_null(row) && is_stem.value(row),
                oa_pdf_url: opt_str(oa_pdf_url, row),
                container,
            });
        }
    }

    Ok(rows)
}

/// Writes `v2_collections_manifest.parquet` with ZSTD compression.
pub fn write_v2_manifest_parquet(path: &Path, entries: &[V2CollectionEntry]) -> Result<u64> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("work_cluster_id", DataType::Utf8, false),
        Field::new("title", DataType::Utf8, false),
        Field::new("author", DataType::Utf8, true),
        Field::new("language", DataType::Utf8, true),
        Field::new("format", DataType::Utf8, false),
        Field::new("is_stem", DataType::Boolean, false),
        Field::new("file_sha256", DataType::Utf8, false),
        Field::new("file_md5", DataType::Utf8, false),
        Field::new("bt2_merkle_root", DataType::Utf8, false),
        Field::new("byte_len", DataType::UInt64, false),
        Field::new("collection_name", DataType::Utf8, false),
        Field::new("collection_v1_infohash", DataType::Utf8, true),
        Field::new("collection_v2_infohash", DataType::Utf8, false),
        Field::new("collection_rel_path", DataType::Utf8, false),
        Field::new("collection_torrent_path", DataType::Utf8, false),
        Field::new("oa_pdf_url", DataType::Utf8, true),
    ]));

    let n = entries.len();
    let mut work_cluster_id = StringBuilder::with_capacity(n, n * 24);
    let mut title = StringBuilder::with_capacity(n, n * 48);
    let mut author = StringBuilder::with_capacity(n, n * 32);
    let mut language = StringBuilder::with_capacity(n, n * 4);
    let mut format = StringBuilder::with_capacity(n, n * 8);
    let mut is_stem = BooleanBuilder::with_capacity(n);
    let mut file_sha256 = StringBuilder::with_capacity(n, n * 64);
    let mut file_md5 = StringBuilder::with_capacity(n, n * 32);
    let mut bt2_merkle_root = StringBuilder::with_capacity(n, n * 64);
    let mut byte_len = UInt64Builder::with_capacity(n);
    let mut collection_name = StringBuilder::with_capacity(n, n * 24);
    let mut collection_v1_infohash = StringBuilder::with_capacity(n, n * 40);
    let mut collection_v2_infohash = StringBuilder::with_capacity(n, n * 64);
    let mut collection_rel_path = StringBuilder::with_capacity(n, n * 72);
    let mut collection_torrent_path = StringBuilder::with_capacity(n, n * 72);
    let mut oa_pdf_url = StringBuilder::with_capacity(n, n * 64);

    for e in entries {
        work_cluster_id.append_value(&e.work_cluster_id);
        title.append_value(&e.title);
        author.append_option(e.author.as_deref());
        language.append_option(e.language.as_deref());
        format.append_value(&e.format);
        is_stem.append_value(e.is_stem);
        file_sha256.append_value(&e.file_sha256);
        file_md5.append_value(&e.file_md5);
        bt2_merkle_root.append_value(&e.bt2_merkle_root);
        byte_len.append_value(e.byte_len);
        collection_name.append_value(&e.collection_name);
        collection_v1_infohash.append_option(e.collection_v1_infohash.as_deref());
        collection_v2_infohash.append_value(&e.collection_v2_infohash);
        collection_rel_path.append_value(&e.collection_rel_path);
        collection_torrent_path.append_value(&e.collection_torrent_path);
        oa_pdf_url.append_option(e.oa_pdf_url.as_deref());
    }

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(work_cluster_id.finish()),
            Arc::new(title.finish()),
            Arc::new(author.finish()),
            Arc::new(language.finish()),
            Arc::new(format.finish()),
            Arc::new(is_stem.finish()),
            Arc::new(file_sha256.finish()),
            Arc::new(file_md5.finish()),
            Arc::new(bt2_merkle_root.finish()),
            Arc::new(byte_len.finish()),
            Arc::new(collection_name.finish()),
            Arc::new(collection_v1_infohash.finish()),
            Arc::new(collection_v2_infohash.finish()),
            Arc::new(collection_rel_path.finish()),
            Arc::new(collection_torrent_path.finish()),
            Arc::new(oa_pdf_url.finish()),
        ],
    )?;

    let file = File::create(path)?;
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(3)?))
        .build();
    let mut writer = ArrowWriter::try_new(file, schema, Some(props))?;
    writer.write(&batch)?;
    writer.close()?;
    Ok(entries.len() as u64)
}

fn col_str(batch: &RecordBatch, i: usize) -> Result<&StringArray> {
    batch
        .column(i)
        .as_any()
        .downcast_ref::<StringArray>()
        .with_context(|| format!("column {i} is not Utf8"))
}

fn col_bool(batch: &RecordBatch, i: usize) -> Result<&BooleanArray> {
    batch
        .column(i)
        .as_any()
        .downcast_ref::<BooleanArray>()
        .with_context(|| format!("column {i} is not Boolean"))
}

fn col_u8(batch: &RecordBatch, i: usize) -> Result<&UInt8Array> {
    batch
        .column(i)
        .as_any()
        .downcast_ref::<UInt8Array>()
        .with_context(|| format!("column {i} is not UInt8"))
}

fn col_u16(batch: &RecordBatch, i: usize) -> Result<&UInt16Array> {
    batch
        .column(i)
        .as_any()
        .downcast_ref::<UInt16Array>()
        .with_context(|| format!("column {i} is not UInt16"))
}

fn col_u32(batch: &RecordBatch, i: usize) -> Result<&UInt32Array> {
    batch
        .column(i)
        .as_any()
        .downcast_ref::<UInt32Array>()
        .with_context(|| format!("column {i} is not UInt32"))
}

fn col_u64(batch: &RecordBatch, i: usize) -> Result<&UInt64Array> {
    batch
        .column(i)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .with_context(|| format!("column {i} is not UInt64"))
}

fn col_bin(batch: &RecordBatch, i: usize) -> Result<&BinaryArray> {
    batch
        .column(i)
        .as_any()
        .downcast_ref::<BinaryArray>()
        .with_context(|| format!("column {i} is not Binary"))
}

fn read_int_as_u64(col: &dyn Array, row: usize) -> Result<u64> {
    if col.is_null(row) {
        return Ok(0);
    }
    if let Some(a) = col.as_any().downcast_ref::<Int64Array>() {
        return Ok(a.value(row).max(0) as u64);
    }
    if let Some(a) = col.as_any().downcast_ref::<UInt64Array>() {
        return Ok(a.value(row));
    }
    bail!("filesize column has unsupported Arrow type {:?}", col.data_type())
}

fn opt_str(arr: &StringArray, row: usize) -> Option<String> {
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row).to_string())
    }
}

fn opt_u8(arr: &UInt8Array, row: usize) -> Option<u8> {
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row))
    }
}

fn opt_u16(arr: &UInt16Array, row: usize) -> Option<u16> {
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row))
    }
}

fn opt_u32(arr: &UInt32Array, row: usize) -> Option<u32> {
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row))
    }
}

fn opt_u64(arr: &UInt64Array, row: usize) -> Option<u64> {
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row))
    }
}
