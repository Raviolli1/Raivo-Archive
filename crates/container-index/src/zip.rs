//! Zero-unpacking `.zip` and ZIP64 Central Directory + Local File Header scanner.
//!
//! Locates the End of Central Directory (and ZIP64 EOCD Locator/Record for >4 GiB
//! archives), reads every Central Directory header, then resolves each entry's
//! 30-byte Local File Header to calculate the exact compressed payload byte offset
//! so Phase 2 piece-slicing can fetch raw/DEFLATE payloads in a single pass.

use std::io::{self, Read, Seek, SeekFrom};

use archive_schema::{CompressionFlag, FileDigests, MultiHasher};
use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use thiserror::Error;

const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const CD_ENTRY_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;

const EOCD_MIN_LEN: u64 = 22;
const MAX_ZIP_COMMENT: u64 = 65_535;
const ZIP64_LOCATOR_LEN: u64 = 20;
const ZIP64_EOCD_MIN_LEN: u64 = 56;

/// Maximum trailing bytes to fetch from a remote `.zip`/ZIP64 file in a single
/// tail request to locate the EOCD, optional 20-byte ZIP64 locator, and adjacent
/// 56-byte ZIP64 EOCD record (`65_535 + 22 + 20 + 56 = 65_633` bytes).
pub const ZIP_TAIL_WINDOW_MAX: u64 =
    MAX_ZIP_COMMENT + EOCD_MIN_LEN + ZIP64_LOCATOR_LEN + ZIP64_EOCD_MIN_LEN;
/// Maximum allowed ZIP Central Directory byte size (`128 MiB`) to prevent allocation bombs.
pub const MAX_ZIP_CENTRAL_DIRECTORY_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ZipScanError {
    #[error("I/O error scanning ZIP: {0}")]
    Io(#[from] io::Error),
    #[error("could not locate ZIP End of Central Directory record")]
    MissingEocd,
    #[error("corrupt ZIP structure: {0}")]
    Corrupt(String),
    #[error("CRC-32 mismatch for '{path}': expected {expected:#010x}, got {actual:#010x}")]
    CrcMismatch {
        path: String,
        expected: u32,
        actual: u32,
    },
    #[error("cannot hash payload for '{path}': unsupported ZIP compression method {method}")]
    UnsupportedCompressionForHashing { path: String, method: u16 },
}

/// Result of inspecting only the trailing tail window of a `.zip` / ZIP64 archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZipTailLocation {
    /// Central Directory offset and byte length are fully resolved.
    CentralDirectory {
        cd_offset: u64,
        cd_size: u64,
        total_entries: u64,
    },
    /// ZIP64 EOCD record sits before the fetched tail window; fetch 56 bytes at
    /// `z64_eocd_offset` and pass them to [`parse_zip64_eocd_record`].
    NeedsZip64Eocd { z64_eocd_offset: u64 },
}

/// Central Directory metadata for one non-directory ZIP member, parsed strictly
/// from the Central Directory buffer without seeking to Local File Headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipCdEntry {
    pub path: String,
    pub local_header_offset: u64,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub compression_flag: CompressionFlag,
    pub raw_compression_method: u16,
    pub crc32: u32,
    pub name_len: u16,
    pub cd_extra_len: u16,
}

/// Exact location and header metadata of a file entry inside a `.zip` / ZIP64 archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntryLocation {
    pub path: String,
    pub local_header_offset: u64,
    /// Exact starting byte offset of the (possibly compressed) payload inside the `.zip`.
    pub payload_offset: u64,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub compression_flag: CompressionFlag,
    pub raw_compression_method: u16,
    pub crc32: u32,
    /// Optional cryptographic digests of the uncompressed payload if `hash_payloads == true`.
    pub digests: Option<FileDigests>,
}

/// Parses a 56-byte ZIP64 End of Central Directory record and returns
/// `(cd_offset, cd_size, total_entries)`.
pub fn parse_zip64_eocd_record(z64: &[u8], file_len: u64) -> Result<(u64, u64, u64), ZipScanError> {
    if z64.len() < ZIP64_EOCD_MIN_LEN as usize {
        return Err(ZipScanError::Corrupt(format!(
            "truncated ZIP64 EOCD record: expected >= 56 bytes, got {}",
            z64.len()
        )));
    }
    if read_u32_le(z64, 0) != ZIP64_EOCD_SIG {
        return Err(ZipScanError::Corrupt(
            "invalid ZIP64 EOCD signature".to_string(),
        ));
    }
    let total_entries = read_u64_le(z64, 32);
    let cd_size = read_u64_le(z64, 40);
    let cd_offset = read_u64_le(z64, 48);
    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > file_len)
    {
        return Err(ZipScanError::Corrupt(format!(
            "ZIP64 Central Directory range [{cd_offset}..+{cd_size}) exceeds file length {file_len}"
        )));
    }
    Ok((cd_offset, cd_size, total_entries))
}

