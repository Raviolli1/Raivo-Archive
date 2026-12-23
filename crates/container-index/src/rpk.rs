//! Wire specification, tail-index scanner (`scan_rpk`), and single-frame entry decoder
//! for Raivo Piece-Aligned Seekable Solid Packs (`.rpk`, Schema v1).
//!
//! Layout of a `.rpk` container:
//! ```text
//! [0..64)                    Fixed 64-byte RPK1 header (piece_length, dict_len, dict_sha256)
//! [64..64+dict_len)          Optional trained Zstd domain dictionary (resides in Piece 0)
//! [piece-aligned offsets...] Seekable solid frames (`RPF1`, 52-byte header + compressed block)
//! [footer_offset..]          Zstd-compressed JSON RpkFooterIndex
//! [eof-48..eof)              Fixed 48-byte RPK1 EOF trailer (O(1) tail seek, like ZIP EOCD)
//! ```
//!
//! Every `RPF1` solid frame starts on an exact BitTorrent piece boundary
//! (`frame_offset % piece_length == 0`, `intra_piece_offset == 0`) so a user requesting
//! one book from a 50,000-book `.rpk` swarm fetches strictly 1–2 pieces via `bt-slicer`.

use std::io::{self, Read, Seek, SeekFrom};

use archive_schema::CompressionFlag;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// File header & EOF trailer magic for `.rpk` packs.
pub const RPK_MAGIC: &[u8; 4] = b"RPK1";
/// Per-frame magic for seekable solid frames inside `.rpk`.
pub const RPF_MAGIC: &[u8; 4] = b"RPF1";
/// Current `.rpk` wire schema version.
pub const RPK_SCHEMA_VERSION: u32 = 1;
/// Fixed header size at byte offset 0 of a `.rpk` file.
pub const RPK_HEADER_LEN: usize = 64;
/// Fixed EOF trailer size at the tail of a `.rpk` file.
pub const RPK_TRAILER_LEN: usize = 48;
/// Fixed per-frame header size before compressed payload bytes.
pub const RPF_HEADER_LEN: usize = 52;
/// Fixed per-entry directory record size inside a decompressed solid frame.
pub const RPF_DIR_ENTRY_LEN: usize = 1 + 2 + 32 + 4 + 4; // 43 bytes
/// Header flag bit indicating the pack includes a trained Zstd domain dictionary inline in Piece 0.
pub const RPK_FLAG_HAS_ZSTD_DICT: u32 = 1 << 0;
/// Header flag bit indicating frames reference an immutable external pinned codec dictionary by `dict_sha256` (`dict_len == 0`).
pub const RPK_FLAG_EXTERNAL_CODEC_DICT: u32 = 1 << 1;
/// Header flag bit indicating frames reference an immutable external pinned Stage B neural model (`.rnlm`) by `dict_sha256` (`dict_len == 0`).
pub const RPK_FLAG_EXTERNAL_NEURAL_MODEL: u32 = 1 << 2;
/// Maximum allowed decompressed frame size (`64 MiB`) as a zip-bomb safety guard.
pub const MAX_RPK_FRAME_UNCOMPRESSED: usize = 64 * 1024 * 1024;
/// Maximum allowed decompressed footer index size (`128 MiB`).
pub const MAX_RPK_FOOTER_UNCOMPRESSED: usize = 128 * 1024 * 1024;
/// Maximum allowed compressed footer index size (`64 MiB`).
pub const MAX_RPK_FOOTER_COMPRESSED: u64 = 64 * 1024 * 1024;
/// Maximum allowed inline Piece 0 Zstd dictionary size (`16 MiB`).
pub const MAX_RPK_DICT_BYTES: u32 = 16 * 1024 * 1024;
/// Maximum allowed wire length of a single `RPF1` frame (`52 + 64 MiB`).
pub const MAX_RPK_FRAME_WIRE_LEN: u64 = (RPF_HEADER_LEN + MAX_RPK_FRAME_UNCOMPRESSED) as u64;

/// Entry storage mode inside a decompressed solid frame.
pub const RPK_ENTRY_KIND_FULL_RBK: u8 = 0;
pub const RPK_ENTRY_KIND_EDITION_DELTA: u8 = 1;

