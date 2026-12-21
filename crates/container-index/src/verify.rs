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

    let expected_pieces = (record.end_piece - record.start_piece + 1) as usize;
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
    let slice_start = record.intra_piece_offset as usize;
    let stored_payload = if crate::zip::is_deferred_lfh_zip_record(record) {
        crate::zip::resolve_lfh_payload_slice(&raw_pieces_buf, slice_start, record.byte_length)
            .map_err(|e| VerifyError::ZipHeader(e.to_string()))?
    } else {
        let slice_end = slice_start + record.byte_length as usize;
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
                let mut dec = DeflateDecoder::new(stored_payload);
                let mut out = Vec::with_capacity(record.uncompressed_length as usize);
                dec.read_to_end(&mut out)?;
                out
            }
            CompressionFlag::ZipZstd => {
                zstd::bulk::decompress(stored_payload, record.uncompressed_length as usize)?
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
