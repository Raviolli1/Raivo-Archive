//! Apache Parquet (ZSTD) and JSONL serialization for [`ContainerOffsetRecord`].
//!
//! `piece_sha1_list` is stored as a compact `Binary` column (`piece_sha1_blob`)
//! containing `20 * (end_piece - start_piece + 1)` raw bytes so DuckDB, PyArrow,
//! Rust, and C++ (`libtorrent-rasterbar`) can all read it natively with zero
//! nested-list overhead.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use archive_schema::{
    CompressionFlag, ContainerOffsetRecord, ContainerType, SchemaError,
    CONTAINER_OFFSET_SCHEMA_VERSION,
};
use arrow_array::builder::{
    BinaryBuilder, StringBuilder, UInt16Builder, UInt32Builder, UInt64Builder, UInt8Builder,
};
use arrow_array::{
    Array, BinaryArray, RecordBatch, StringArray, UInt16Array, UInt32Array, UInt64Array, UInt8Array,
};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParquetIoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Arrow error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
    #[error("Parquet error: {0}")]
    Parquet(#[from] parquet::errors::ParquetError),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("schema decode error: {0}")]
    Schema(#[from] SchemaError),
    #[error("corrupt piece_sha1_blob length {0}: not a multiple of 20 bytes")]
    InvalidPieceHashBlob(usize),
    #[error("parquet schema mismatch: {0}")]
    SchemaMismatch(String),
}

/// Returns the canonical Arrow schema for `container_offsets.parquet`.
pub fn container_offset_arrow_schema() -> Arc<Schema> {
    let mut metadata = std::collections::HashMap::new();
    metadata.insert(
        "schema_version".to_string(),
        CONTAINER_OFFSET_SCHEMA_VERSION.to_string(),
    );

    Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("file_sha256", DataType::Utf8, true),
            Field::new("file_md5", DataType::Utf8, true),
            Field::new("bt2_merkle_root", DataType::Utf8, true),
            Field::new("v1_infohash", DataType::Utf8, true),
            Field::new("v2_infohash", DataType::Utf8, true),
            Field::new("torrent_name", DataType::Utf8, false),
            Field::new("torrent_file_index", DataType::UInt32, false),
            Field::new("torrent_file_path", DataType::Utf8, false),
            Field::new("inner_path", DataType::Utf8, true),
            Field::new("container_type", DataType::UInt8, false),
            Field::new("piece_length", DataType::UInt32, false),
            Field::new("torrent_total_length", DataType::UInt64, false),
            Field::new("start_piece", DataType::UInt32, false),
            Field::new("end_piece", DataType::UInt32, false),
            Field::new("piece_sha1_blob", DataType::Binary, false),
            Field::new("global_byte_offset", DataType::UInt64, false),
            Field::new("intra_piece_offset", DataType::UInt32, false),
            Field::new("container_byte_offset", DataType::UInt64, false),
            Field::new("byte_length", DataType::UInt64, false),
            Field::new("uncompressed_length", DataType::UInt64, false),
            Field::new("compression_flag", DataType::UInt8, false),
            Field::new("raw_compression_method", DataType::UInt16, false),
            Field::new("crc32", DataType::UInt32, true),
            Field::new("local_header_offset", DataType::UInt64, true),
        ],
        metadata,
    ))
}