/// Locates the Central Directory using ONLY a trailing tail slice `[tail_start_offset..file_len)`.
///
/// Designed for zero-full-download remote BitTorrent ZIP-tail harvesting where only the
/// final `<= ZIP_TAIL_WINDOW_MAX` bytes of a multi-GB `.zip` have been fetched.
pub fn locate_zip_central_directory_from_tail(
    tail: &[u8],
    tail_start_offset: u64,
    file_len: u64,
) -> Result<ZipTailLocation, ZipScanError> {
    if file_len < EOCD_MIN_LEN || tail.len() < EOCD_MIN_LEN as usize {
        return Err(ZipScanError::MissingEocd);
    }
    if tail_start_offset
        .checked_add(tail.len() as u64)
        .is_none_or(|end| end != file_len)
    {
        return Err(ZipScanError::Corrupt(format!(
            "ZIP tail window [{tail_start_offset}..+{}) does not end at file_len {file_len}",
            tail.len()
        )));
    }

    let eocd_rel = find_eocd(tail).ok_or(ZipScanError::MissingEocd)?;
    let eocd_abs = tail_start_offset
        .checked_add(eocd_rel as u64)
        .ok_or_else(|| ZipScanError::Corrupt("EOCD offset overflow".into()))?;
    let eocd_end = eocd_rel
        .checked_add(EOCD_MIN_LEN as usize)
        .filter(|&end| end <= tail.len())
        .ok_or_else(|| ZipScanError::Corrupt("EOCD truncated in tail buffer".into()))?;
    let eocd = &tail[eocd_rel..eocd_end];

    let total_entries = read_u16_le(eocd, 10) as u64;
    let cd_size = read_u32_le(eocd, 12) as u64;
    let cd_offset = read_u32_le(eocd, 16) as u64;

    if eocd_abs >= ZIP64_LOCATOR_LEN && eocd_rel >= ZIP64_LOCATOR_LEN as usize {
        let loc_rel = eocd_rel - ZIP64_LOCATOR_LEN as usize;
        let loc = &tail[loc_rel..eocd_rel];
        if read_u32_le(loc, 0) == ZIP64_LOCATOR_SIG {
            let z64_eocd_offset = read_u64_le(loc, 8);
            if z64_eocd_offset
                .checked_add(ZIP64_EOCD_MIN_LEN)
                .is_none_or(|end| end > file_len)
            {
                return Err(ZipScanError::Corrupt(format!(
                    "ZIP64 EOCD offset {z64_eocd_offset} out of bounds for file length {file_len}"
                )));
            }
            if z64_eocd_offset >= tail_start_offset {
                let z64_rel = usize::try_from(z64_eocd_offset - tail_start_offset).map_err(|_| {
                    ZipScanError::Corrupt("ZIP64 EOCD relative offset overflow".into())
                })?;
                let z64_end = z64_rel
                    .checked_add(ZIP64_EOCD_MIN_LEN as usize)
                    .ok_or_else(|| {
                        ZipScanError::Corrupt("ZIP64 EOCD end offset overflow".into())
                    })?;
                if z64_end <= tail.len() {
                    let (z_cd_off, z_cd_size, z_entries) =
                        parse_zip64_eocd_record(&tail[z64_rel..z64_end], file_len)?;
                    return Ok(ZipTailLocation::CentralDirectory {
                        cd_offset: z_cd_off,
                        cd_size: z_cd_size,
                        total_entries: z_entries,
                    });
                }
            }
            return Ok(ZipTailLocation::NeedsZip64Eocd { z64_eocd_offset });
        }
    }

    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > file_len)
    {
        return Err(ZipScanError::Corrupt(format!(
            "Central Directory range [{cd_offset}..+{cd_size}) exceeds file length {file_len}"
        )));
    }

    Ok(ZipTailLocation::CentralDirectory {
        cd_offset,
        cd_size,
        total_entries,
    })
}

