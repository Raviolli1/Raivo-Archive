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

/// Scans a `.zip` or ZIP64 container without unpacking payloads.
pub fn scan_zip<R: Read + Seek>(
    reader: &mut R,
    hash_payloads: bool,
) -> Result<Vec<ZipEntryLocation>, ZipScanError> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len < EOCD_MIN_LEN {
        return Err(ZipScanError::MissingEocd);
    }

    // Locate EOCD in the trailing window (up to 65535-byte comment + 22-byte EOCD).
    let search_window = file_len.min(MAX_ZIP_COMMENT + EOCD_MIN_LEN) as usize;
    let window_start = file_len - search_window as u64;
    reader.seek(SeekFrom::Start(window_start))?;
    let mut tail = vec![0u8; search_window];
    reader.read_exact(&mut tail)?;

    let eocd_rel = find_eocd(&tail).ok_or(ZipScanError::MissingEocd)?;
    let eocd_abs = window_start + eocd_rel as u64;
    let eocd = &tail[eocd_rel..eocd_rel + 22];

    let mut total_entries = read_u16_le(eocd, 10) as u64;
    let mut cd_size = read_u32_le(eocd, 12) as u64;
    let mut cd_offset = read_u32_le(eocd, 16) as u64;

    // Check for ZIP64 EOCD Locator immediately preceding standard EOCD.
    if eocd_abs >= ZIP64_LOCATOR_LEN {
        let loc_offset = eocd_abs - ZIP64_LOCATOR_LEN;
        reader.seek(SeekFrom::Start(loc_offset))?;
        let mut loc = [0u8; 20];
        reader.read_exact(&mut loc)?;
        if read_u32_le(&loc, 0) == ZIP64_LOCATOR_SIG {
            let z64_eocd_offset = read_u64_le(&loc, 8);
            reader.seek(SeekFrom::Start(z64_eocd_offset))?;
            let mut z64 = [0u8; 56];
            reader.read_exact(&mut z64)?;
            if read_u32_le(&z64, 0) != ZIP64_EOCD_SIG {
                return Err(ZipScanError::Corrupt(format!(
                    "invalid ZIP64 EOCD signature at offset {z64_eocd_offset}"
                )));
            }
            total_entries = read_u64_le(&z64, 32);
            cd_size = read_u64_le(&z64, 40);
            cd_offset = read_u64_le(&z64, 48);
        }
    }

    if cd_offset.saturating_add(cd_size) > file_len {
        return Err(ZipScanError::Corrupt(format!(
            "Central Directory range [{cd_offset}..+{cd_size}) exceeds file length {file_len}"
        )));
    }

    // Read the entire Central Directory (typically tiny relative to payload bytes).
    reader.seek(SeekFrom::Start(cd_offset))?;
    let mut cd_buf = vec![0u8; cd_size as usize];
    reader.read_exact(&mut cd_buf)?;

    struct RawCdEntry {
        path: String,
        compression_method: u16,
        crc32: u32,
        compressed_size: u64,
        uncompressed_size: u64,
        local_header_offset: u64,
    }

    let mut raw_entries = Vec::with_capacity(total_entries.min(1_000_000) as usize);
    let mut pos = 0usize;
    while pos < cd_buf.len() {
        if pos + 46 > cd_buf.len() {
            return Err(ZipScanError::Corrupt(format!(
                "truncated Central Directory entry at CD offset {pos}"
            )));
        }
        let sig = read_u32_le(&cd_buf, pos);
        if sig != CD_ENTRY_SIG {
            return Err(ZipScanError::Corrupt(format!(
                "unexpected CD signature {sig:#010x} at CD offset {pos}"
            )));
        }

        let compression_method = read_u16_le(&cd_buf, pos + 10);
        let crc32 = read_u32_le(&cd_buf, pos + 16);
        let comp_32 = read_u32_le(&cd_buf, pos + 20);
        let uncomp_32 = read_u32_le(&cd_buf, pos + 24);
        let name_len = read_u16_le(&cd_buf, pos + 28) as usize;
        let extra_len = read_u16_le(&cd_buf, pos + 30) as usize;
        let comment_len = read_u16_le(&cd_buf, pos + 32) as usize;
        let lfh_32 = read_u32_le(&cd_buf, pos + 42);

        let name_start = pos + 46;
        let extra_start = name_start + name_len;
        let next_pos = extra_start + extra_len + comment_len;
        if next_pos > cd_buf.len() {
            return Err(ZipScanError::Corrupt(format!(
                "CD entry variable fields overflow CD buffer at offset {pos}"
            )));
        }

        let path = String::from_utf8_lossy(&cd_buf[name_start..extra_start]).into_owned();
        let extra = &cd_buf[extra_start..extra_start + extra_len];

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

        raw_entries.push(RawCdEntry {
            path,
            compression_method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
    }

    // Resolve exact Local File Header lengths so payload_offset is 100% exact.
    let mut results = Vec::with_capacity(raw_entries.len());
    let mut lfh = [0u8; 30];
    let mut copy_buf = if hash_payloads {
        vec![0u8; 64 * 1024]
    } else {
        Vec::new()
    };

    for entry in raw_entries {
        if entry.local_header_offset + 30 > file_len {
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
        let payload_offset = entry.local_header_offset + 30 + lfh_name_len + lfh_extra_len;

        if payload_offset.saturating_add(entry.compressed_size) > file_len {
            return Err(ZipScanError::Corrupt(format!(
                "payload range [{}..+{}) out of bounds for '{}'",
                payload_offset, entry.compressed_size, entry.path
            )));
        }

        let compression_flag = CompressionFlag::from_zip_method(entry.compression_method);

        let digests = if hash_payloads {
            reader.seek(SeekFrom::Start(payload_offset))?;
            let limited = reader.by_ref().take(entry.compressed_size);
            let d = match compression_flag {
                CompressionFlag::None => {
                    hash_and_check_crc(limited, entry.crc32, &entry.path, &mut copy_buf)?
                }
                CompressionFlag::ZipDeflate => {
                    let decoder = DeflateDecoder::new(limited);
                    hash_and_check_crc(decoder, entry.crc32, &entry.path, &mut copy_buf)?
                }
                _ => {
                    return Err(ZipScanError::UnsupportedCompressionForHashing {
                        path: entry.path,
                        method: entry.compression_method,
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
            raw_compression_method: entry.compression_method,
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
            if i + 22 + comment_len == tail.len() {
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
        if 4 + data_size > extra.len() {
            break;
        }
        let body = &extra[4..4 + data_size];
        if header_id == 0x0001 {
            let mut cursor = 0usize;
            if need_uncomp {
                if cursor + 8 > body.len() {
                    return Err(ZipScanError::Corrupt(
                        "truncated ZIP64 extra field (uncompressed size)".into(),
                    ));
                }
                *uncompressed_size = read_u64_le(body, cursor);
                cursor += 8;
            }
            if need_comp {
                if cursor + 8 > body.len() {
                    return Err(ZipScanError::Corrupt(
                        "truncated ZIP64 extra field (compressed size)".into(),
                    ));
                }
                *compressed_size = read_u64_le(body, cursor);
                cursor += 8;
            }
            if need_lfh {
                if cursor + 8 > body.len() {
                    return Err(ZipScanError::Corrupt(
                        "truncated ZIP64 extra field (local header offset)".into(),
                    ));
                }
                *local_header_offset = read_u64_le(body, cursor);
            }
            return Ok(());
        }
        extra = &extra[4 + data_size..];
    }
    Err(ZipScanError::Corrupt(
        "ZIP64 sentinel present but 0x0001 extra field missing".into(),
    ))
}

fn hash_and_check_crc<R: Read>(
    mut stream: R,
    expected_crc: u32,
    path: &str,
    buf: &mut [u8],
) -> Result<FileDigests, ZipScanError> {
    let mut hasher = MultiHasher::new();
    let mut crc = Crc32Hasher::new();
    loop {
        let n = stream.read(buf)?;
        if n == 0 {
            break;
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
}
