//! Streaming uncompressed `.tar` container byte-offset scanner.
//!
//! Supports POSIX `ustar` (prefix + name), GNU LongName (`'L'`), GNU base-256
//! binary sizes (for files >= 8 GiB), and PAX Extended/Global Headers (`'x'`/`'g'`).
//!
//! When `hash_payloads == false`, payloads are skipped via `SeekFrom::Current`
//! so multi-gigabyte `.tar` containers scan at pure metadata seek speed with
//! zero payload buffering.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};

use archive_schema::{FileDigests, MultiHasher};
use thiserror::Error;

const TAR_BLOCK_SIZE: u64 = 512;

#[derive(Debug, Error)]
pub enum TarScanError {
    #[error("I/O error scanning TAR at offset {offset}: {source}")]
    Io {
        offset: u64,
        #[source]
        source: io::Error,
    },
    #[error("invalid TAR header checksum at offset {offset}: expected {expected:#o}, got {actual:#o}")]
    ChecksumMismatch {
        offset: u64,
        expected: u32,
        actual: u32,
    },
    #[error("invalid octal/binary size field in TAR header at offset {0}")]
    InvalidSize(u64),
    #[error("truncated TAR entry payload at offset {offset}: expected {expected} bytes")]
    TruncatedPayload { offset: u64, expected: u64 },
}

/// Metadata and exact byte offset of a regular file entry inside a `.tar` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarEntryLocation {
    pub path: String,
    /// Byte offset where the raw file payload begins (immediately after its 512-byte header).
    pub data_offset: u64,
    /// Exact byte length of the file payload.
    pub size: u64,
    /// Optional cryptographic digests computed if `hash_payloads == true`.
    pub digests: Option<FileDigests>,
}

/// Scans an uncompressed `.tar` stream, emitting every regular file entry's
/// exact byte offset and length (and optional SHA-256/MD5/BEP-52 digests).
pub fn scan_tar<R: Read + Seek>(
    reader: &mut R,
    hash_payloads: bool,
) -> Result<Vec<TarEntryLocation>, TarScanError> {
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| TarScanError::Io {
            offset: 0,
            source: e,
        })?;

    let mut entries = Vec::new();
    let mut header = [0u8; 512];
    let mut global_pax: HashMap<String, String> = HashMap::new();
    let mut next_pax: HashMap<String, String> = HashMap::new();
    let mut next_gnu_longname: Option<String> = None;
    let mut zero_blocks = 0u8;
    let mut hash_buf = if hash_payloads {
        vec![0u8; 64 * 1024]
    } else {
        Vec::new()
    };

    loop {
        let header_offset = reader.stream_position().map_err(|e| TarScanError::Io {
            offset: 0,
            source: e,
        })?;

        match read_exact_or_eof(reader, &mut header).map_err(|e| TarScanError::Io {
            offset: header_offset,
            source: e,
        })? {
            ReadHeaderResult::Eof => break,
            ReadHeaderResult::Full => {}
        }

        if header.iter().all(|&b| b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;

        verify_tar_checksum(&header, header_offset)?;

        let typeflag = header[156];
        let raw_size = parse_tar_size(&header[124..136], header_offset)?;
        let data_offset = header_offset
            .checked_add(TAR_BLOCK_SIZE)
            .ok_or(TarScanError::InvalidSize(header_offset))?;

        // Effective size may be overridden by PAX extended header.
        let effective_size = next_pax
            .get("size")
            .or_else(|| global_pax.get("size"))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(raw_size);

        let padded_size = checked_align_512(effective_size, header_offset)?;

        match typeflag {
            // GNU LongName: payload contains NUL-terminated path for next entry.
            b'L' => {
                let payload = read_payload_vec(reader, raw_size, data_offset)?;
                skip_padding(reader, raw_size, data_offset)?;
                let trimmed = trim_nul_bytes(&payload);
                next_gnu_longname = Some(String::from_utf8_lossy(trimmed).into_owned());
                continue;
            }
            // GNU LongLink: ignore link target payload cleanly.
            b'K' => {
                seek_skip(reader, checked_align_512(raw_size, header_offset)?, data_offset)?;
                continue;
            }
            // PAX extended header for next entry.
            b'x' => {
                let payload = read_payload_vec(reader, raw_size, data_offset)?;
                skip_padding(reader, raw_size, data_offset)?;
                parse_pax_records(&payload, &mut next_pax);
                continue;
            }
            // PAX global extended header.
            b'g' => {
                let payload = read_payload_vec(reader, raw_size, data_offset)?;
                skip_padding(reader, raw_size, data_offset)?;
                parse_pax_records(&payload, &mut global_pax);
                continue;
            }
            // Regular file ('0' or legacy '\0').
            b'0' | 0 => {
                let path = resolve_entry_path(
                    &header,
                    next_gnu_longname.take(),
                    &next_pax,
                    &global_pax,
                );
                next_pax.clear();

                let digests = if hash_payloads {
                    let d = hash_stream_exact(reader, effective_size, data_offset, &mut hash_buf)?;
                    skip_padding(reader, effective_size, data_offset)?;
                    Some(d)
                } else {
                    seek_skip(reader, padded_size, data_offset)?;
                    None
                };

                entries.push(TarEntryLocation {
                    path,
                    data_offset,
                    size: effective_size,
                    digests,
                });
            }
            // Directories, symlinks, FIFOs, etc.: clear per-entry overrides and skip payload.
            _ => {
                next_gnu_longname = None;
                next_pax.clear();
                if padded_size > 0 {
                    seek_skip(reader, padded_size, data_offset)?;
                }
            }
        }
    }

    Ok(entries)
}