/// Parses every non-directory member from a raw ZIP / ZIP64 Central Directory buffer
/// without reading any Local File Headers from the middle of the archive.
pub fn parse_zip_central_directory_bytes(
    cd_buf: &[u8],
    file_len: u64,
) -> Result<Vec<ZipCdEntry>, ZipScanError> {
    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos < cd_buf.len() {
        let name_start = pos
            .checked_add(46)
            .filter(|&end| end <= cd_buf.len())
            .ok_or_else(|| {
                ZipScanError::Corrupt(format!(
                    "truncated Central Directory entry at CD offset {pos}"
                ))
            })?;
        let sig = read_u32_le(cd_buf, pos);
        if sig != CD_ENTRY_SIG {
            return Err(ZipScanError::Corrupt(format!(
                "unexpected CD signature {sig:#010x} at CD offset {pos}"
            )));
        }

        let compression_method = read_u16_le(cd_buf, pos + 10);
        let crc32 = read_u32_le(cd_buf, pos + 16);
        let comp_32 = read_u32_le(cd_buf, pos + 20);
        let uncomp_32 = read_u32_le(cd_buf, pos + 24);
        let name_len = read_u16_le(cd_buf, pos + 28);
        let extra_len = read_u16_le(cd_buf, pos + 30);
        let comment_len = read_u16_le(cd_buf, pos + 32) as usize;
        let lfh_32 = read_u32_le(cd_buf, pos + 42);

        let extra_start = name_start
            .checked_add(name_len as usize)
            .ok_or_else(|| ZipScanError::Corrupt("CD entry name length overflow".into()))?;
        let extra_end = extra_start
            .checked_add(extra_len as usize)
            .ok_or_else(|| ZipScanError::Corrupt("CD entry extra length overflow".into()))?;
        let next_pos = extra_end
            .checked_add(comment_len)
            .ok_or_else(|| ZipScanError::Corrupt("CD entry comment length overflow".into()))?;
        if next_pos > cd_buf.len() {
            return Err(ZipScanError::Corrupt(format!(
                "CD entry variable fields overflow CD buffer at offset {pos}"
            )));
        }

        let path = String::from_utf8_lossy(&cd_buf[name_start..extra_start]).into_owned();
        let extra = &cd_buf[extra_start..extra_end];

        let mut uncompressed_size = uncomp_32 as u64;
        let mut compressed_size = comp_32 as u64;
        let mut local_header_offset = lfh_32 as u64;

        // Parse ZIP64 Extended Information Extra Field (Tag 0x0001) if any sentinel is 0xFFFF_FFFF.
        if uncomp_32 == u32::MAX || comp_32 == u32::MAX || lfh_32 == u32::MAX {
            apply_zip64_extra(
                extra,
                uncomp_32 == u32::MAX,
                comp_32 == u32::MAX,
                lfh_32 == u32::MAX,
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_header_offset,
            )?;
        }

        pos = next_pos;

        // Skip directory entries.
        if path.ends_with('/') {
            continue;
        }
        if local_header_offset
            .checked_add(30)
            .is_none_or(|end| end > file_len)
        {
            return Err(ZipScanError::Corrupt(format!(
                "LFH offset {local_header_offset} out of bounds for '{path}'"
            )));
        }

        entries.push(ZipCdEntry {
            path,
            local_header_offset,
            compressed_size,
            uncompressed_size,
            compression_flag: CompressionFlag::from_zip_method(compression_method),
            raw_compression_method: compression_method,
            crc32,
            name_len,
            cd_extra_len: extra_len,
        });
    }
    Ok(entries)
}