#[derive(Debug, Error)]
pub enum RpkError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid .rpk header or trailer: {0}")]
    InvalidFormat(String),
    #[error("invalid RPF1 solid frame: {0}")]
    InvalidFrame(String),
    #[error("JSON index decode error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("CRC-32 mismatch: expected {expected:#010x}, got {actual:#010x}")]
    Crc32Mismatch { expected: u32, actual: u32 },
    #[error("Zstd dictionary required (dict_sha256={dict_sha256}) to decompress ZstdDict frame")]
    MissingDictionary { dict_sha256: String },
    #[error("Zstd dictionary SHA-256 mismatch: expected {expected}, got {actual}")]
    DictionaryMismatch { expected: String, actual: String },
    #[error("entry index {entry_index} out of bounds for solid frame with {entry_count} entries")]
    EntryOutOfBounds { entry_index: u16, entry_count: u16 },
    #[error("unsupported compression flag in .rpk frame: {0:?}")]
    UnsupportedCodec(CompressionFlag),
}

/// Parsed 64-byte `.rpk` header at offset 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpkHeader {
    pub schema_version: u32,
    pub piece_length: u32,
    pub flags: u32,
    pub dict_len: u32,
    pub dict_sha256: [u8; 32],
}

impl RpkHeader {
    pub fn encode(&self) -> [u8; RPK_HEADER_LEN] {
        let mut buf = [0u8; RPK_HEADER_LEN];
        buf[0..4].copy_from_slice(RPK_MAGIC);
        buf[4..8].copy_from_slice(&self.schema_version.to_le_bytes());
        buf[8..12].copy_from_slice(&self.piece_length.to_le_bytes());
        buf[12..16].copy_from_slice(&self.flags.to_le_bytes());
        buf[16..20].copy_from_slice(&self.dict_len.to_le_bytes());
        // [20..24] reserved = 0
        buf[24..56].copy_from_slice(&self.dict_sha256);
        // [56..64] reserved2 = 0
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, RpkError> {
        if buf.len() < RPK_HEADER_LEN {
            return Err(RpkError::InvalidFormat(format!(
                "buffer too small for RPK1 header ({} < {RPK_HEADER_LEN})",
                buf.len()
            )));
        }
        if &buf[0..4] != RPK_MAGIC {
            return Err(RpkError::InvalidFormat("missing RPK1 header magic".into()));
        }
        let schema_version = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if schema_version != RPK_SCHEMA_VERSION {
            return Err(RpkError::InvalidFormat(format!(
                "unsupported .rpk schema version {schema_version}"
            )));
        }
        let piece_length = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let flags = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        let dict_len = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let mut dict_sha256 = [0u8; 32];
        dict_sha256.copy_from_slice(&buf[24..56]);
        Ok(Self {
            schema_version,
            piece_length,
            flags,
            dict_len,
            dict_sha256,
        })
    }
}

/// Parsed 48-byte `.rpk` trailer located at `[eof - 48 .. eof]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpkTrailer {
    pub footer_offset: u64,
    pub footer_len: u64,
    pub footer_uncompressed_len: u32,
    pub footer_crc32: u32,
    pub dict_offset: u64,
    pub dict_len: u32,
    pub piece_length: u32,
    pub flags: u32,
}