enum ReadHeaderResult {
    Eof,
    Full,
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8; 512]) -> io::Result<ReadHeaderResult> {
    let mut read_total = 0usize;
    while read_total < buf.len() {
        let n = reader.read(&mut buf[read_total..])?;
        if n == 0 {
            if read_total == 0 {
                return Ok(ReadHeaderResult::Eof);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated 512-byte TAR header",
            ));
        }
        read_total += n;
    }
    Ok(ReadHeaderResult::Full)
}

fn verify_tar_checksum(header: &[u8; 512], offset: u64) -> Result<(), TarScanError> {
    let stored_slice = trim_nul_bytes(&header[148..156]);
    let stored_str = std::str::from_utf8(stored_slice)
        .map_err(|_| TarScanError::InvalidSize(offset))?
        .trim();
    let expected = u32::from_str_radix(stored_str, 8)
        .map_err(|_| TarScanError::InvalidSize(offset))?;

    // Standard unsigned checksum (checksum field bytes 148..156 treated as spaces).
    let mut unsigned_sum: u32 = 0;
    let mut signed_sum: i32 = 0;
    for (i, &b) in header.iter().enumerate() {
        let byte = if (148..156).contains(&i) { b' ' } else { b };
        unsigned_sum += byte as u32;
        signed_sum += (byte as i8) as i32;
    }

    if unsigned_sum == expected || (signed_sum >= 0 && signed_sum as u32 == expected) {
        Ok(())
    } else {
        Err(TarScanError::ChecksumMismatch {
            offset,
            expected,
            actual: unsigned_sum,
        })
    }
}

fn parse_tar_size(field: &[u8], offset: u64) -> Result<u64, TarScanError> {
    if field.is_empty() {
        return Err(TarScanError::InvalidSize(offset));
    }
    // GNU base-256 encoding: highest bit set on first byte.
    if field[0] & 0x80 != 0 {
        // Reject negative two's-complement sizes (sign bit 0x40 set).
        if field[0] & 0x40 != 0 {
            return Err(TarScanError::InvalidSize(offset));
        }
        let mut val = (field[0] & 0x7f) as u64;
        for &b in &field[1..] {
            val = val
                .checked_mul(256)
                .and_then(|v| v.checked_add(b as u64))
                .ok_or(TarScanError::InvalidSize(offset))?;
        }
        return Ok(val);
    }

    let trimmed = trim_nul_bytes(field);
    let s = std::str::from_utf8(trimmed)
        .map_err(|_| TarScanError::InvalidSize(offset))?
        .trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| TarScanError::InvalidSize(offset))
}

fn resolve_entry_path(
    header: &[u8; 512],
    gnu_longname: Option<String>,
    next_pax: &HashMap<String, String>,
    global_pax: &HashMap<String, String>,
) -> String {
    if let Some(p) = next_pax.get("path").or_else(|| global_pax.get("path")) {
        return normalize_tar_path(p);
    }
    if let Some(p) = gnu_longname {
        return normalize_tar_path(&p);
    }
    let name = String::from_utf8_lossy(trim_nul_bytes(&header[0..100]));
    let is_ustar = &header[257..263] == b"ustar\0" || &header[257..263] == b"ustar ";
    if is_ustar {
        let prefix = String::from_utf8_lossy(trim_nul_bytes(&header[345..500]));
        if !prefix.is_empty() {
            return normalize_tar_path(&format!("{prefix}/{name}"));
        }
    }
    normalize_tar_path(&name)
}