/// Resolves a tail-harvested ZIP member's actual compressed payload slice at extraction
/// time by reading the 30-byte Local File Header at `lfh_rel_offset` inside `buf`
/// (skipping variable-length LFH filename + extra fields) and returning `&buf[payload..+compressed_size]`.
pub fn resolve_lfh_payload_slice(
    buf: &[u8],
    lfh_rel_offset: usize,
    compressed_size: u64,
) -> Result<&[u8], ZipScanError> {
    if lfh_rel_offset
        .checked_add(30)
        .is_none_or(|end| end > buf.len())
    {
        return Err(ZipScanError::Corrupt(format!(
            "ZIP Local File Header at offset {lfh_rel_offset} exceeds buffer length {}",
            buf.len()
        )));
    }
    let sig = read_u32_le(buf, lfh_rel_offset);
    if sig != LFH_SIG {
        return Err(ZipScanError::Corrupt(format!(
            "invalid ZIP Local File Header signature {sig:#010x} at offset {lfh_rel_offset}"
        )));
    }
    let lfh_name_len = read_u16_le(buf, lfh_rel_offset + 26) as usize;
    let lfh_extra_len = read_u16_le(buf, lfh_rel_offset + 28) as usize;
    let payload_start = lfh_rel_offset
        .checked_add(30)
        .and_then(|v| v.checked_add(lfh_name_len))
        .and_then(|v| v.checked_add(lfh_extra_len))
        .ok_or_else(|| ZipScanError::Corrupt("ZIP LFH offset overflow".into()))?;
    let comp_usize = usize::try_from(compressed_size)
        .map_err(|_| ZipScanError::Corrupt("ZIP compressed size overflows usize".into()))?;
    let payload_end = payload_start
        .checked_add(comp_usize)
        .ok_or_else(|| ZipScanError::Corrupt("ZIP payload range overflow".into()))?;
    if payload_end > buf.len() {
        return Err(ZipScanError::Corrupt(format!(
            "ZIP payload range {payload_start}..{payload_end} exceeds fetched piece bytes {}",
            buf.len()
        )));
    }
    Ok(&buf[payload_start..payload_end])
}

/// Returns `true` when `record` was produced by remote ZIP-tail harvesting where
/// `container_byte_offset == local_header_offset` (so slice-time LFH resolution is needed).
pub fn is_deferred_lfh_zip_record(record: &archive_schema::ContainerOffsetRecord) -> bool {
    record.container_type == archive_schema::ContainerType::Zip
        && record.local_header_offset == Some(record.container_byte_offset)
}

/// Scans a `.zip` or ZIP64 container without unpacking payloads.
pub fn scan_zip<R: Read + Seek>(
    reader: &mut R,
    hash_payloads: bool,
) -> Result<Vec<ZipEntryLocation>, ZipScanError> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len < EOCD_MIN_LEN {
        return Err(ZipScanError::MissingEocd);
    }

    // Locate EOCD (and adjacent ZIP64 Locator/EOCD) in the trailing window.
    let search_window = file_len.min(ZIP_TAIL_WINDOW_MAX) as usize;
    let window_start = file_len - search_window as u64;
    reader.seek(SeekFrom::Start(window_start))?;
    let mut tail = vec![0u8; search_window];
    reader.read_exact(&mut tail)?;

    let (cd_offset, cd_size) =
        match locate_zip_central_directory_from_tail(&tail, window_start, file_len)? {
            ZipTailLocation::CentralDirectory {
                cd_offset,
                cd_size,
                ..
            } => (cd_offset, cd_size),
            ZipTailLocation::NeedsZip64Eocd { z64_eocd_offset } => {
                reader.seek(SeekFrom::Start(z64_eocd_offset))?;
                let mut z64 = [0u8; 56];
                reader.read_exact(&mut z64)?;
                let (off, sz, _) = parse_zip64_eocd_record(&z64, file_len)?;
                (off, sz)
            }
        };

    // Read the entire Central Directory (bounded to guard against corrupt/hostile multi-GB CD sizes).
    if cd_size > MAX_ZIP_CENTRAL_DIRECTORY_BYTES {
        return Err(ZipScanError::Corrupt(format!(
            "ZIP Central Directory size {cd_size} exceeds safety limit {MAX_ZIP_CENTRAL_DIRECTORY_BYTES}"
        )));
    }
    reader.seek(SeekFrom::Start(cd_offset))?;
    let mut cd_buf = vec![0u8; cd_size as usize];
    reader.read_exact(&mut cd_buf)?;

    let raw_entries = parse_zip_central_directory_bytes(&cd_buf, file_len)?;

    // Resolve exact Local File Header lengths so payload_offset is 100% exact.
    let mut results = Vec::with_capacity(raw_entries.len().min(4096));
    let mut lfh = [0u8; 30];
    let mut copy_buf = if hash_payloads {
        vec![0u8; 64 * 1024]
    } else {
        Vec::new()
    };

    for entry in raw_entries {
        let lfh_end = entry
            .local_header_offset
            .checked_add(30)
            .ok_or_else(|| ZipScanError::Corrupt("LFH offset overflow".into()))?;
        if lfh_end > file_len {
            return Err(ZipScanError::Corrupt(format!(
                "LFH offset {} out of bounds for '{}'",
                entry.local_header_offset, entry.path
            )));
        }
        reader.seek(SeekFrom::Start(entry.local_header_offset))?;
        reader.read_exact(&mut lfh)?;
        if read_u32_le(&lfh, 0) != LFH_SIG {
            return Err(ZipScanError::Corrupt(format!(
                "invalid LFH signature at offset {} for '{}'",
                entry.local_header_offset, entry.path
            )));
        }

        let lfh_name_len = read_u16_le(&lfh, 26) as u64;
        let lfh_extra_len = read_u16_le(&lfh, 28) as u64;
        let payload_offset = lfh_end
            .checked_add(lfh_name_len)
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| ZipScanError::Corrupt("payload offset overflow".into()))?;

        if payload_offset.checked_add(entry.compressed_size).is_none_or(|e| e > file_len) {
            return Err(ZipScanError::Corrupt(format!(
                "payload range [{}..+{}) out of bounds for '{}'",
                payload_offset, entry.compressed_size, entry.path
            )));
        }

        let compression_flag = entry.compression_flag;

        let digests = if hash_payloads {
            reader.seek(SeekFrom::Start(payload_offset))?;
            let limited = reader.by_ref().take(entry.compressed_size);
            let d = match compression_flag {
                CompressionFlag::None => hash_and_check_crc(
                    limited,
                    entry.crc32,
                    entry.uncompressed_size,
                    &entry.path,
                    &mut copy_buf,
                )?,
                CompressionFlag::ZipDeflate => {
                    let decoder = DeflateDecoder::new(limited);
                    hash_and_check_crc(
                        decoder,
                        entry.crc32,
                        entry.uncompressed_size,
                        &entry.path,
                        &mut copy_buf,
                    )?
                }
                _ => {
                    return Err(ZipScanError::UnsupportedCompressionForHashing {
                        path: entry.path,
                        method: entry.raw_compression_method,
                    });
                }
            };
            Some(d)
        } else {
            None
        };

        results.push(ZipEntryLocation {
            path: entry.path,
            local_header_offset: entry.local_header_offset,
            payload_offset,
            compressed_size: entry.compressed_size,
            uncompressed_size: entry.uncompressed_size,
            compression_flag,
            raw_compression_method: entry.raw_compression_method,
            crc32: entry.crc32,
            digests,
        });
    }

    Ok(results)
}