impl RpkTrailer {
    pub fn encode(&self) -> [u8; RPK_TRAILER_LEN] {
        let mut buf = [0u8; RPK_TRAILER_LEN];
        buf[0..8].copy_from_slice(&self.footer_offset.to_le_bytes());
        buf[8..16].copy_from_slice(&self.footer_len.to_le_bytes());
        buf[16..20].copy_from_slice(&self.footer_uncompressed_len.to_le_bytes());
        buf[20..24].copy_from_slice(&self.footer_crc32.to_le_bytes());
        buf[24..32].copy_from_slice(&self.dict_offset.to_le_bytes());
        buf[32..36].copy_from_slice(&self.dict_len.to_le_bytes());
        buf[36..40].copy_from_slice(&self.piece_length.to_le_bytes());
        buf[40..44].copy_from_slice(&self.flags.to_le_bytes());
        buf[44..48].copy_from_slice(RPK_MAGIC);
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, RpkError> {
        if buf.len() < RPK_TRAILER_LEN {
            return Err(RpkError::InvalidFormat(format!(
                "buffer too small for RPK1 trailer ({} < {RPK_TRAILER_LEN})",
                buf.len()
            )));
        }
        if &buf[44..48] != RPK_MAGIC {
            return Err(RpkError::InvalidFormat("missing RPK1 trailer magic".into()));
        }
        Ok(Self {
            footer_offset: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            footer_len: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            footer_uncompressed_len: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            footer_crc32: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            dict_offset: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
            dict_len: u32::from_le_bytes(buf[32..36].try_into().unwrap()),
            piece_length: u32::from_le_bytes(buf[36..40].try_into().unwrap()),
            flags: u32::from_le_bytes(buf[40..44].try_into().unwrap()),
        })
    }
}

/// Parsed 52-byte header of a single piece-aligned `RPF1` solid frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpfFrameHeader {
    pub compression_flag: CompressionFlag,
    pub flags: u8,
    pub entry_count: u16,
    pub uncompressed_len: u32,
    pub compressed_len: u32,
    pub uncompressed_crc32: u32,
    pub dict_sha256: [u8; 32],
}

impl RpfFrameHeader {
    pub fn encode(&self) -> [u8; RPF_HEADER_LEN] {
        let mut buf = [0u8; RPF_HEADER_LEN];
        buf[0..4].copy_from_slice(RPF_MAGIC);
        buf[4] = self.compression_flag.as_u8();
        buf[5] = self.flags;
        buf[6..8].copy_from_slice(&self.entry_count.to_le_bytes());
        buf[8..12].copy_from_slice(&self.uncompressed_len.to_le_bytes());
        buf[12..16].copy_from_slice(&self.compressed_len.to_le_bytes());
        buf[16..20].copy_from_slice(&self.uncompressed_crc32.to_le_bytes());
        buf[20..52].copy_from_slice(&self.dict_sha256);
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, RpkError> {
        if buf.len() < RPF_HEADER_LEN {
            return Err(RpkError::InvalidFrame(format!(
                "frame buffer too small ({} < {RPF_HEADER_LEN})",
                buf.len()
            )));
        }
        if &buf[0..4] != RPF_MAGIC {
            return Err(RpkError::InvalidFrame("missing RPF1 frame magic".into()));
        }
        let compression_flag = CompressionFlag::try_from_u8(buf[4])
            .map_err(|e| RpkError::InvalidFrame(e.to_string()))?;
        let flags = buf[5];
        let entry_count = u16::from_le_bytes([buf[6], buf[7]]);
        let uncompressed_len = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let compressed_len = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        let uncompressed_crc32 = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let mut dict_sha256 = [0u8; 32];
        dict_sha256.copy_from_slice(&buf[20..52]);
        Ok(Self {
            compression_flag,
            flags,
            entry_count,
            uncompressed_len,
            compressed_len,
            uncompressed_crc32,
            dict_sha256,
        })
    }
}

/// Directory metadata for one piece-aligned solid frame inside the `.rpk` footer index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpkFrameMeta {
    pub frame_index: u32,
    /// Byte offset from the start of the `.rpk` file (multiple of `piece_length` when aligned).
    pub file_offset: u64,
    /// Wire byte length of the `RPF1` header + compressed payload (`52 + compressed_len`).
    pub wire_len: u64,
    pub uncompressed_len: u32,
    pub entry_count: u16,
    pub compression_flag: u8,
}

/// Directory metadata for a single `.rbk` book stored inside a `.rpk` solid frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpkBookEntry {
    pub edition_id: String,
    pub work_cluster_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    pub simhash: u64,
    pub frame_index: u32,
    pub entry_index: u16,
    pub is_delta: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_edition_id: Option<String>,
    /// Uncompressed standalone `.rbk` byte length (post delta-reconstruction).
    pub rbk_byte_len: u64,
    pub rbk_crc32: u32,
    pub rbk_sha256: String,
    pub rbk_md5: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rbk_bt2_merkle_root: Option<String>,
    /// Original legacy source file byte length before canonical IR deconstruction.
    pub source_byte_len: u64,
    /// Optional deduplicated Tier 2 asset SHA-256s referenced by this book.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asset_sha256s: Vec<String>,
}

