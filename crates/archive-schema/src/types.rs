//! Core record types shared between the container indexer, DuckDB curation
//! pipeline, and downstream `libtorrent-rasterbar` transport engine.

use md5::{Digest as _, Md5};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;

use crate::bep52::Bep52Hasher;

/// Semantic version of the `container_offsets.parquet` schema.
pub const CONTAINER_OFFSET_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum SchemaError {
    #[error("invalid container type code: {0}")]
    InvalidContainerType(u8),
    #[error("invalid compression flag code: {0}")]
    InvalidCompressionFlag(u8),
    #[error("invalid hex digest length: expected {expected} hex chars, got {actual}")]
    InvalidDigestLength { expected: usize, actual: usize },
}

/// Identifies how a logical file is stored inside a BitTorrent swarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ContainerType {
    /// Direct file inside a single- or multi-file torrent (e.g. 1,000-file folders).
    LooseFile = 0,
    /// Member inside an uncompressed POSIX/GNU/PAX `.tar` container.
    Tar = 1,
    /// Member inside a `.zip` or ZIP64 container.
    Zip = 2,
    /// Member inside a piece-aligned seekable solid Raivo Pack (`.rpk`) container.
    RaivoPack = 3,
}

impl ContainerType {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LooseFile => "loose",
            Self::Tar => "tar",
            Self::Zip => "zip",
            Self::RaivoPack => "rpk",
        }
    }

    pub fn try_from_u8(code: u8) -> Result<Self, SchemaError> {
        match code {
            0 => Ok(Self::LooseFile),
            1 => Ok(Self::Tar),
            2 => Ok(Self::Zip),
            3 => Ok(Self::RaivoPack),
            other => Err(SchemaError::InvalidContainerType(other)),
        }
    }
}

/// Compression encoding applied to the byte range `[global_byte_offset .. +byte_length]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum CompressionFlag {
    /// Uncompressed raw payload bytes (loose file, `.tar` entry, or ZIP STORE method 0).
    None = 0,
    /// Raw RFC 1951 DEFLATE stream (ZIP method 8).
    ZipDeflate = 1,
    /// Standard Zstandard stream (ZIP method 93 or self-contained `.rpk` solid Zstd frame).
    ZipZstd = 2,
    /// Domain-dictionary Zstandard solid frame (`.rpk` `ZstdDictV1`).
    ZstdDict = 3,
    /// Deterministic fixed-point neural/context ANS entropy-coded frame (`.rpk` `NeuralAns`).
    NeuralAns = 4,
    /// Other/unsupported compression method; inspect `raw_compression_method`.
    Unsupported = 255,
}

impl CompressionFlag {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_zip_method(method: u16) -> Self {
        match method {
            0 => Self::None,
            8 => Self::ZipDeflate,
            93 => Self::ZipZstd,
            _ => Self::Unsupported,
        }
    }

    pub fn try_from_u8(code: u8) -> Result<Self, SchemaError> {
        match code {
            0 => Ok(Self::None),
            1 => Ok(Self::ZipDeflate),
            2 => Ok(Self::ZipZstd),
            3 => Ok(Self::ZstdDict),
            4 => Ok(Self::NeuralAns),
            255 => Ok(Self::Unsupported),
            other => Err(SchemaError::InvalidCompressionFlag(other)),
        }
    }
}

/// Full set of cryptographic digests computed over a single logical file's
/// uncompressed bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDigests {
    pub sha256: [u8; 32],
    pub md5: [u8; 16],
    pub bt2_merkle_root: Option<[u8; 32]>,
    pub byte_len: u64,
}

impl FileDigests {
    pub fn sha256_hex(&self) -> String {
        hex::encode(self.sha256)
    }

    pub fn md5_hex(&self) -> String {
        hex::encode(self.md5)
    }

    pub fn bt2_merkle_root_hex(&self) -> Option<String> {
        self.bt2_merkle_root.map(hex::encode)
    }
}

/// Computes SHA-256, MD5, and BEP 52 Merkle root in a single streaming pass.
#[derive(Default)]
pub struct MultiHasher {
    sha256: Sha256,
    md5: Md5,
    bep52: Bep52Hasher,
    byte_len: u64,
}

impl MultiHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, data: &[u8]) {
        self.sha256.update(data);
        self.md5.update(data);
        self.bep52.update(data);
        self.byte_len = self.byte_len.saturating_add(data.len() as u64);
    }

    pub fn finalize(self) -> FileDigests {
        FileDigests {
            sha256: self.sha256.finalize().into(),
            md5: self.md5.finalize().into(),
            bt2_merkle_root: self.bep52.finalize(),
            byte_len: self.byte_len,
        }
    }
}