fn normalize_tar_path(path: &str) -> String {
    path.trim_start_matches("./").to_string()
}

fn trim_nul_bytes(slice: &[u8]) -> &[u8] {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    &slice[..end]
}

fn checked_align_512(size: u64, offset: u64) -> Result<u64, TarScanError> {
    let rem = size % TAR_BLOCK_SIZE;
    if rem == 0 {
        Ok(size)
    } else {
        size.checked_add(TAR_BLOCK_SIZE - rem)
            .ok_or(TarScanError::InvalidSize(offset))
    }
}

fn seek_skip<R: Seek>(reader: &mut R, bytes: u64, offset: u64) -> Result<(), TarScanError> {
    if bytes == 0 {
        return Ok(());
    }
    let current = reader.stream_position().map_err(|e| TarScanError::Io {
        offset,
        source: e,
    })?;
    let target = current
        .checked_add(bytes)
        .ok_or(TarScanError::InvalidSize(current))?;
    let end = reader.seek(SeekFrom::End(0)).map_err(|e| TarScanError::Io {
        offset,
        source: e,
    })?;
    if target > end {
        return Err(TarScanError::TruncatedPayload {
            offset,
            expected: bytes,
        });
    }
    reader
        .seek(SeekFrom::Start(target))
        .map_err(|e| TarScanError::Io {
            offset,
            source: e,
        })?;
    Ok(())
}

fn skip_padding<R: Seek>(reader: &mut R, size: u64, offset: u64) -> Result<(), TarScanError> {
    let pad = checked_align_512(size, offset)? - size;
    if pad > 0 {
        seek_skip(reader, pad, offset)?;
    }
    Ok(())
}

fn read_payload_vec<R: Read>(
    reader: &mut R,
    size: u64,
    offset: u64,
) -> Result<Vec<u8>, TarScanError> {
    // Cap metadata header payloads (PAX/LongName) at 16 MiB to avoid OOM on corrupt inputs.
    if size > 16 * 1024 * 1024 {
        return Err(TarScanError::InvalidSize(offset));
    }
    let mut buf = vec![0u8; size as usize];
    reader.read_exact(&mut buf).map_err(|e| TarScanError::Io {
        offset,
        source: e,
    })?;
    Ok(buf)
}

fn hash_stream_exact<R: Read>(
    reader: &mut R,
    size: u64,
    offset: u64,
    buf: &mut [u8],
) -> Result<FileDigests, TarScanError> {
    let mut remaining = size;
    let mut hasher = MultiHasher::new();
    while remaining > 0 {
        let to_read = remaining.min(buf.len() as u64) as usize;
        let n = reader
            .read(&mut buf[..to_read])
            .map_err(|e| TarScanError::Io {
                offset,
                source: e,
            })?;
        if n == 0 {
            return Err(TarScanError::TruncatedPayload {
                offset,
                expected: size,
            });
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hasher.finalize())
}

/// Parses PAX extended header records of the form `<len> <key>=<value>\n`.
fn parse_pax_records(mut data: &[u8], target: &mut HashMap<String, String>) {
    while !data.is_empty() {
        let Some(space_idx) = data.iter().position(|&b| b == b' ') else {
            break;
        };
        let Ok(len_str) = std::str::from_utf8(&data[..space_idx]) else {
            break;
        };
        let Ok(record_len) = len_str.parse::<usize>() else {
            break;
        };
        if record_len <= space_idx + 1 || record_len > data.len() {
            break;
        }
        let body = &data[space_idx + 1..record_len];
        let body = body.strip_suffix(b"\n").unwrap_or(body);
        if let Some(eq_idx) = body.iter().position(|&b| b == b'=') {
            let key = String::from_utf8_lossy(&body[..eq_idx]).into_owned();
            let val = String::from_utf8_lossy(&body[eq_idx + 1..]).into_owned();
            target.insert(key, val);
        }
        data = &data[record_len..];
    }
}

/// Builds a valid uncompressed POSIX/PAX `.tar` byte buffer in memory (useful for tests).
pub fn build_test_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(name, data) in entries {
        if name.len() > 100 {
            // Emit PAX extended header for long path.
            let body = format!("path={name}\n");
            let mut total_len = body.len() + 2;
            loop {
                let candidate = format!("{total_len} {body}");
                if candidate.len() == total_len {
                    append_tar_block(&mut out, "PaxHeader", b'x', candidate.as_bytes());
                    break;
                }
                total_len = candidate.len();
            }
            let mut end = name.len().min(100);
            while end > 0 && !name.is_char_boundary(end) {
                end -= 1;
            }
            let truncated = &name[..end];
            append_tar_block(&mut out, truncated, b'0', data);
        } else {
            append_tar_block(&mut out, name, b'0', data);
        }
    }
    // End-of-archive: two 512-byte zero blocks.
    out.extend_from_slice(&[0u8; 1024]);
    out
}