/// Aggregate compression telemetry embedded inside the `.rpk` footer index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpkPackStats {
    pub book_count: u32,
    pub base_book_count: u32,
    pub delta_book_count: u32,
    pub frame_count: u32,
    pub total_source_bytes: u64,
    pub total_raw_rbk_bytes: u64,
    pub total_solid_uncompressed_bytes: u64,
    pub total_solid_compressed_bytes: u64,
    pub total_alignment_pad_bytes: u64,
    pub final_rpk_bytes: u64,
    pub dict_bytes: u32,
}

/// Complete compact footer index stored Zstd-compressed at the tail of every `.rpk` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpkFooterIndex {
    pub schema_version: u32,
    pub shard_name: String,
    pub piece_length: u32,
    /// Optional immutable codec ID (e.g. `"raivo-dict-en-prose-v1"`) pinned in `RootManifestPayload`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dict_sha256: Option<String>,
    pub dict_offset: u64,
    pub dict_len: u32,
    pub frames: Vec<RpkFrameMeta>,
    pub books: Vec<RpkBookEntry>,
    pub stats: RpkPackStats,
}

/// Decoded single entry extracted from an `RPF1` solid frame slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpkDecodedEntry {
    /// Standalone `.rbk` frame bytes (`RBK1...`) ready for verification or decoding.
    FullRbk(Vec<u8>),
    /// Structural `EditionDelta` (`RBD1...`) paired with its intra-frame canonical base `.rbk` bytes.
    EditionDelta {
        base_rbk_bytes: Vec<u8>,
        delta_bytes: Vec<u8>,
    },
}

fn zstd_decompress_bounded(
    compressed: &[u8],
    dict: Option<&[u8]>,
    max_len: usize,
) -> Result<Vec<u8>, String> {
    let limit = (max_len as u64).saturating_add(1);
    let init_cap = compressed
        .len()
        .saturating_mul(4)
        .min(max_len)
        .min(1024 * 1024);
    let mut out = Vec::with_capacity(init_cap);
    match dict {
        Some(d) => {
            let mut dec = zstd::stream::Decoder::with_dictionary(compressed, d)
                .map_err(|e| format!("failed to init zstd dict decompressor: {e}"))?
                .take(limit);
            dec.read_to_end(&mut out)
                .map_err(|e| format!("zstd dict decompress failed: {e}"))?;
        }
        None => {
            let mut dec = zstd::stream::Decoder::new(compressed)
                .map_err(|e| format!("failed to init zstd decompressor: {e}"))?
                .take(limit);
            dec.read_to_end(&mut out)
                .map_err(|e| format!("zstd decompress failed: {e}"))?;
        }
    }
    if out.len() > max_len {
        return Err(format!(
            "zstd payload expanded beyond safety limit ({max_len} bytes)"
        ));
    }
    Ok(out)
}