/// Canonical byte-offset lookup record bridging legacy BitTorrent v1 containers
/// (and v2/hybrid torrents) to individual logical files for surgical piece-range
/// extraction in Phase 2 (`libtorrent-rasterbar` + `bt-slicer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerOffsetRecord {
    /// Lowercase 64-char hex SHA-256 of the uncompressed logical file (if hashed).
    pub file_sha256: Option<String>,
    /// Lowercase 32-char hex MD5 of the uncompressed logical file (if hashed or extracted).
    pub file_md5: Option<String>,
    /// Lowercase 64-char hex BEP 52 16 KiB Merkle root (if hashed or present in v2 torrent).
    pub bt2_merkle_root: Option<String>,
    /// Lowercase 40-char hex BitTorrent v1 infohash (`SHA-1(raw info dict)`).
    pub v1_infohash: Option<String>,
    /// Lowercase 64-char hex BitTorrent v2 infohash (`SHA-256(raw info dict)`).
    pub v2_infohash: Option<String>,
    /// Root torrent name (`info.name`).
    pub torrent_name: String,
    /// 0-based index among non-pad files inside the torrent.
    pub torrent_file_index: u32,
    /// UTF-8 relative path of the file inside the torrent (e.g. `batch_01.tar`).
    pub torrent_file_path: String,
    /// UTF-8 path of the entry inside `.tar` or `.zip`; `None` for loose files.
    pub inner_path: Option<String>,
    /// Storage container type (`LooseFile`, `Tar`, `Zip`).
    pub container_type: ContainerType,
    /// Torrent piece length in bytes (`info["piece length"]`).
    pub piece_length: u32,
    /// Total flattened byte length of the v1 torrent stream (required by BEP 3 to size the final piece exactly).
    pub torrent_total_length: u64,
    /// First torrent piece index covering the stored payload.
    pub start_piece: u32,
    /// Last torrent piece index covering the stored payload (inclusive).
    pub end_piece: u32,
    /// Concatenated 20-byte v1 SHA-1 hashes for pieces `[start_piece..=end_piece]`.
    /// Empty for pure v2 torrents without a v1 `pieces` field.
    pub piece_sha1_list: Vec<[u8; 20]>,
    /// Exact byte offset of the stored payload in the flattened v1 torrent stream.
    pub global_byte_offset: u64,
    /// Byte offset inside `start_piece` (`global_byte_offset % piece_length`).
    pub intra_piece_offset: u32,
    /// Byte offset of the stored payload relative to the containing torrent file.
    pub container_byte_offset: u64,
    /// Stored byte length in the torrent stream (compressed size for ZIP DEFLATE).
    pub byte_length: u64,
    /// Final extracted byte length of the logical file.
    pub uncompressed_length: u64,
    /// Payload compression flag.
    pub compression_flag: CompressionFlag,
    /// Raw compression method code (0 = raw/store, 8 = deflate, 93 = zstd, etc.).
    pub raw_compression_method: u16,
    /// Uncompressed CRC-32 checksum (populated for ZIP entries).
    pub crc32: Option<u32>,
    /// Offset of the ZIP Local File Header relative to container start (ZIP only).
    pub local_header_offset: Option<u64>,
}

/// Computes `(start_piece, end_piece, intra_piece_offset)` for a byte range
/// `[global_offset .. global_offset + byte_length)` given `piece_length`.
///
/// For zero-length payloads (`byte_length == 0`), `start_piece == end_piece`
/// pointing at `global_offset / piece_length`.
pub fn compute_piece_span(
    global_offset: u64,
    byte_length: u64,
    piece_length: u32,
) -> (u32, u32, u32) {
    assert!(piece_length > 0, "piece_length must be > 0");
    let pl = piece_length as u64;
    let start_piece = (global_offset / pl) as u32;
    let intra_piece_offset = (global_offset % pl) as u32;
    let end_piece = if byte_length == 0 {
        start_piece
    } else {
        ((global_offset + byte_length - 1) / pl) as u32
    };
    (start_piece, end_piece, intra_piece_offset)
}

/// Attempts to infer a lowercase 32-hex-char MD5 from a filename stem
/// (common in LibGen and shadow-library container layouts where files are named
/// `<32-hex-md5>` or `<32-hex-md5>.pdf`).
pub fn extract_md5_from_path(path: &str) -> Option<String> {
    let filename = path.rsplit(['/', '\\']).next()?;
    let stem = filename.split('.').next()?;
    if stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(stem.to_ascii_lowercase())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piece_span_exact_boundaries() {
        // Piece size 1000, offset 0, len 1000 -> piece 0..=0
        assert_eq!(compute_piece_span(0, 1000, 1000), (0, 0, 0));
        // Offset 0, len 1001 -> piece 0..=1
        assert_eq!(compute_piece_span(0, 1001, 1000), (0, 1, 0));
        // Offset 999, len 2 -> spans piece 0 and piece 1
        assert_eq!(compute_piece_span(999, 2, 1000), (0, 1, 999));
        // Offset 1000, len 0 -> piece 1..=1
        assert_eq!(compute_piece_span(1000, 0, 1000), (1, 1, 0));
    }

    #[test]
    fn md5_path_extraction() {
        assert_eq!(
            extract_md5_from_path("123000/D41D8CD98F00B204E9800998ECF8427E.pdf"),
            Some("d41d8cd98f00b204e9800998ecf8427e".to_string())
        );
        assert_eq!(
            extract_md5_from_path("d41d8cd98f00b204e9800998ecf8427e"),
            Some("d41d8cd98f00b204e9800998ecf8427e".to_string())
        );
        assert_eq!(extract_md5_from_path("not_an_md5.epub"), None);
    }

    #[test]
    fn multi_hasher_consistency() {
        let mut mh = MultiHasher::new();
        mh.update(b"hello ");
        mh.update(b"world");
        let digests = mh.finalize();
        assert_eq!(digests.byte_len, 11);
        assert_eq!(
            digests.md5_hex(),
            "5eb63bbbe01eeed093cb22bb8f5acdc3"
        );
        assert_eq!(
            digests.sha256_hex(),
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
        assert_eq!(
            digests.bt2_merkle_root_hex().as_deref(),
            Some("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9")
        );
    }
}