fn append_tar_block(out: &mut Vec<u8>, name: &str, typeflag: u8, data: &[u8]) {
    let mut header = [0u8; 512];
    let name_bytes = name.as_bytes();
    header[..name_bytes.len().min(100)].copy_from_slice(&name_bytes[..name_bytes.len().min(100)]);
    header[100..108].copy_from_slice(b"0000644\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size_octal = format!("{:011o}\0", data.len());
    header[124..136].copy_from_slice(size_octal.as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].copy_from_slice(b"        ");
    header[156] = typeflag;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");

    let checksum: u32 = header.iter().map(|&b| b as u32).sum();
    let chk_str = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(chk_str.as_bytes());

    out.extend_from_slice(&header);
    out.extend_from_slice(data);
    let pad = (checked_align_512(data.len() as u64, 0).unwrap() - data.len() as u64) as usize;
    if pad > 0 {
        out.resize(out.len() + pad, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn scans_ustar_and_pax_longname_offsets_accurately() {
        let long_path = format!("deep/{}/book.epub", "a".repeat(120));
        let payload1 = b"First PDF payload bytes";
        let payload2 = b"Second EPUB payload bytes inside PAX header";

        let tar_bytes = build_test_tar(&[
            ("books/sample.pdf", payload1),
            (&long_path, payload2),
        ]);

        let mut cursor = Cursor::new(&tar_bytes);
        let entries = scan_tar(&mut cursor, true).unwrap();
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].path, "books/sample.pdf");
        assert_eq!(
            &tar_bytes[entries[0].data_offset as usize
                ..(entries[0].data_offset + entries[0].size) as usize],
            payload1
        );
        assert!(entries[0].digests.is_some());

        assert_eq!(entries[1].path, long_path);
        assert_eq!(
            &tar_bytes[entries[1].data_offset as usize
                ..(entries[1].data_offset + entries[1].size) as usize],
            payload2
        );
    }

    #[test]
    fn pax_record_with_length_smaller_than_header_does_not_panic() {
        let mut tar_bytes = Vec::new();
        append_tar_block(&mut tar_bytes, "PaxHeader", b'x', b"1 a=b\n");
        append_tar_block(&mut tar_bytes, "PaxHeader2", b'x', b"2 a=b\n");
        append_tar_block(&mut tar_bytes, "ok.txt", b'0', b"hello");
        tar_bytes.extend_from_slice(&[0u8; 1024]);

        let mut cursor = Cursor::new(&tar_bytes);
        let entries = scan_tar(&mut cursor, false).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "ok.txt");
    }

    #[test]
    fn tar_base256_max_size_does_not_wrap_or_loop() {
        for raw_size_field in [
            // Positive base-256 overflowing u64 (upper byte bits set beyond 64 bits)
            [0x80u8, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
            // Positive base-256 near u64::MAX
            [0x80u8, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            // Negative two's-complement base-256
            [0xffu8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        ] {
            let mut header = [0u8; 512];
            header[..8].copy_from_slice(b"evil.bin");
            header[100..108].copy_from_slice(b"0000644\0");
            header[124..136].copy_from_slice(&raw_size_field);
            header[148..156].copy_from_slice(b"        ");
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            let checksum: u32 = header.iter().map(|&b| b as u32).sum();
            let chk_str = format!("{checksum:06o}\0 ");
            header[148..156].copy_from_slice(chk_str.as_bytes());

            let mut tar_bytes = header.to_vec();
            tar_bytes.extend_from_slice(&[0u8; 1024]);
            let mut cursor = Cursor::new(&tar_bytes);
            let err = scan_tar(&mut cursor, false).unwrap_err();
            assert!(
                matches!(err, TarScanError::InvalidSize(_)),
                "expected InvalidSize for {raw_size_field:02x?}, got {err:?}"
            );
        }
    }
}
