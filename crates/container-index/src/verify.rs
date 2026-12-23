//! Surgical piece-range extraction & cryptographic verification engine.
//!
//! Proves that a [`ContainerOffsetRecord`] contains everything Phase 2's
//! BitTorrent v1 piece-slicer needs: given *only* pieces `[start_piece..=end_piece]`
//! read from the flattened torrent byte stream, it verifies every v1 piece SHA-1,
//! slices `[intra_piece_offset..+byte_length]`, inflates DEFLATE payloads when
//! needed, and validates CRC-32, SHA-256, MD5, and BEP 52 Merkle root.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use archive_schema::{CompressionFlag, ContainerOffsetRecord, ContainerType, MultiHasher};
use flate2::read::DeflateDecoder;
use sha1::{Digest as _, Sha1};
use thiserror::Error;

use crate::indexer::resolve_on_disk;
use crate::rpk::{decode_rpk_frame_entry, RpkDecodedEntry, RpkError};
use crate::torrent::TorrentMeta;

/// Maximum allowed BitTorrent piece size (`64 MiB`) when verifying a slice record.
pub const MAX_SLICE_PIECE_LENGTH: u32 = 64 * 1024 * 1024;
/// Maximum allowed cumulative raw piece bytes read for a single slice (`256 MiB`).
pub const MAX_SLICE_RAW_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum allowed uncompressed output bytes for a single slice (`256 MiB`).
pub const MAX_SLICE_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum VerifyError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("record has no v1 piece SHA-1 hashes for piece-level verification")]
    MissingPieceHashes,
    #[error("piece hash count mismatch: expected {expected} hashes for pieces {start}..={end}, found {actual}")]
    PieceHashCountMismatch {
        start: u32,
        end: u32,
        expected: usize,
        actual: usize,
    },
    #[error("SHA-1 mismatch on torrent piece {piece_index}: expected {expected}, got {actual}")]
    PieceSha1Mismatch {
        piece_index: u32,
        expected: String,
        actual: String,
    },
    #[error("unsupported compression flag {0:?}")]
    UnsupportedCompression(CompressionFlag),
    #[error("CRC-32 mismatch: expected {expected:#010x}, got {actual:#010x}")]
    Crc32Mismatch { expected: u32, actual: u32 },
    #[error("uncompressed length mismatch: expected {expected}, got {actual}")]
    UncompressedLengthMismatch { expected: u64, actual: u64 },
    #[error("slice safety limit exceeded: {0}")]
    SliceLimitExceeded(String),
    #[error("SHA-256 mismatch: expected {expected}, got {actual}")]
    Sha256Mismatch { expected: String, actual: String },
    #[error("MD5 mismatch: expected {expected}, got {actual}")]
    Md5Mismatch { expected: String, actual: String },
    #[error("BEP 52 Merkle root mismatch: expected {expected}, got {actual}")]
    Bep52Mismatch { expected: String, actual: String },
    #[error("missing torrent file on disk: '{0}'")]
    MissingTorrentFile(String),
    #[error("ZIP local file header resolution failed: {0}")]
    ZipHeader(String),
    #[error("RaivoPack (.rpk) decode error: {0}")]
    Rpk(#[from] RpkError),
    #[error("RaivoPack entry is a structural EditionDelta; use corpus-pack or bt-slicer to reconstruct")]
    RaivoPackDeltaRequiresReconstructor,
}

/// Verified extraction output alongside the number of raw piece bytes fetched.
#[derive(Debug, Clone)]
pub struct VerifiedSlice {
    pub bytes: Vec<u8>,
    pub raw_piece_bytes_read: u64,
    pub pieces_verified: usize,
    pub sha256_hex: String,
    pub md5_hex: String,
    pub bt2_merkle_root_hex: Option<String>,
}