/// Scans a `.rpk` container in $O(1)$ tail seeks by reading the 48-byte EOF trailer
/// and decompressing its compact [`RpkFooterIndex`].
pub fn scan_rpk<R: Read + Seek>(reader: &mut R) -> Result<(RpkTrailer, RpkFooterIndex), RpkError> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len < (RPK_HEADER_LEN + RPK_TRAILER_LEN) as u64 {
        return Err(RpkError::InvalidFormat(format!(
            ".rpk file too small ({file_len} bytes)"
        )));
    }
    reader.seek(SeekFrom::End(-(RPK_TRAILER_LEN as i64)))?;
    let mut trailer_buf = [0u8; RPK_TRAILER_LEN];
    reader.read_exact(&mut trailer_buf)?;
    let trailer = RpkTrailer::decode(&trailer_buf)?;

    if trailer.footer_offset < RPK_HEADER_LEN as u64 {
        return Err(RpkError::InvalidFormat(
            "footer_offset overlaps RPK1 header".into(),
        ));
    }
    if trailer.footer_len == 0 || trailer.footer_len > MAX_RPK_FOOTER_COMPRESSED {
        return Err(RpkError::InvalidFormat(format!(
            "compressed footer length {} out of bounds (1..={MAX_RPK_FOOTER_COMPRESSED})",
            trailer.footer_len
        )));
    }
    let footer_end = trailer
        .footer_offset
        .checked_add(trailer.footer_len)
        .ok_or_else(|| RpkError::InvalidFormat("footer range overflow".into()))?;
    if footer_end > file_len - RPK_TRAILER_LEN as u64 {
        return Err(RpkError::InvalidFormat(
            "footer range exceeds .rpk file bounds".into(),
        ));
    }
    if trailer.footer_uncompressed_len as usize > MAX_RPK_FOOTER_UNCOMPRESSED {
        return Err(RpkError::InvalidFormat(
            "footer index exceeds safety limit".into(),
        ));
    }

    reader.seek(SeekFrom::Start(trailer.footer_offset))?;
    let mut compressed_footer = vec![0u8; trailer.footer_len as usize];
    reader.read_exact(&mut compressed_footer)?;

    let raw_footer = zstd_decompress_bounded(
        &compressed_footer,
        None,
        trailer.footer_uncompressed_len as usize,
    )
    .map_err(|e| RpkError::InvalidFormat(format!("zstd footer decompress failed: {e}")))?;
    if raw_footer.len() != trailer.footer_uncompressed_len as usize {
        return Err(RpkError::InvalidFormat(format!(
            "footer uncompressed length mismatch: expected {}, got {}",
            trailer.footer_uncompressed_len,
            raw_footer.len()
        )));
    }

    let actual_crc = crc32fast::hash(&raw_footer);
    if actual_crc != trailer.footer_crc32 {
        return Err(RpkError::Crc32Mismatch {
            expected: trailer.footer_crc32,
            actual: actual_crc,
        });
    }

    let mut index: RpkFooterIndex = serde_json::from_slice(&raw_footer)?;
    if index.schema_version != RPK_SCHEMA_VERSION {
        return Err(RpkError::InvalidFormat(format!(
            "unsupported .rpk index version {}",
            index.schema_version
        )));
    }
    if index.stats.final_rpk_bytes == 0 {
        index.stats.final_rpk_bytes = footer_end
            .checked_add(RPK_TRAILER_LEN as u64)
            .ok_or_else(|| RpkError::InvalidFormat("final_rpk_bytes overflow".into()))?;
    }
    Ok((trailer, index))
}

/// A verified Zstd dictionary `(dict_sha256, dict_bytes)` embedded in Piece 0 of a `.rpk`.
pub type RpkDictionary = ([u8; 32], Vec<u8>);

/// Reads the optional trained Zstd dictionary bytes embedded in Piece 0 of a `.rpk` stream.
pub fn read_rpk_dictionary<R: Read + Seek>(
    reader: &mut R,
) -> Result<Option<RpkDictionary>, RpkError> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len < RPK_HEADER_LEN as u64 {
        return Err(RpkError::InvalidFormat(format!(
            ".rpk file too small for header ({file_len} bytes)"
        )));
    }
    reader.seek(SeekFrom::Start(0))?;
    let mut hdr_buf = [0u8; RPK_HEADER_LEN];
    reader.read_exact(&mut hdr_buf)?;
    let hdr = RpkHeader::decode(&hdr_buf)?;
    if hdr.dict_len == 0 {
        return Ok(None);
    }
    if hdr.dict_len > MAX_RPK_DICT_BYTES {
        return Err(RpkError::InvalidFormat(format!(
            "Zstd dictionary length {} exceeds safety limit {MAX_RPK_DICT_BYTES}",
            hdr.dict_len
        )));
    }
    let dict_end = (RPK_HEADER_LEN as u64)
        .checked_add(hdr.dict_len as u64)
        .ok_or_else(|| RpkError::InvalidFormat("dictionary range overflow".into()))?;
    if dict_end > file_len {
        return Err(RpkError::InvalidFormat(format!(
            "Zstd dictionary range exceeds .rpk file bounds ({dict_end} > {file_len})"
        )));
    }
    reader.seek(SeekFrom::Start(RPK_HEADER_LEN as u64))?;
    let mut dict = vec![0u8; hdr.dict_len as usize];
    reader.read_exact(&mut dict)?;
    let actual: [u8; 32] = Sha256::digest(&dict).into();
    if actual != hdr.dict_sha256 {
        return Err(RpkError::DictionaryMismatch {
            expected: hex::encode(hdr.dict_sha256),
            actual: hex::encode(actual),
        });
    }
    Ok(Some((hdr.dict_sha256, dict)))
}

