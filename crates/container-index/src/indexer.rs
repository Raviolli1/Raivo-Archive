//! High-level torrent + container indexing orchestrator.
//!
//! Bridges `.torrent` piece tables (`TorrentMeta`) with streaming `.tar` and
//! `.zip`/ZIP64 container scanners (or direct loose-file torrents) to produce
//! canonical [`ContainerOffsetRecord`] rows.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use archive_schema::{
    compute_piece_span, extract_md5_from_path, CompressionFlag, ContainerOffsetRecord,
    ContainerType, FileDigests, MultiHasher,
};
use thiserror::Error;
use tracing::{debug, warn};

use crate::rpk::{scan_rpk, RpkError};
use crate::tar::{scan_tar, TarScanError};
use crate::torrent::{TorrentError, TorrentFileEntry, TorrentMeta};
use crate::zip::{scan_zip, ZipScanError};

#[derive(Debug, Error)]
pub enum IndexError {
    #[error("torrent metadata error: {0}")]
    Torrent(#[from] TorrentError),
    #[error("TAR scan error in '{path}': {source}")]
    Tar {
        path: PathBuf,
        #[source]
        source: TarScanError,
    },
    #[error("ZIP scan error in '{path}': {source}")]
    Zip {
        path: PathBuf,
        #[source]
        source: ZipScanError,
    },
    #[error("RPK scan error in '{path}': {source}")]
    Rpk {
        path: PathBuf,
        #[source]
        source: RpkError,
    },
    #[error("I/O error accessing '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("file length mismatch for '{path}': torrent declares {expected} bytes, disk has {actual} bytes")]
    LengthMismatch {
        path: PathBuf,
        expected: u64,
        actual: u64,
    },
    #[error("required container payload missing on disk: '{expected}'")]
    MissingContainer { expected: String },
}

/// Configuration flags for indexing a torrent and its containers.
#[derive(Debug, Clone)]
pub struct IndexOptions {
    /// If true, inspect `.tar`, `.zip`, and `.rpk` files on disk under `data_root` to
    /// emit per-member byte offsets rather than indexing the container as one loose file.
    pub inspect_containers: bool,
    /// If true, compute SHA-256, MD5, and BEP 52 Merkle root for every indexed
    /// logical file (requires reading payload bytes from `data_root`).
    pub hash_payloads: bool,
    /// If true, fail with [`IndexError::MissingContainer`] when a `.tar`, `.zip`, or `.rpk`
    /// file in the torrent cannot be found under `data_root`. If false, emit the
    /// container itself as a `LooseFile` with a warning.
    pub require_containers: bool,
    /// If true, infer `file_md5` from 32-hex-char filenames when payload hashing is off.
    pub infer_md5_from_filename: bool,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            inspect_containers: true,
            hash_payloads: false,
            require_containers: false,
            infer_md5_from_filename: true,
        }
    }
}

/// Summary statistics from indexing one torrent.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IndexSummary {
    pub torrent_files_seen: usize,
    pub loose_records: usize,
    pub tar_records: usize,
    pub zip_records: usize,
    pub rpk_records: usize,
}