/// Converts a slice of [`ContainerOffsetRecord`] into an Arrow [`RecordBatch`].
pub fn records_to_batch(records: &[ContainerOffsetRecord]) -> Result<RecordBatch, ParquetIoError> {
    let schema = container_offset_arrow_schema();
    let n = records.len();

    let mut file_sha256 = StringBuilder::with_capacity(n, n * 64);
    let mut file_md5 = StringBuilder::with_capacity(n, n * 32);
    let mut bt2_merkle_root = StringBuilder::with_capacity(n, n * 64);
    let mut v1_infohash = StringBuilder::with_capacity(n, n * 40);
    let mut v2_infohash = StringBuilder::with_capacity(n, n * 64);
    let mut torrent_name = StringBuilder::with_capacity(n, n * 32);
    let mut torrent_file_index = UInt32Builder::with_capacity(n);
    let mut torrent_file_path = StringBuilder::with_capacity(n, n * 64);
    let mut inner_path = StringBuilder::with_capacity(n, n * 64);
    let mut container_type = UInt8Builder::with_capacity(n);
    let mut piece_length = UInt32Builder::with_capacity(n);
    let mut torrent_total_length = UInt64Builder::with_capacity(n);
    let mut start_piece = UInt32Builder::with_capacity(n);
    let mut end_piece = UInt32Builder::with_capacity(n);
    let mut piece_sha1_blob = BinaryBuilder::with_capacity(n, n * 40);
    let mut global_byte_offset = UInt64Builder::with_capacity(n);
    let mut intra_piece_offset = UInt32Builder::with_capacity(n);
    let mut container_byte_offset = UInt64Builder::with_capacity(n);
    let mut byte_length = UInt64Builder::with_capacity(n);
    let mut uncompressed_length = UInt64Builder::with_capacity(n);
    let mut compression_flag = UInt8Builder::with_capacity(n);
    let mut raw_compression_method = UInt16Builder::with_capacity(n);
    let mut crc32 = UInt32Builder::with_capacity(n);
    let mut local_header_offset = UInt64Builder::with_capacity(n);

    let mut blob_scratch = Vec::new();
    for r in records {
        file_sha256.append_option(r.file_sha256.as_deref());
        file_md5.append_option(r.file_md5.as_deref());
        bt2_merkle_root.append_option(r.bt2_merkle_root.as_deref());
        v1_infohash.append_option(r.v1_infohash.as_deref());
        v2_infohash.append_option(r.v2_infohash.as_deref());
        torrent_name.append_value(&r.torrent_name);
        torrent_file_index.append_value(r.torrent_file_index);
        torrent_file_path.append_value(&r.torrent_file_path);
        inner_path.append_option(r.inner_path.as_deref());
        container_type.append_value(r.container_type.as_u8());
        piece_length.append_value(r.piece_length);
        torrent_total_length.append_value(r.torrent_total_length);
        start_piece.append_value(r.start_piece);
        end_piece.append_value(r.end_piece);

        blob_scratch.clear();
        blob_scratch.reserve(r.piece_sha1_list.len() * 20);
        for hash in &r.piece_sha1_list {
            blob_scratch.extend_from_slice(hash);
        }
        piece_sha1_blob.append_value(&blob_scratch);

        global_byte_offset.append_value(r.global_byte_offset);
        intra_piece_offset.append_value(r.intra_piece_offset);
        container_byte_offset.append_value(r.container_byte_offset);
        byte_length.append_value(r.byte_length);
        uncompressed_length.append_value(r.uncompressed_length);
        compression_flag.append_value(r.compression_flag.as_u8());
        raw_compression_method.append_value(r.raw_compression_method);
        crc32.append_option(r.crc32);
        local_header_offset.append_option(r.local_header_offset);
    }

    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(file_sha256.finish()),
            Arc::new(file_md5.finish()),
            Arc::new(bt2_merkle_root.finish()),
            Arc::new(v1_infohash.finish()),
            Arc::new(v2_infohash.finish()),
            Arc::new(torrent_name.finish()),
            Arc::new(torrent_file_index.finish()),
            Arc::new(torrent_file_path.finish()),
            Arc::new(inner_path.finish()),
            Arc::new(container_type.finish()),
            Arc::new(piece_length.finish()),
            Arc::new(torrent_total_length.finish()),
            Arc::new(start_piece.finish()),
            Arc::new(end_piece.finish()),
            Arc::new(piece_sha1_blob.finish()),
            Arc::new(global_byte_offset.finish()),
            Arc::new(intra_piece_offset.finish()),
            Arc::new(container_byte_offset.finish()),
            Arc::new(byte_length.finish()),
            Arc::new(uncompressed_length.finish()),
            Arc::new(compression_flag.finish()),
            Arc::new(raw_compression_method.finish()),
            Arc::new(crc32.finish()),
            Arc::new(local_header_offset.finish()),
        ],
    )?;
    Ok(batch)
}