fn find_eocd(tail: &[u8]) -> Option<usize> {
    if tail.len() < 22 {
        return None;
    }
    for i in (0..=tail.len() - 22).rev() {
        if read_u32_le(tail, i) == EOCD_SIG {
            let comment_len = read_u16_le(tail, i + 20) as usize;
            if i.checked_add(22)
                .and_then(|v| v.checked_add(comment_len))
                == Some(tail.len())
            {
                return Some(i);
            }
        }
    }
    None
}

fn apply_zip64_extra(
    mut extra: &[u8],
    need_uncomp: bool,
    need_comp: bool,
    need_lfh: bool,
    uncompressed_size: &mut u64,
    compressed_size: &mut u64,
    local_header_offset: &mut u64,
) -> Result<(), ZipScanError> {
    while extra.len() >= 4 {
        let header_id = read_u16_le(extra, 0);
        let data_size = read_u16_le(extra, 2) as usize;
        let Some(end) = 4usize.checked_add(data_size).filter(|&e| e <= extra.len()) else {
            break;
        };
        let body = &extra[4..end];
        if header_id == 0x0001 {
            let mut cursor = 0usize;
            if need_uncomp {
                if cursor.checked_add(8).is_none_or(|e| e > body.len()) {
                    return Err(ZipScanError::Corrupt(
                        "truncated ZIP64 extra field (uncompressed size)".into(),
                    ));
                }
                *uncompressed_size = read_u64_le(body, cursor);
                cursor += 8;
            }
            if need_comp {
                if cursor.checked_add(8).is_none_or(|e| e > body.len()) {
                    return Err(ZipScanError::Corrupt(
                        "truncated ZIP64 extra field (compressed size)".into(),
                    ));
                }
                *compressed_size = read_u64_le(body, cursor);
                cursor += 8;
            }
            if need_lfh {
                if cursor.checked_add(8).is_none_or(|e| e > body.len()) {
                    return Err(ZipScanError::Corrupt(
                        "truncated ZIP64 extra field (local header offset)".into(),
                    ));
                }
                *local_header_offset = read_u64_le(body, cursor);
            }
            return Ok(());
        }
        extra = &extra[end..];
    }
    Err(ZipScanError::Corrupt(
        "ZIP64 sentinel present but 0x0001 extra field missing".into(),
    ))
}