/// Extracts and verifies a single logical file from a flattened torrent stream
/// by reading **strictly** pieces `[record.start_piece ..= record.end_piece]`.
pub fn extract_and_verify_from_stream<R: Read + Seek>(
    stream: &mut R,
    total_stream_len: u64,
    record: &ContainerOffsetRecord,
) -> Result<VerifiedSlice, VerifyError> {
    extract_and_verify_from_stream_with_dict(stream, total_stream_len, record, None)
}

/// Same as [`extract_and_verify_from_stream`], accepting an optional trained Zstd dictionary
/// for `ContainerType::RaivoPack` frames encoded with `CompressionFlag::ZstdDict`.
pub fn extract_and_verify_from_stream_with_dict<R: Read + Seek>(
    stream: &mut R,
    total_stream_len: u64,
    record: &ContainerOffsetRecord,
    rpk_dict: Option<&[u8]>,
) -> Result<VerifiedSlice, VerifyError> {
    if record.piece_sha1_list.is_empty() {
        return Err(VerifyError::MissingPieceHashes);
    }
    if record.piece_length == 0 || record.piece_length > MAX_SLICE_PIECE_LENGTH {
        return Err(VerifyError::SliceLimitExceeded(format!(
            "piece_length {} out of bounds (1..={MAX_SLICE_PIECE_LENGTH})",
            record.piece_length
        )));
    }
    if record.end_piece < record.start_piece {
        return Err(VerifyError::SliceLimitExceeded(format!(
            "invalid piece range {}..={}",
            record.start_piece, record.end_piece
        )));
    }
    if record.uncompressed_length > MAX_SLICE_UNCOMPRESSED_BYTES {
        return Err(VerifyError::SliceLimitExceeded(format!(
            "uncompressed_length {} exceeds limit {MAX_SLICE_UNCOMPRESSED_BYTES}",
            record.uncompressed_length
        )));
    }

    let expected_pieces_u64 = (record.end_piece as u64 - record.start_piece as u64) + 1;
    let expected_pieces = usize::try_from(expected_pieces_u64).map_err(|_| {
        VerifyError::SliceLimitExceeded("piece range exceeds addressable usize".into())
    })?;
    if record.piece_sha1_list.len() != expected_pieces {
        return Err(VerifyError::PieceHashCountMismatch {
            start: record.start_piece,
            end: record.end_piece,
            expected: expected_pieces,
            actual: record.piece_sha1_list.len(),
        });
    }

    let pl = record.piece_length as u64;
    let mut raw_pieces_buf = Vec::new();
    let mut piece_buf = vec![0u8; record.piece_length as usize];

    for (idx, expected_sha1) in record.piece_sha1_list.iter().enumerate() {
        let piece_idx = record.start_piece + idx as u32;
        let piece_start = piece_idx as u64 * pl;
        let piece_len = pl.min(total_stream_len.saturating_sub(piece_start)) as usize;
        let next_raw_len = (raw_pieces_buf.len() as u64).saturating_add(piece_len as u64);
        if next_raw_len > MAX_SLICE_RAW_BYTES {
            return Err(VerifyError::SliceLimitExceeded(format!(
                "raw piece bytes {next_raw_len} exceeds limit {MAX_SLICE_RAW_BYTES}"
            )));
        }

        stream.seek(SeekFrom::Start(piece_start))?;
        stream.read_exact(&mut piece_buf[..piece_len])?;

        let actual_sha1: [u8; 20] = Sha1::digest(&piece_buf[..piece_len]).into();
        if actual_sha1 != *expected_sha1 {
            return Err(VerifyError::PieceSha1Mismatch {
                piece_index: piece_idx,
                expected: hex::encode(expected_sha1),
                actual: hex::encode(actual_sha1),
            });
        }
        raw_pieces_buf.extend_from_slice(&piece_buf[..piece_len]);
    }

    let raw_piece_bytes_read = raw_pieces_buf.len() as u64;
    let slice_start = usize::try_from(record.intra_piece_offset).map_err(|_| {
        VerifyError::SliceLimitExceeded("intra_piece_offset exceeds usize".into())
    })?;
    let stored_payload = if crate::zip::is_deferred_lfh_zip_record(record) {
        crate::zip::resolve_lfh_payload_slice(&raw_pieces_buf, slice_start, record.byte_length)
            .map_err(|e| VerifyError::ZipHeader(e.to_string()))?
    } else {
        let byte_len = usize::try_from(record.byte_length).map_err(|_| {
            VerifyError::SliceLimitExceeded("byte_length exceeds usize".into())
        })?;
        let slice_end = slice_start
            .checked_add(byte_len)
            .ok_or_else(|| VerifyError::SliceLimitExceeded("slice range overflow".into()))?;
        if slice_end > raw_pieces_buf.len() {
            return Err(VerifyError::SliceLimitExceeded(format!(
                "slice range {slice_start}..{slice_end} exceeds read piece buffer {}",
                raw_pieces_buf.len()
            )));
        }
        &raw_pieces_buf[slice_start..slice_end]
    };

    let extracted = if record.container_type == ContainerType::RaivoPack {
        match decode_rpk_frame_entry(stored_payload, record.raw_compression_method, rpk_dict)? {
            RpkDecodedEntry::FullRbk(bytes) => bytes,
            RpkDecodedEntry::EditionDelta { .. } => {
                return Err(VerifyError::RaivoPackDeltaRequiresReconstructor);
            }
        }
    } else {
        match record.compression_flag {
            CompressionFlag::None => stored_payload.to_vec(),
            CompressionFlag::ZipDeflate => {
                let limit = record.uncompressed_length.saturating_add(1);
                let init_cap = stored_payload
                    .len()
                    .saturating_mul(4)
                    .min(record.uncompressed_length as usize)
                    .min(4 * 1024 * 1024);
                let mut dec = DeflateDecoder::new(stored_payload).take(limit);
                let mut out = Vec::with_capacity(init_cap);
                dec.read_to_end(&mut out)?;
                if out.len() as u64 > record.uncompressed_length {
                    return Err(VerifyError::UncompressedLengthMismatch {
                        expected: record.uncompressed_length,
                        actual: out.len() as u64,
                    });
                }
                out
            }
            CompressionFlag::ZipZstd => {
                let limit = record.uncompressed_length.saturating_add(1);
                let init_cap = stored_payload
                    .len()
                    .saturating_mul(4)
                    .min(record.uncompressed_length as usize)
                    .min(4 * 1024 * 1024);
                let mut dec = zstd::stream::Decoder::new(stored_payload)?.take(limit);
                let mut out = Vec::with_capacity(init_cap);
                dec.read_to_end(&mut out)?;
                if out.len() as u64 > record.uncompressed_length {
                    return Err(VerifyError::UncompressedLengthMismatch {
                        expected: record.uncompressed_length,
                        actual: out.len() as u64,
                    });
                }
                out
            }
            other => return Err(VerifyError::UnsupportedCompression(other)),
        }
    };

    if extracted.len() as u64 != record.uncompressed_length {
        return Err(VerifyError::UncompressedLengthMismatch {
            expected: record.uncompressed_length,
            actual: extracted.len() as u64,
        });
    }

    if let Some(expected_crc) = record.crc32 {
        let actual_crc = crc32fast::hash(&extracted);
        if actual_crc != expected_crc {
            return Err(VerifyError::Crc32Mismatch {
                expected: expected_crc,
                actual: actual_crc,
            });
        }
    }

    let mut hasher = MultiHasher::new();
    hasher.update(&extracted);
    let digests = hasher.finalize();
    let sha256_hex = digests.sha256_hex();
    let md5_hex = digests.md5_hex();
    let bt2_merkle_root_hex = digests.bt2_merkle_root_hex();

    if let Some(ref exp) = record.file_sha256 {
        if exp != &sha256_hex {
            return Err(VerifyError::Sha256Mismatch {
                expected: exp.clone(),
                actual: sha256_hex,
            });
        }
    }
    if let Some(ref exp) = record.file_md5 {
        if exp != &md5_hex {
            return Err(VerifyError::Md5Mismatch {
                expected: exp.clone(),
                actual: md5_hex,
            });
        }
    }
    if let Some(ref exp) = record.bt2_merkle_root {
        if bt2_merkle_root_hex.as_deref() != Some(exp.as_str()) {
            return Err(VerifyError::Bep52Mismatch {
                expected: exp.clone(),
                actual: bt2_merkle_root_hex.unwrap_or_default(),
            });
        }
    }

    Ok(VerifiedSlice {
        bytes: extracted,
        raw_piece_bytes_read,
        pieces_verified: expected_pieces,
        sha256_hex,
        md5_hex,
        bt2_merkle_root_hex,
    })
}