/// Streaming Parquet writer writing ZSTD-compressed batches to disk.
pub struct ContainerParquetWriter {
    writer: ArrowWriter<File>,
    batch_size: usize,
    buffer: Vec<ContainerOffsetRecord>,
    total_written: u64,
}

impl ContainerParquetWriter {
    pub fn create(path: &Path, batch_size: usize) -> Result<Self, ParquetIoError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(path)?;
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::try_new(3)?))
            .set_max_row_group_size(batch_size.max(1024))
            .build();
        let writer = ArrowWriter::try_new(file, container_offset_arrow_schema(), Some(props))?;
        Ok(Self {
            writer,
            batch_size: batch_size.max(1024),
            buffer: Vec::with_capacity(batch_size.min(65_536)),
            total_written: 0,
        })
    }

    pub fn write_records(
        &mut self,
        records: impl IntoIterator<Item = ContainerOffsetRecord>,
    ) -> Result<(), ParquetIoError> {
        for rec in records {
            self.buffer.push(rec);
            if self.buffer.len() >= self.batch_size {
                self.flush_buffer()?;
            }
        }
        Ok(())
    }

    fn flush_buffer(&mut self) -> Result<(), ParquetIoError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let batch = records_to_batch(&self.buffer)?;
        self.writer.write(&batch)?;
        self.total_written += self.buffer.len() as u64;
        self.buffer.clear();
        Ok(())
    }

    pub fn finish(mut self) -> Result<u64, ParquetIoError> {
        self.flush_buffer()?;
        self.writer.close()?;
        Ok(self.total_written)
    }
}

/// Convenience helper writing a slice of records directly to a Parquet file.
pub fn write_records_parquet(
    path: &Path,
    records: &[ContainerOffsetRecord],
) -> Result<u64, ParquetIoError> {
    let mut writer = ContainerParquetWriter::create(path, 65_536)?;
    writer.write_records(records.iter().cloned())?;
    writer.finish()
}

/// Reads all [`ContainerOffsetRecord`] rows back from a Parquet file.
pub fn read_records_parquet(path: &Path) -> Result<Vec<ContainerOffsetRecord>, ParquetIoError> {
    let file = File::open(path)?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)?.build()?;
    let mut out = Vec::new();
    for batch_res in reader {
        let batch = batch_res?;
        decode_batch_into(&batch, &mut out)?;
    }
    Ok(out)
}

const EXPECTED_COLS: usize = 24;