/// Indexes all non-pad files in `meta`, optionally inspecting `.tar`/`.zip`/`.rpk`
/// containers located under `data_root`.
pub fn index_torrent(
    meta: &TorrentMeta,
    data_root: Option<&Path>,
    options: &IndexOptions,
) -> Result<(Vec<ContainerOffsetRecord>, IndexSummary), IndexError> {
    let mut records = Vec::new();
    let mut summary = IndexSummary::default();

    let v1_hex = meta.v1_infohash_hex();
    let v2_hex = meta.v2_infohash_hex();

    for entry in meta.real_files() {
        summary.torrent_files_seen += 1;
        let file_index = entry.file_index.unwrap_or(0);
        let lower_path = entry.path.to_ascii_lowercase();
        let is_tar = lower_path.ends_with(".tar");
        let is_zip = lower_path.ends_with(".zip");
        let is_rpk = lower_path.ends_with(".rpk");

        let disk_path = data_root.and_then(|root| resolve_on_disk(root, meta, entry));

        if options.inspect_containers && (is_tar || is_zip || is_rpk) {
            match disk_path.as_ref() {
                Some(path) => {
                    verify_disk_length(path, entry.length)?;
                    if is_tar {
                        let mut f = File::open(path).map_err(|e| IndexError::Io {
                            path: path.clone(),
                            source: e,
                        })?;
                        let tar_entries =
                            scan_tar(&mut f, options.hash_payloads).map_err(|source| {
                                IndexError::Tar {
                                    path: path.clone(),
                                    source,
                                }
                            })?;
                        debug!(
                            torrent = %meta.name,
                            container = %entry.path,
                            members = tar_entries.len(),
                            "indexed TAR container"
                        );
                        for member in tar_entries {
                            let global_offset = entry.v1_offset + member.data_offset;
                            let (start_piece, end_piece, intra_piece_offset) =
                                compute_piece_span(global_offset, member.size, meta.piece_length);
                            let piece_sha1_list =
                                meta.piece_hashes_range(start_piece, end_piece)?;
                            let (file_sha256, file_md5, bt2_merkle_root) = extract_digests(
                                member.digests.as_ref(),
                                &member.path,
                                None,
                                options.infer_md5_from_filename,
                            );

                            records.push(ContainerOffsetRecord {
                                file_sha256,
                                file_md5,
                                bt2_merkle_root,
                                v1_infohash: v1_hex.clone(),
                                v2_infohash: v2_hex.clone(),
                                torrent_name: meta.name.clone(),
                                torrent_file_index: file_index,
                                torrent_file_path: entry.path.clone(),
                                inner_path: Some(member.path),
                                container_type: ContainerType::Tar,
                                piece_length: meta.piece_length,
                                torrent_total_length: meta.total_v1_stream_length,
                                start_piece,
                                end_piece,
                                piece_sha1_list,
                                global_byte_offset: global_offset,
                                intra_piece_offset,
                                container_byte_offset: member.data_offset,
                                byte_length: member.size,
                                uncompressed_length: member.size,
                                compression_flag: CompressionFlag::None,
                                raw_compression_method: 0,
                                crc32: None,
                                local_header_offset: None,
                            });
                            summary.tar_records += 1;
                        }
                        continue;
                    } else if is_zip {
                        let mut f = File::open(path).map_err(|e| IndexError::Io {
                            path: path.clone(),
                            source: e,
                        })?;
                        let zip_entries =
                            scan_zip(&mut f, options.hash_payloads).map_err(|source| {
                                IndexError::Zip {
                                    path: path.clone(),
                                    source,
                                }
                            })?;
                        debug!(
                            torrent = %meta.name,
                            container = %entry.path,
                            members = zip_entries.len(),
                            "indexed ZIP container"
                        );
                        for member in zip_entries {
                            let global_offset = entry.v1_offset + member.payload_offset;
                            let (start_piece, end_piece, intra_piece_offset) = compute_piece_span(
                                global_offset,
                                member.compressed_size,
                                meta.piece_length,
                            );
                            let piece_sha1_list =
                                meta.piece_hashes_range(start_piece, end_piece)?;
                            let (file_sha256, file_md5, bt2_merkle_root) = extract_digests(
                                member.digests.as_ref(),
                                &member.path,
                                None,
                                options.infer_md5_from_filename,
                            );

                            records.push(ContainerOffsetRecord {
                                file_sha256,
                                file_md5,
                                bt2_merkle_root,
                                v1_infohash: v1_hex.clone(),
                                v2_infohash: v2_hex.clone(),
                                torrent_name: meta.name.clone(),
                                torrent_file_index: file_index,
                                torrent_file_path: entry.path.clone(),
                                inner_path: Some(member.path),
                                container_type: ContainerType::Zip,
                                piece_length: meta.piece_length,
                                torrent_total_length: meta.total_v1_stream_length,
                                start_piece,
                                end_piece,
                                piece_sha1_list,
                                global_byte_offset: global_offset,
                                intra_piece_offset,
                                container_byte_offset: member.payload_offset,
                                byte_length: member.compressed_size,
                                uncompressed_length: member.uncompressed_size,
                                compression_flag: member.compression_flag,
                                raw_compression_method: member.raw_compression_method,
                                crc32: Some(member.crc32),
                                local_header_offset: Some(member.local_header_offset),
                            });
                            summary.zip_records += 1;
                        }
                        continue;
                    } else if is_rpk {
                        let mut f = File::open(path).map_err(|e| IndexError::Io {
                            path: path.clone(),
                            source: e,
                        })?;
                        let (trailer, rpk_index) =
                            scan_rpk(&mut f).map_err(|source| IndexError::Rpk {
                                path: path.clone(),
                                source,
                            })?;
                        debug!(
                            torrent = %meta.name,
                            container = %entry.path,
                            frames = rpk_index.frames.len(),
                            books = rpk_index.books.len(),
                            "indexed RaivoPack (.rpk) container"
                        );
                        let dict_offset_opt = (trailer.dict_len > 0).then_some(trailer.dict_offset);
                        for book in rpk_index.books {
                            let Some(frame) = rpk_index.frames.get(book.frame_index as usize)
                            else {
                                continue;
                            };
                            let global_offset = entry.v1_offset + frame.file_offset;
                            let (start_piece, end_piece, intra_piece_offset) = compute_piece_span(
                                global_offset,
                                frame.wire_len,
                                meta.piece_length,
                            );
                            let piece_sha1_list =
                                meta.piece_hashes_range(start_piece, end_piece)?;
                            let compression_flag =
                                CompressionFlag::try_from_u8(frame.compression_flag)
                                    .unwrap_or(CompressionFlag::Unsupported);

                            records.push(ContainerOffsetRecord {
                                file_sha256: Some(book.rbk_sha256),
                                file_md5: Some(book.rbk_md5),
                                bt2_merkle_root: book.rbk_bt2_merkle_root,
                                v1_infohash: v1_hex.clone(),
                                v2_infohash: v2_hex.clone(),
                                torrent_name: meta.name.clone(),
                                torrent_file_index: file_index,
                                torrent_file_path: entry.path.clone(),
                                inner_path: Some(format!("{}.rbk", book.edition_id)),
                                container_type: ContainerType::RaivoPack,
                                piece_length: meta.piece_length,
                                torrent_total_length: meta.total_v1_stream_length,
                                start_piece,
                                end_piece,
                                piece_sha1_list,
                                global_byte_offset: global_offset,
                                intra_piece_offset,
                                container_byte_offset: frame.file_offset,
                                byte_length: frame.wire_len,
                                uncompressed_length: book.rbk_byte_len,
                                compression_flag,
                                raw_compression_method: book.entry_index,
                                crc32: Some(book.rbk_crc32),
                                local_header_offset: dict_offset_opt,
                            });
                            summary.rpk_records += 1;
                        }
                        continue;
                    }
                }
                None => {
                    if options.require_containers {
                        return Err(IndexError::MissingContainer {
                            expected: entry.path.clone(),
                        });
                    }
                    warn!(
                        torrent = %meta.name,
                        container = %entry.path,
                        "container file not found under data_root; indexing as loose file"
                    );
                }
            }
        }

        // Direct loose file inside the torrent (e.g. LibGen 1,000-file folders).
        let digests = if options.hash_payloads {
            if let Some(path) = disk_path {
                verify_disk_length(&path, entry.length)?;
                Some(hash_file(&path)?)
            } else {
                None
            }
        } else {
            None
        };

        let (start_piece, end_piece, intra_piece_offset) =
            compute_piece_span(entry.v1_offset, entry.length, meta.piece_length);
        let piece_sha1_list = meta.piece_hashes_range(start_piece, end_piece)?;
        let (file_sha256, file_md5, bt2_merkle_root) = extract_digests(
            digests.as_ref(),
            &entry.path,
            entry.v2_pieces_root,
            options.infer_md5_from_filename,
        );

        records.push(ContainerOffsetRecord {
            file_sha256,
            file_md5,
            bt2_merkle_root,
            v1_infohash: v1_hex.clone(),
            v2_infohash: v2_hex.clone(),
            torrent_name: meta.name.clone(),
            torrent_file_index: file_index,
            torrent_file_path: entry.path.clone(),
            inner_path: None,
            container_type: ContainerType::LooseFile,
            piece_length: meta.piece_length,
            torrent_total_length: meta.total_v1_stream_length,
            start_piece,
            end_piece,
            piece_sha1_list,
            global_byte_offset: entry.v1_offset,
            intra_piece_offset,
            container_byte_offset: 0,
            byte_length: entry.length,
            uncompressed_length: entry.length,
            compression_flag: CompressionFlag::None,
            raw_compression_method: 0,
            crc32: None,
            local_header_offset: None,
        });
        summary.loose_records += 1;
    }

    Ok((records, summary))
}