/// Virtual flattened v1 torrent byte stream over an on-disk torrent directory.
/// Synthesizes all-zero bytes for `BEP 47` pad files automatically.
pub struct VirtualTorrentStream {
    segments: Vec<StreamSegment>,
    total_len: u64,
    cursor: u64,
}

enum StreamSource {
    File(File),
    ZeroPad,
}

struct StreamSegment {
    start: u64,
    end: u64,
    source: StreamSource,
}

impl VirtualTorrentStream {
    pub fn open(meta: &TorrentMeta, data_root: &Path) -> Result<Self, VerifyError> {
        let mut segments = Vec::with_capacity(meta.files.len());
        for entry in &meta.files {
            let source = if entry.is_pad {
                StreamSource::ZeroPad
            } else {
                let path = resolve_on_disk(data_root, meta, entry)
                    .ok_or_else(|| VerifyError::MissingTorrentFile(entry.path.clone()))?;
                StreamSource::File(File::open(path)?)
            };
            segments.push(StreamSegment {
                start: entry.v1_offset,
                end: entry.v1_offset + entry.length,
                source,
            });
        }
        Ok(Self {
            segments,
            total_len: meta.total_v1_stream_length,
            cursor: 0,
        })
    }

    pub fn total_len(&self) -> u64 {
        self.total_len
    }
}