fn decode_batch_into(
    batch: &RecordBatch,
    out: &mut Vec<ContainerOffsetRecord>,
) -> Result<(), ParquetIoError> {
    if batch.num_columns() < EXPECTED_COLS {
        return Err(ParquetIoError::SchemaMismatch(format!(
            "expected at least {EXPECTED_COLS} columns, got {}",
            batch.num_columns()
        )));
    }
    let file_sha256 = downcast::<StringArray>(batch, 0, "file_sha256")?;
    let file_md5 = downcast::<StringArray>(batch, 1, "file_md5")?;
    let bt2_merkle_root = downcast::<StringArray>(batch, 2, "bt2_merkle_root")?;
    let v1_infohash = downcast::<StringArray>(batch, 3, "v1_infohash")?;
    let v2_infohash = downcast::<StringArray>(batch, 4, "v2_infohash")?;
    let torrent_name = downcast::<StringArray>(batch, 5, "torrent_name")?;
    let torrent_file_index = downcast::<UInt32Array>(batch, 6, "torrent_file_index")?;
    let torrent_file_path = downcast::<StringArray>(batch, 7, "torrent_file_path")?;
    let inner_path = downcast::<StringArray>(batch, 8, "inner_path")?;
    let container_type = downcast::<UInt8Array>(batch, 9, "container_type")?;
    let piece_length = downcast::<UInt32Array>(batch, 10, "piece_length")?;
    let torrent_total_length = downcast::<UInt64Array>(batch, 11, "torrent_total_length")?;
    let start_piece = downcast::<UInt32Array>(batch, 12, "start_piece")?;
    let end_piece = downcast::<UInt32Array>(batch, 13, "end_piece")?;
    let piece_sha1_blob = downcast::<BinaryArray>(batch, 14, "piece_sha1_blob")?;
    let global_byte_offset = downcast::<UInt64Array>(batch, 15, "global_byte_offset")?;
    let intra_piece_offset = downcast::<UInt32Array>(batch, 16, "intra_piece_offset")?;
    let container_byte_offset = downcast::<UInt64Array>(batch, 17, "container_byte_offset")?;
    let byte_length = downcast::<UInt64Array>(batch, 18, "byte_length")?;
    let uncompressed_length = downcast::<UInt64Array>(batch, 19, "uncompressed_length")?;
    let compression_flag = downcast::<UInt8Array>(batch, 20, "compression_flag")?;
    let raw_compression_method = downcast::<UInt16Array>(batch, 21, "raw_compression_method")?;
    let crc32 = downcast::<UInt32Array>(batch, 22, "crc32")?;
    let local_header_offset = downcast::<UInt64Array>(batch, 23, "local_header_offset")?;

    out.reserve(batch.num_rows());
    for row in 0..batch.num_rows() {
        require_non_null(torrent_name, row, "torrent_name")?;
        require_non_null(torrent_file_index, row, "torrent_file_index")?;
        require_non_null(torrent_file_path, row, "torrent_file_path")?;
        require_non_null(container_type, row, "container_type")?;
        require_non_null(piece_length, row, "piece_length")?;
        require_non_null(torrent_total_length, row, "torrent_total_length")?;
        require_non_null(start_piece, row, "start_piece")?;
        require_non_null(end_piece, row, "end_piece")?;
        require_non_null(piece_sha1_blob, row, "piece_sha1_blob")?;
        require_non_null(global_byte_offset, row, "global_byte_offset")?;
        require_non_null(intra_piece_offset, row, "intra_piece_offset")?;
        require_non_null(container_byte_offset, row, "container_byte_offset")?;
        require_non_null(byte_length, row, "byte_length")?;
        require_non_null(uncompressed_length, row, "uncompressed_length")?;
        require_non_null(compression_flag, row, "compression_flag")?;
        require_non_null(raw_compression_method, row, "raw_compression_method")?;

        let blob = piece_sha1_blob.value(row);
        if !blob.len().is_multiple_of(20) {
            return Err(ParquetIoError::InvalidPieceHashBlob(blob.len()));
        }
        let piece_sha1_list = blob.as_chunks::<20>().0.to_vec();

        out.push(ContainerOffsetRecord {
            file_sha256: opt_str(file_sha256, row),
            file_md5: opt_str(file_md5, row),
            bt2_merkle_root: opt_str(bt2_merkle_root, row),
            v1_infohash: opt_str(v1_infohash, row),
            v2_infohash: opt_str(v2_infohash, row),
            torrent_name: torrent_name.value(row).to_string(),
            torrent_file_index: torrent_file_index.value(row),
            torrent_file_path: torrent_file_path.value(row).to_string(),
            inner_path: opt_str(inner_path, row),
            container_type: ContainerType::try_from_u8(container_type.value(row))?,
            piece_length: piece_length.value(row),
            torrent_total_length: torrent_total_length.value(row),
            start_piece: start_piece.value(row),
            end_piece: end_piece.value(row),
            piece_sha1_list,
            global_byte_offset: global_byte_offset.value(row),
            intra_piece_offset: intra_piece_offset.value(row),
            container_byte_offset: container_byte_offset.value(row),
            byte_length: byte_length.value(row),
            uncompressed_length: uncompressed_length.value(row),
            compression_flag: CompressionFlag::try_from_u8(compression_flag.value(row))?,
            raw_compression_method: raw_compression_method.value(row),
            crc32: if crc32.is_null(row) {
                None
            } else {
                Some(crc32.value(row))
            },
            local_header_offset: if local_header_offset.is_null(row) {
                None
            } else {
                Some(local_header_offset.value(row))
            },
        });
    }
    Ok(())
}