/// Builds surgical [`ContainerOffsetRecord`] rows directly from Central Directory
/// entries fetched via remote ZIP-tail harvesting (without reading any Local File
/// Headers in the middle of the `.zip`).
///
/// Each record stores `container_byte_offset = entry.local_header_offset` (equal to
/// `local_header_offset`), and computes `[start_piece..=end_piece]` to cover both
/// the variable-length LFH and compressed payload so `bt-slicer` / `verify` can
/// auto-resolve the exact payload start in a single piece-range fetch.
pub fn build_zip_tail_records(
    meta: &TorrentMeta,
    entry: &TorrentFileEntry,
    cd_entries: &[crate::zip::ZipCdEntry],
    cd_offset: u64,
    infer_md5_from_filename: bool,
) -> Result<Vec<ContainerOffsetRecord>, IndexError> {
    let v1_hex = meta.v1_infohash_hex();
    let v2_hex = meta.v2_infohash_hex();
    let file_index = entry.file_index.unwrap_or(0);

    // Collect sorted LFH offsets + cd_offset as upper-bound sentinels so we know
    // the tightest safe LFH+payload span for every member in the archive.
    let mut boundaries: Vec<u64> = cd_entries.iter().map(|e| e.local_header_offset).collect();
    boundaries.push(cd_offset.min(entry.length));
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut records = Vec::with_capacity(cd_entries.len());
    for member in cd_entries {
        let next_boundary = boundaries
            .iter()
            .copied()
            .find(|&b| b > member.local_header_offset)
            .unwrap_or(entry.length)
            .min(entry.length);

        let available_until_next = next_boundary.saturating_sub(member.local_header_offset);
        let max_zip_lfh = 30u64
            .saturating_add(member.name_len as u64)
            .saturating_add(65_535)
            .saturating_add(member.compressed_size)
            .saturating_add(24);
        let default_allowance = 30u64
            .saturating_add(member.name_len as u64)
            .saturating_add((member.cd_extra_len as u64).max(4096))
            .saturating_add(member.compressed_size);

        let span_len = if available_until_next
            >= 30u64
                .saturating_add(member.name_len as u64)
                .saturating_add(member.compressed_size)
            && available_until_next <= max_zip_lfh
        {
            available_until_next
        } else {
            default_allowance.min(entry.length.saturating_sub(member.local_header_offset))
        };

        let global_offset = entry.v1_offset + member.local_header_offset;
        let (start_piece, end_piece, intra_piece_offset) =
            compute_piece_span(global_offset, span_len, meta.piece_length);
        let piece_sha1_list = meta.piece_hashes_range(start_piece, end_piece)?;
        let (file_sha256, file_md5, bt2_merkle_root) =
            extract_digests(None, &member.path, None, infer_md5_from_filename);

        records.push(ContainerOffsetRecord {
            file_sha256,
            file_md5,
            bt2_merkle_root,
            v1_infohash: v1_hex.clone(),
            v2_infohash: v2_hex.clone(),
            torrent_name: meta.name.clone(),
            torrent_file_index: file_index,
            torrent_file_path: entry.path.clone(),
            inner_path: Some(member.path.clone()),
            container_type: ContainerType::Zip,
            piece_length: meta.piece_length,
            torrent_total_length: meta.total_v1_stream_length,
            start_piece,
            end_piece,
            piece_sha1_list,
            global_byte_offset: global_offset,
            intra_piece_offset,
            container_byte_offset: member.local_header_offset,
            byte_length: member.compressed_size,
            uncompressed_length: member.uncompressed_size,
            compression_flag: member.compression_flag,
            raw_compression_method: member.raw_compression_method,
            crc32: Some(member.crc32),
            local_header_offset: Some(member.local_header_offset),
        });
    }

    Ok(records)
}