/// Extracts the trained Zstd dictionary directly from a raw Piece 0 byte buffer fetched over P2P.
pub fn parse_rpk_dictionary_from_piece0(
    piece0_bytes: &[u8],
) -> Result<Option<RpkDictionary>, RpkError> {
    let hdr = RpkHeader::decode(piece0_bytes)?;
    if hdr.dict_len == 0 {
        return Ok(None);
    }
    if hdr.dict_len > MAX_RPK_DICT_BYTES {
        return Err(RpkError::InvalidFormat(format!(
            "Zstd dictionary length {} exceeds safety limit {MAX_RPK_DICT_BYTES}",
            hdr.dict_len
        )));
    }
    let end = RPK_HEADER_LEN
        .checked_add(hdr.dict_len as usize)
        .ok_or_else(|| RpkError::InvalidFormat("Piece 0 dictionary range overflow".into()))?;
    if end > piece0_bytes.len() {
        return Err(RpkError::InvalidFormat(format!(
            "Piece 0 truncated before end of Zstd dictionary ({end} > {})",
            piece0_bytes.len()
        )));
    }
    let dict = piece0_bytes[RPK_HEADER_LEN..end].to_vec();
    let actual: [u8; 32] = Sha256::digest(&dict).into();
    if actual != hdr.dict_sha256 {
        return Err(RpkError::DictionaryMismatch {
            expected: hex::encode(hdr.dict_sha256),
            actual: hex::encode(actual),
        });
    }
    Ok(Some((hdr.dict_sha256, dict)))
}

/// Decompresses a single piece-aligned `RPF1` solid frame slice and extracts entry `entry_index`.
///
/// Works directly on the raw byte slice returned by `bt-slicer` from a 1–2 piece BitTorrent fetch!
pub fn decode_rpk_frame_entry(
    frame_wire_bytes: &[u8],
    entry_index: u16,
    dict_bytes: Option<&[u8]>,
) -> Result<RpkDecodedEntry, RpkError> {
    decode_rpk_frame_entry_with_custom_codec(
        frame_wire_bytes,
        entry_index,
        dict_bytes,
        |flag, _, _, _| Err(RpkError::UnsupportedCodec(flag)),
    )
}

/// Same as [`decode_rpk_frame_entry`], accepting a pluggable `custom_decompress` callback for
/// Stage B codecs such as `CompressionFlag::NeuralAns` while keeping `container-index` lightweight.
pub fn decode_rpk_frame_entry_with_custom_codec<F>(
    frame_wire_bytes: &[u8],
    entry_index: u16,
    dict_bytes: Option<&[u8]>,
    mut custom_decompress: F,
) -> Result<RpkDecodedEntry, RpkError>
where
    F: FnMut(CompressionFlag, &[u8; 32], &[u8], usize) -> Result<Vec<u8>, RpkError>,
{
    let hdr = RpfFrameHeader::decode(frame_wire_bytes)?;
    let payload_end = RPF_HEADER_LEN
        .checked_add(hdr.compressed_len as usize)
        .ok_or_else(|| RpkError::InvalidFrame("RPF1 compressed_len overflow".into()))?;
    if payload_end > frame_wire_bytes.len() {
        return Err(RpkError::InvalidFrame(format!(
            "truncated RPF1 frame: expected {payload_end} bytes, got {}",
            frame_wire_bytes.len()
        )));
    }
    if hdr.uncompressed_len as usize > MAX_RPK_FRAME_UNCOMPRESSED {
        return Err(RpkError::InvalidFrame(format!(
            "RPF1 uncompressed length {} exceeds safety guard",
            hdr.uncompressed_len
        )));
    }

    let compressed = &frame_wire_bytes[RPF_HEADER_LEN..payload_end];
    let uncompressed = match hdr.compression_flag {
        CompressionFlag::None => compressed.to_vec(),
        CompressionFlag::ZipZstd => {
            zstd_decompress_bounded(compressed, None, hdr.uncompressed_len as usize).map_err(
                |e| RpkError::InvalidFrame(format!("zstd solid frame decompress failed: {e}")),
            )?
        }
        CompressionFlag::ZstdDict => {
            let dict = dict_bytes.ok_or_else(|| RpkError::MissingDictionary {
                dict_sha256: hex::encode(hdr.dict_sha256),
            })?;
            let actual_dict_sha: [u8; 32] = Sha256::digest(dict).into();
            if hdr.dict_sha256 != [0u8; 32] && actual_dict_sha != hdr.dict_sha256 {
                return Err(RpkError::DictionaryMismatch {
                    expected: hex::encode(hdr.dict_sha256),
                    actual: hex::encode(actual_dict_sha),
                });
            }
            zstd_decompress_bounded(compressed, Some(dict), hdr.uncompressed_len as usize)
                .map_err(|e| {
                    RpkError::InvalidFrame(format!("zstd dict frame decompress failed: {e}"))
                })?
        }
        other => custom_decompress(
            other,
            &hdr.dict_sha256,
            compressed,
            hdr.uncompressed_len as usize,
        )?,
    };

    if uncompressed.len() != hdr.uncompressed_len as usize {
        return Err(RpkError::InvalidFrame(format!(
            "decompressed frame length mismatch: expected {}, got {}",
            hdr.uncompressed_len,
            uncompressed.len()
        )));
    }
    let actual_crc = crc32fast::hash(&uncompressed);
    if actual_crc != hdr.uncompressed_crc32 {
        return Err(RpkError::Crc32Mismatch {
            expected: hdr.uncompressed_crc32,
            actual: actual_crc,
        });
    }

    extract_entry_from_solid_block(&uncompressed, entry_index)
}