impl Read for VirtualTorrentStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cursor >= self.total_len || buf.is_empty() {
            return Ok(0);
        }
        let seg = self
            .segments
            .iter_mut()
            .find(|s| self.cursor >= s.start && self.cursor < s.end)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "cursor outside torrent stream")
            })?;

        let rel_offset = self.cursor - seg.start;
        let avail = (seg.end - self.cursor) as usize;
        let to_read = buf.len().min(avail);

        let n = match &mut seg.source {
            StreamSource::ZeroPad => {
                buf[..to_read].fill(0);
                to_read
            }
            StreamSource::File(f) => {
                f.seek(SeekFrom::Start(rel_offset))?;
                f.read(&mut buf[..to_read])?
            }
        };
        self.cursor += n as u64;
        Ok(n)
    }
}

impl Seek for VirtualTorrentStream {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next: i128 = match pos {
            SeekFrom::Start(o) => o as i128,
            SeekFrom::End(o) => self.total_len as i128 + o as i128,
            SeekFrom::Current(o) => self.cursor as i128 + o as i128,
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before start of torrent stream",
            ));
        }
        self.cursor = next as u64;
        Ok(self.cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::{Cursor, Write};

    fn make_single_piece_record(
        payload: &[u8],
        compression_flag: CompressionFlag,
        uncompressed_length: u64,
    ) -> ContainerOffsetRecord {
        let sha1: [u8; 20] = Sha1::digest(payload).into();
        ContainerOffsetRecord {
            file_sha256: None,
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: Some("0".repeat(40)),
            v2_infohash: None,
            torrent_name: "t".into(),
            torrent_file_index: 0,
            torrent_file_path: "f.bin".into(),
            inner_path: None,
            container_type: ContainerType::LooseFile,
            piece_length: 65_536,
            torrent_total_length: payload.len() as u64,
            start_piece: 0,
            end_piece: 0,
            piece_sha1_list: vec![sha1],
            global_byte_offset: 0,
            container_byte_offset: 0,
            intra_piece_offset: 0,
            local_header_offset: None,
            byte_length: payload.len() as u64,
            uncompressed_length,
            compression_flag,
            raw_compression_method: 0,
            crc32: None,
        }
    }

    #[test]
    fn extract_and_verify_rejects_slice_bombs_and_invalid_ranges() {
        let zeros = vec![0u8; 128 * 1024];
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&zeros).unwrap();
        let deflate_payload = enc.finish().unwrap();
        let zstd_payload = zstd::bulk::compress(&zeros, 3).unwrap();

        // 1. Forged u64::MAX uncompressed_length on Deflate and Zstd
        let r_def_max = make_single_piece_record(&deflate_payload, CompressionFlag::ZipDeflate, u64::MAX);
        assert!(matches!(
            extract_and_verify_from_stream(&mut Cursor::new(&deflate_payload), deflate_payload.len() as u64, &r_def_max),
            Err(VerifyError::SliceLimitExceeded(_))
        ));
        let r_zst_max = make_single_piece_record(&zstd_payload, CompressionFlag::ZipZstd, u64::MAX);
        assert!(matches!(
            extract_and_verify_from_stream(&mut Cursor::new(&zstd_payload), zstd_payload.len() as u64, &r_zst_max),
            Err(VerifyError::SliceLimitExceeded(_))
        ));

        // 2. Deflate bomb and Zstd bomb exceeding declared uncompressed_length
        let r_def_bomb = make_single_piece_record(&deflate_payload, CompressionFlag::ZipDeflate, 1024);
        assert!(matches!(
            extract_and_verify_from_stream(&mut Cursor::new(&deflate_payload), deflate_payload.len() as u64, &r_def_bomb),
            Err(VerifyError::UncompressedLengthMismatch { .. })
        ));
        let r_zst_bomb = make_single_piece_record(&zstd_payload, CompressionFlag::ZipZstd, 1024);
        assert!(matches!(
            extract_and_verify_from_stream(&mut Cursor::new(&zstd_payload), zstd_payload.len() as u64, &r_zst_bomb),
            Err(VerifyError::UncompressedLengthMismatch { .. })
        ));

        // 3. Invalid piece range, piece_length == 0, and out-of-bounds intra_piece_offset
        let mut r_bad_range = make_single_piece_record(&zstd_payload, CompressionFlag::None, 1);
        r_bad_range.start_piece = 2;
        r_bad_range.end_piece = 1;
        assert!(matches!(
            extract_and_verify_from_stream(&mut Cursor::new(&zstd_payload), zstd_payload.len() as u64, &r_bad_range),
            Err(VerifyError::SliceLimitExceeded(_))
        ));

        let mut r_zero_pl = make_single_piece_record(&zstd_payload, CompressionFlag::None, 1);
        r_zero_pl.piece_length = 0;
        assert!(matches!(
            extract_and_verify_from_stream(&mut Cursor::new(&zstd_payload), zstd_payload.len() as u64, &r_zero_pl),
            Err(VerifyError::SliceLimitExceeded(_))
        ));

        let mut r_oob = make_single_piece_record(&zstd_payload, CompressionFlag::None, 10);
        r_oob.intra_piece_offset = (zstd_payload.len() + 100) as u32;
        assert!(matches!(
            extract_and_verify_from_stream(&mut Cursor::new(&zstd_payload), zstd_payload.len() as u64, &r_oob),
            Err(VerifyError::SliceLimitExceeded(_))
        ));
    }
}