fn is_safe_single_segment(seg: &str) -> bool {
    if seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.contains('/')
        || seg.contains('\\')
        || seg.contains('\0')
        || seg.as_bytes().get(1) == Some(&b':')
    {
        return false;
    }
    let mut comps = Path::new(seg).components();
    matches!((comps.next(), comps.next()), (Some(std::path::Component::Normal(_)), None))
}

fn append_safe_rel_path(base: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel.as_bytes().get(1) == Some(&b':')
    {
        return None;
    }
    let mut out = base.to_path_buf();
    for seg in rel.split('/') {
        if !is_safe_single_segment(seg) {
            return None;
        }
        out.push(seg);
    }
    Some(out)
}

fn resolve_contained_regular_file(canon_root: &Path, candidate: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let canon_cand = std::fs::canonicalize(candidate).ok()?;
    if !canon_cand.starts_with(canon_root) || canon_cand == canon_root {
        return None;
    }
    Some(canon_cand)
}

/// Resolves a torrent file's local path on disk strictly inside `data_root`, rejecting path
/// traversal components, separators, Windows drive prefixes, and symlinks.
pub fn resolve_on_disk(
    data_root: &Path,
    meta: &TorrentMeta,
    entry: &TorrentFileEntry,
) -> Option<PathBuf> {
    let canon_root = std::fs::canonicalize(data_root).ok()?;
    if meta.is_multi_file && is_safe_single_segment(&meta.name) {
        if let Some(nested) = append_safe_rel_path(&canon_root.join(&meta.name), &entry.path) {
            if let Some(resolved) = resolve_contained_regular_file(&canon_root, &nested) {
                return Some(resolved);
            }
        }
    }
    let direct = append_safe_rel_path(&canon_root, &entry.path)?;
    resolve_contained_regular_file(&canon_root, &direct)
}