fn require_non_null(arr: &dyn Array, row: usize, name: &str) -> Result<(), ParquetIoError> {
    if arr.is_null(row) {
        return Err(ParquetIoError::SchemaMismatch(format!(
            "unexpected NULL in required column '{name}' at row {row}"
        )));
    }
    Ok(())
}

fn downcast<'a, T: Array + 'static>(
    batch: &'a RecordBatch,
    col: usize,
    expected_name: &str,
) -> Result<&'a T, ParquetIoError> {
    let column = batch.columns().get(col).ok_or_else(|| {
        ParquetIoError::SchemaMismatch(format!(
            "missing column index {col} ('{expected_name}')"
        ))
    })?;
    column.as_any().downcast_ref::<T>().ok_or_else(|| {
        ParquetIoError::SchemaMismatch(format!(
            "column {col} ('{expected_name}') has unexpected Arrow type {:?}",
            column.data_type()
        ))
    })
}

fn opt_str(arr: &StringArray, row: usize) -> Option<String> {
    if arr.is_null(row) {
        None
    } else {
        Some(arr.value(row).to_string())
    }
}

/// Writes records as newline-delimited JSON (JSONL) with hex-encoded piece hashes.
pub fn write_records_jsonl(
    path: &Path,
    records: &[ContainerOffsetRecord],
) -> Result<u64, ParquetIoError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    for r in records {
        serde_json::to_writer(&mut writer, r)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    Ok(records.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::Int32Array;

    #[test]
    fn read_records_parquet_wrong_column_types_returns_schema_mismatch() {
        let dir = tempfile::tempdir().unwrap();

        // Case 1: too few columns
        let path_few = dir.path().join("few.parquet");
        let schema_few = Arc::new(Schema::new(vec![Field::new("file_sha256", DataType::Utf8, true)]));
        let batch_few = RecordBatch::try_new(
            schema_few.clone(),
            vec![Arc::new(StringArray::from(vec![Some("abc")]))],
        )
        .unwrap();
        let mut w1 = ArrowWriter::try_new(File::create(&path_few).unwrap(), schema_few, None).unwrap();
        w1.write(&batch_few).unwrap();
        w1.close().unwrap();
        assert!(matches!(
            read_records_parquet(&path_few),
            Err(ParquetIoError::SchemaMismatch(_))
        ));

        // Case 2: 24 columns with 1 row and wrong Arrow type on column 0
        let path_bad = dir.path().join("bad_type.parquet");
        let mut fields: Vec<Field> = container_offset_arrow_schema()
            .fields()
            .iter()
            .map(|f| f.as_ref().clone())
            .collect();
        fields[0] = Field::new("file_sha256", DataType::Int32, true);
        let bad_schema = Arc::new(Schema::new(fields));
        let valid_batch = records_to_batch(&[ContainerOffsetRecord {
            file_sha256: Some("a".repeat(64)),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            torrent_name: "t".into(),
            torrent_file_index: 0,
            torrent_file_path: "t.zip".into(),
            inner_path: None,
            container_type: ContainerType::Zip,
            piece_length: 16384,
            torrent_total_length: 16384,
            start_piece: 0,
            end_piece: 0,
            piece_sha1_list: vec![[0u8; 20]],
            global_byte_offset: 0,
            intra_piece_offset: 0,
            container_byte_offset: 0,
            byte_length: 1,
            uncompressed_length: 1,
            compression_flag: CompressionFlag::None,
            raw_compression_method: 0,
            crc32: None,
            local_header_offset: None,
        }])
        .unwrap();
        let mut bad_cols: Vec<Arc<dyn Array>> = valid_batch.columns().to_vec();
        bad_cols[0] = Arc::new(Int32Array::from(vec![Some(1)]));
        let bad_batch = RecordBatch::try_new(bad_schema.clone(), bad_cols).unwrap();
        let mut w2 =
            ArrowWriter::try_new(File::create(&path_bad).unwrap(), bad_schema, None).unwrap();
        w2.write(&bad_batch).unwrap();
        w2.close().unwrap();
        assert!(matches!(
            read_records_parquet(&path_bad),
            Err(ParquetIoError::SchemaMismatch(_))
        ));
    }
}