/// Parses the decompressed solid frame inner directory and extracts entry `entry_index`.
fn extract_entry_from_solid_block(
    block: &[u8],
    entry_index: u16,
) -> Result<RpkDecodedEntry, RpkError> {
    if block.len() < 2 {
        return Err(RpkError::InvalidFrame("solid block missing entry_count".into()));
    }
    let entry_count = u16::from_le_bytes([block[0], block[1]]);
    if entry_index >= entry_count {
        return Err(RpkError::EntryOutOfBounds {
            entry_index,
            entry_count,
        });
    }

    let dir_bytes_len = (entry_count as usize)
        .checked_mul(RPF_DIR_ENTRY_LEN)
        .and_then(|n| n.checked_add(2))
        .ok_or_else(|| RpkError::InvalidFrame("solid block directory size overflow".into()))?;
    if dir_bytes_len > block.len() {
        return Err(RpkError::InvalidFrame(
            "solid block truncated inside entry directory".into(),
        ));
    }
    let arena = &block[dir_bytes_len..];

    let read_dir = |idx: u16| -> Result<(u8, u16, usize, usize), RpkError> {
        let off = 2 + (idx as usize) * RPF_DIR_ENTRY_LEN;
        let kind = block[off];
        let base_idx = u16::from_le_bytes([block[off + 1], block[off + 2]]);
        // [off+3 .. off+35] is raw 32-byte edition_id
        let payload_off = u32::from_le_bytes([
            block[off + 35],
            block[off + 36],
            block[off + 37],
            block[off + 38],
        ]) as usize;
        let payload_len = u32::from_le_bytes([
            block[off + 39],
            block[off + 40],
            block[off + 41],
            block[off + 42],
        ]) as usize;
        let end = payload_off
            .checked_add(payload_len)
            .ok_or_else(|| RpkError::InvalidFrame("solid block payload offset overflow".into()))?;
        if end > arena.len() {
            return Err(RpkError::InvalidFrame(format!(
                "solid block entry {idx} range {payload_off}..{end} exceeds arena {}",
                arena.len()
            )));
        }
        Ok((kind, base_idx, payload_off, payload_len))
    };

    let (kind, base_idx, off, len) = read_dir(entry_index)?;
    match kind {
        RPK_ENTRY_KIND_FULL_RBK => Ok(RpkDecodedEntry::FullRbk(arena[off..off + len].to_vec())),
        RPK_ENTRY_KIND_EDITION_DELTA => {
            if base_idx >= entry_count {
                return Err(RpkError::EntryOutOfBounds {
                    entry_index: base_idx,
                    entry_count,
                });
            }
            let (base_kind, _, base_off, base_len) = read_dir(base_idx)?;
            if base_kind != RPK_ENTRY_KIND_FULL_RBK {
                return Err(RpkError::InvalidFrame(format!(
                    "delta entry {entry_index} references non-base entry {base_idx}"
                )));
            }
            Ok(RpkDecodedEntry::EditionDelta {
                base_rbk_bytes: arena[base_off..base_off + base_len].to_vec(),
                delta_bytes: arena[off..off + len].to_vec(),
            })
        }
        other => Err(RpkError::InvalidFrame(format!(
            "unknown solid frame entry kind {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn scan_rpk_rejects_footer_offset_overflow_and_invalid_bounds() {
        let mut buf = vec![0u8; RPK_HEADER_LEN + RPK_TRAILER_LEN];
        let hdr = RpkHeader {
            schema_version: RPK_SCHEMA_VERSION,
            piece_length: 16_384,
            flags: 0,
            dict_len: 0,
            dict_sha256: [0u8; 32],
        };
        buf[..RPK_HEADER_LEN].copy_from_slice(&hdr.encode());
        let trailer = RpkTrailer {
            footer_offset: u64::MAX - 8,
            footer_len: 32,
            footer_uncompressed_len: 128,
            footer_crc32: 0,
            dict_offset: 0,
            dict_len: 0,
            piece_length: 16_384,
            flags: 0,
        };
        buf[RPK_HEADER_LEN..].copy_from_slice(&trailer.encode());
        let err = scan_rpk(&mut Cursor::new(&buf)).unwrap_err();
        assert!(err.to_string().contains("overflow"), "unexpected error: {err}");

        // footer_offset overlapping header
        let trailer_hdr = RpkTrailer {
            footer_offset: 0,
            footer_len: 16,
            ..trailer
        };
        buf[RPK_HEADER_LEN..].copy_from_slice(&trailer_hdr.encode());
        let err2 = scan_rpk(&mut Cursor::new(&buf)).unwrap_err();
        assert!(err2.to_string().contains("overlaps"), "unexpected error: {err2}");
    }

    #[test]
    fn read_rpk_dictionary_rejects_four_gib_dict_len_without_allocating() {
        let mut buf = vec![0u8; RPK_HEADER_LEN + RPK_TRAILER_LEN];
        let hdr = RpkHeader {
            schema_version: RPK_SCHEMA_VERSION,
            piece_length: 16_384,
            flags: RPK_FLAG_HAS_ZSTD_DICT,
            dict_len: u32::MAX,
            dict_sha256: [0u8; 32],
        };
        buf[..RPK_HEADER_LEN].copy_from_slice(&hdr.encode());
        let err = read_rpk_dictionary(&mut Cursor::new(&buf)).unwrap_err();
        assert!(err.to_string().contains("safety limit"), "unexpected error: {err}");
        let err2 = parse_rpk_dictionary_from_piece0(&buf).unwrap_err();
        assert!(err2.to_string().contains("safety limit"), "unexpected error: {err2}");
    }

    #[test]
    fn decode_rpk_frame_entry_rejects_huge_uncompressed_len_and_zstd_bomb() {
        let zeros = vec![0u8; 256 * 1024];
        let comp = zstd::bulk::compress(&zeros, 3).unwrap();

        let mut frame = Vec::with_capacity(RPF_HEADER_LEN + comp.len());
        let hdr_huge = RpfFrameHeader {
            compression_flag: CompressionFlag::ZipZstd,
            flags: 0,
            entry_count: 1,
            uncompressed_len: u32::MAX,
            compressed_len: comp.len() as u32,
            uncompressed_crc32: 0,
            dict_sha256: [0u8; 32],
        };
        frame.extend_from_slice(&hdr_huge.encode());
        frame.extend_from_slice(&comp);
        let err = decode_rpk_frame_entry(&frame, 0, None).unwrap_err();
        assert!(err.to_string().contains("safety guard"), "unexpected error: {err}");

        // Claim tiny uncompressed_len (1024) for 256 KiB zstd payload -> bomb rejected!
        let hdr_bomb = RpfFrameHeader {
            uncompressed_len: 1024,
            ..hdr_huge
        };
        frame[..RPF_HEADER_LEN].copy_from_slice(&hdr_bomb.encode());
        let err2 = decode_rpk_frame_entry(&frame, 0, None).unwrap_err();
        assert!(err2.to_string().contains("safety limit"), "unexpected error: {err2}");
    }
}