fn verify_disk_length(path: &Path, expected: u64) -> Result<(), IndexError> {
    let actual = path
        .metadata()
        .map_err(|e| IndexError::Io {
            path: path.to_path_buf(),
            source: e,
        })?
        .len();
    if actual != expected {
        return Err(IndexError::LengthMismatch {
            path: path.to_path_buf(),
            expected,
            actual,
        });
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<FileDigests, IndexError> {
    let mut f = File::open(path).map_err(|e| IndexError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let mut hasher = MultiHasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| IndexError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

fn extract_digests(
    digests: Option<&FileDigests>,
    path: &str,
    torrent_v2_root: Option<[u8; 32]>,
    infer_md5: bool,
) -> (Option<String>, Option<String>, Option<String>) {
    let sha256 = digests.map(FileDigests::sha256_hex);
    let md5 = digests
        .map(FileDigests::md5_hex)
        .or_else(|| if infer_md5 { extract_md5_from_path(path) } else { None });
    let bt2 = digests
        .and_then(FileDigests::bt2_merkle_root_hex)
        .or_else(|| torrent_v2_root.map(hex::encode));
    (sha256, md5, bt2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent::TorrentVersion;
    use tempfile::tempdir;

    fn dummy_meta(name: &str, is_multi_file: bool, path: &str) -> (TorrentMeta, TorrentFileEntry) {
        let entry = TorrentFileEntry {
            file_index: Some(0),
            raw_index: 0,
            path: path.to_owned(),
            length: 10,
            v1_offset: 0,
            is_pad: false,
            v2_pieces_root: None,
        };
        let meta = TorrentMeta {
            version: TorrentVersion::V1,
            v1_infohash: None,
            v2_infohash: None,
            name: name.to_owned(),
            piece_length: 16384,
            total_v1_stream_length: 10,
            v1_pieces: vec![],
            is_multi_file,
            files: vec![entry.clone()],
        };
        (meta, entry)
    }

    #[test]
    fn resolve_on_disk_blocks_traversal_separators_and_symlinks() {
        let tmp = tempdir().unwrap();
        let data_root = tmp.path().join("data");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(data_root.join("pack")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let ok_file = data_root.join("pack").join("book.epub");
        let secret_file = outside.join("secret.epub");
        std::fs::write(&ok_file, b"0123456789").unwrap();
        std::fs::write(&secret_file, b"SECRET_123").unwrap();

        let (ok_meta, ok_entry) = dummy_meta("pack", true, "book.epub");
        assert!(resolve_on_disk(&data_root, &ok_meta, &ok_entry).is_some());

        for (name, multi, path) in [
            ("..", true, "outside/secret.epub"),
            ("../outside", true, "secret.epub"),
            ("pack", true, "../outside/secret.epub"),
            ("pack", false, "../outside/secret.epub"),
            ("pack", false, "/etc/passwd"),
            ("pack", false, "..\\outside\\secret.epub"),
            ("pack", false, secret_file.to_str().unwrap()),
        ] {
            let (m, e) = dummy_meta(name, multi, path);
            assert!(
                resolve_on_disk(&data_root, &m, &e).is_none(),
                "must reject name={name:?} multi={multi} path={path:?}"
            );
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret_file, data_root.join("pack").join("sym.epub"))
                .unwrap();
            let (sym_meta, sym_entry) = dummy_meta("pack", true, "sym.epub");
            assert!(resolve_on_disk(&data_root, &sym_meta, &sym_entry).is_none());
        }
    }
}