fn hash_and_check_crc<R: Read>(
    stream: R,
    expected_crc: u32,
    expected_uncompressed: u64,
    path: &str,
    buf: &mut [u8],
) -> Result<FileDigests, ZipScanError> {
    let mut limited = stream.take(expected_uncompressed.saturating_add(1));
    let mut hasher = MultiHasher::new();
    let mut crc = Crc32Hasher::new();
    let mut total_read = 0u64;
    loop {
        let n = limited.read(buf)?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > expected_uncompressed {
            return Err(ZipScanError::Corrupt(format!(
                "ZIP entry '{path}' expanded beyond declared uncompressed size {expected_uncompressed}"
            )));
        }
        hasher.update(&buf[..n]);
        crc.update(&buf[..n]);
    }
    let actual_crc = crc.finalize();
    if actual_crc != expected_crc {
        return Err(ZipScanError::CrcMismatch {
            path: path.to_string(),
            expected: expected_crc,
            actual: actual_crc,
        });
    }
    Ok(hasher.finalize())
}

#[inline]
fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn read_u64_le(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

/// Builds a valid `.zip` buffer (supporting STORE and DEFLATE plus optional LFH extra padding
/// to verify LFH extra-field mismatch handling) for tests.
pub fn build_test_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    let mut out = Vec::new();
    struct CdRecord {
        name: Vec<u8>,
        method: u16,
        crc: u32,
        comp_size: u32,
        uncomp_size: u32,
        lfh_offset: u32,
    }
    let mut cd_records = Vec::new();

    for &(name, data, compress) in entries {
        let lfh_offset = out.len() as u32;
        let crc = crc32fast::hash(data);
        let (method, payload): (u16, Vec<u8>) = if compress {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            (8, enc.finish().unwrap())
        } else {
            (0, data.to_vec())
        };
        let name_bytes = name.as_bytes();
        // Deliberately include a 4-byte dummy LFH extra field that is NOT in the CD
        // to prove our scanner inspects the LFH rather than trusting CD extra_len!
        let lfh_extra = [0xAAu8, 0xBB, 0x00, 0x00];

        out.extend_from_slice(&LFH_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&(lfh_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&lfh_extra);
        out.extend_from_slice(&payload);

        cd_records.push(CdRecord {
            name: name_bytes.to_vec(),
            method,
            crc,
            comp_size: payload.len() as u32,
            uncomp_size: data.len() as u32,
            lfh_offset,
        });
    }

    let cd_offset = out.len() as u32;
    for r in &cd_records {
        out.extend_from_slice(&CD_ENTRY_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&r.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&r.crc.to_le_bytes());
        out.extend_from_slice(&r.comp_size.to_le_bytes());
        out.extend_from_slice(&r.uncomp_size.to_le_bytes());
        out.extend_from_slice(&(r.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len (differs from LFH!)
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&r.lfh_offset.to_le_bytes());
        out.extend_from_slice(&r.name);
    }
    let cd_size = (out.len() as u32) - cd_offset;

    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
    out.extend_from_slice(&(cd_records.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd_records.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn scans_store_and_deflate_with_lfh_extra_field() {
        let p1 = b"Raw stored PDF document content 1234567890";
        let p2 = b"Repeated scientific paper text repeated repeated repeated repeated!";
        let zip_bytes = build_test_zip(&[("paper1.pdf", p1, false), ("paper2.pdf", p2, true)]);

        let mut cursor = Cursor::new(&zip_bytes);
        let entries = scan_zip(&mut cursor, true).unwrap();
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].path, "paper1.pdf");
        assert_eq!(entries[0].compression_flag, CompressionFlag::None);
        assert_eq!(
            &zip_bytes[entries[0].payload_offset as usize
                ..(entries[0].payload_offset + entries[0].compressed_size) as usize],
            p1
        );

        assert_eq!(entries[1].path, "paper2.pdf");
        assert_eq!(entries[1].compression_flag, CompressionFlag::ZipDeflate);
        assert_eq!(entries[1].uncompressed_size, p2.len() as u64);
        assert!(entries[1].digests.is_some());
    }

    #[test]
    fn parses_zip64_eocd_and_extra_field_sentinels() {
        // Construct a valid ZIP64 archive using 0xFFFF_FFFF sentinels in CD + ZIP64 EOCD/Locator.
        let payload = b"ZIP64 scientific monograph payload bytes!";
        let crc = crc32fast::hash(payload);
        let name = b"monograph.pdf";
        let mut out = Vec::new();

        // LFH at offset 0
        let lfh_offset = 0u64;
        out.extend_from_slice(&LFH_SIG.to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes()); // version 4.5 (ZIP64)
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // STORE
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(payload);

        // Central Directory with ZIP64 0x0001 extra field for all 3 64-bit fields
        let cd_offset = out.len() as u64;
        let mut z64_extra = Vec::new();
        z64_extra.extend_from_slice(&0x0001u16.to_le_bytes());
        z64_extra.extend_from_slice(&24u16.to_le_bytes());
        z64_extra.extend_from_slice(&(payload.len() as u64).to_le_bytes()); // uncomp
        z64_extra.extend_from_slice(&(payload.len() as u64).to_le_bytes()); // comp
        z64_extra.extend_from_slice(&lfh_offset.to_le_bytes()); // lfh_offset

        out.extend_from_slice(&CD_ENTRY_SIG.to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // STORE
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes()); // sentinel comp
        out.extend_from_slice(&u32::MAX.to_le_bytes()); // sentinel uncomp
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(z64_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes()); // sentinel lfh_offset
        out.extend_from_slice(name);
        out.extend_from_slice(&z64_extra);
        let cd_size = out.len() as u64 - cd_offset;

        // ZIP64 EOCD Record (56 bytes)
        let z64_eocd_offset = out.len() as u64;
        out.extend_from_slice(&ZIP64_EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&44u64.to_le_bytes()); // remaining size
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&1u64.to_le_bytes()); // disk entries
        out.extend_from_slice(&1u64.to_le_bytes()); // total entries
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());

        // ZIP64 EOCD Locator (20 bytes)
        out.extend_from_slice(&ZIP64_LOCATOR_SIG.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&z64_eocd_offset.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());

        // Standard EOCD with 0xFFFF / 0xFFFF_FFFF sentinels
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&u16::MAX.to_le_bytes());
        out.extend_from_slice(&u16::MAX.to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());

        let mut cursor = Cursor::new(&out);
        let entries = scan_zip(&mut cursor, true).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "monograph.pdf");
        assert_eq!(entries[0].uncompressed_size, payload.len() as u64);
        assert_eq!(
            &out[entries[0].payload_offset as usize
                ..(entries[0].payload_offset + entries[0].compressed_size) as usize],
            payload
        );
    }

    #[test]
    fn zip64_locator_with_u64_max_offset_returns_corrupt_not_panic() {
        for bad_offset in [u64::MAX, u64::MAX - 10] {
            let mut tail = Vec::new();
            // ZIP64 EOCD Locator (20 bytes)
            tail.extend_from_slice(&ZIP64_LOCATOR_SIG.to_le_bytes());
            tail.extend_from_slice(&0u32.to_le_bytes());
            tail.extend_from_slice(&bad_offset.to_le_bytes());
            tail.extend_from_slice(&1u32.to_le_bytes());
            // Standard EOCD (22 bytes)
            tail.extend_from_slice(&EOCD_SIG.to_le_bytes());
            tail.extend_from_slice(&0u16.to_le_bytes());
            tail.extend_from_slice(&0u16.to_le_bytes());
            tail.extend_from_slice(&u16::MAX.to_le_bytes());
            tail.extend_from_slice(&u16::MAX.to_le_bytes());
            tail.extend_from_slice(&u32::MAX.to_le_bytes());
            tail.extend_from_slice(&u32::MAX.to_le_bytes());
            tail.extend_from_slice(&0u16.to_le_bytes());

            let file_len = tail.len() as u64;
            let err = locate_zip_central_directory_from_tail(&tail, 0, file_len).unwrap_err();
            assert!(
                matches!(err, ZipScanError::Corrupt(_)),
                "expected Corrupt for offset {bad_offset}, got {err:?}"
            );
        }
    }
}
