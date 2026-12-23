//! BitTorrent v1, v2 (`BEP 52`), and hybrid `.torrent` metadata parser.
//!
//! Computes exact v1 (`SHA-1`) and v2 (`SHA-256`) infohashes directly over the
//! raw `info` dictionary byte slice, handles `BEP 47` pad files (`attr = "p"`)
//! when computing flattened v1 byte offsets, and merges `BEP 52` per-file
//! Merkle roots from `info["file tree"]` for hybrid and pure v2 torrents.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use thiserror::Error;

use crate::bencode::{self, BencodeError, BencodeNode};

#[derive(Debug, Error)]
pub enum TorrentError {
    #[error("I/O error reading torrent: {0}")]
    Io(#[from] std::io::Error),
    #[error("bencode decode error: {0}")]
    Bencode(#[from] BencodeError),
    #[error("missing required field '{0}' in torrent metadata")]
    MissingField(&'static str),
    #[error("invalid field '{field}': {detail}")]
    InvalidField { field: &'static str, detail: String },
}

/// BitTorrent metadata format version detected in `info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TorrentVersion {
    V1,
    V2,
    Hybrid,
}

/// A file entry inside a parsed `.torrent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFileEntry {
    /// 0-based index among non-pad files (`None` for BEP 47 pad files).
    pub file_index: Option<u32>,
    /// 0-based index in the raw `info.files` sequence (or 0 for single-file).
    pub raw_index: u32,
    /// Relative UTF-8 path using POSIX `/` separators.
    pub path: String,
    /// Declared file length in bytes.
    pub length: u64,
    /// Starting byte offset in the flattened v1 torrent byte stream (`0` for pure v2).
    pub v1_offset: u64,
    /// True if this entry is a BEP 47 padding file (`attr` contains `'p'` or `.pad/`).
    pub is_pad: bool,
    /// BEP 52 per-file 32-byte Merkle root (`pieces root`), if present in `file tree`.
    pub v2_pieces_root: Option<[u8; 32]>,
}

/// Parsed `.torrent` metadata needed for container and loose-file indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMeta {
    pub version: TorrentVersion,
    pub v1_infohash: Option<[u8; 20]>,
    pub v2_infohash: Option<[u8; 32]>,
    pub name: String,
    pub piece_length: u32,
    pub total_v1_stream_length: u64,
    pub v1_pieces: Vec<[u8; 20]>,
    pub is_multi_file: bool,
    pub files: Vec<TorrentFileEntry>,
}

impl TorrentMeta {
    /// Parses a `.torrent` file from disk.
    pub fn from_file(path: &Path) -> Result<Self, TorrentError> {
        let bytes = fs::read(path)?;
        Self::from_bytes(&bytes)
    }

    /// Parses a `.torrent` directly from raw bytes.
    pub fn from_bytes(raw: &[u8]) -> Result<Self, TorrentError> {
        let root = bencode::parse(raw)?;
        let info = root
            .dict_get(b"info")
            .ok_or(TorrentError::MissingField("info"))?;
        if info.as_dict().is_none() {
            return Err(TorrentError::InvalidField {
                field: "info",
                detail: "expected bencode dictionary".into(),
            });
        }

        let info_raw = info.raw_slice(raw);

        let name_bytes = info
            .dict_get(b"name.utf-8")
            .or_else(|| info.dict_get(b"name"))
            .and_then(BencodeNode::as_bytes)
            .ok_or(TorrentError::MissingField("info.name"))?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        validate_torrent_path_component(&name, "info.name")?;

        let piece_length_i64 = info
            .dict_get(b"piece length")
            .and_then(BencodeNode::as_int)
            .ok_or(TorrentError::MissingField("info.piece length"))?;
        if piece_length_i64 <= 0 || piece_length_i64 > u32::MAX as i64 {
            return Err(TorrentError::InvalidField {
                field: "info.piece length",
                detail: format!("out of range: {piece_length_i64}"),
            });
        }
        let piece_length = piece_length_i64 as u32;

        let meta_version = info
            .dict_get(b"meta version")
            .and_then(BencodeNode::as_int);
        let has_v2 = meta_version == Some(2) || info.dict_get(b"file tree").is_some();
        let has_v1 = info.dict_get(b"pieces").is_some();

        let version = match (has_v1, has_v2) {
            (true, false) => TorrentVersion::V1,
            (false, true) => TorrentVersion::V2,
            (true, true) => TorrentVersion::Hybrid,
            (false, false) => {
                return Err(TorrentError::InvalidField {
                    field: "info",
                    detail: "neither v1 'pieces' nor v2 'file tree' present".into(),
                });
            }
        };

        let v1_infohash = if has_v1 {
            Some(Sha1::digest(info_raw).into())
        } else {
            None
        };
        let v2_infohash = if has_v2 {
            Some(Sha256::digest(info_raw).into())
        } else {
            None
        };

        // Parse v1 SHA-1 pieces array if present.
        let v1_pieces = if let Some(pieces_node) = info.dict_get(b"pieces") {
            let pieces_bytes = pieces_node.as_bytes().ok_or(TorrentError::InvalidField {
                field: "info.pieces",
                detail: "expected byte string".into(),
            })?;
            if !pieces_bytes.len().is_multiple_of(20) {
                return Err(TorrentError::InvalidField {
                    field: "info.pieces",
                    detail: format!(
                        "length {} is not a multiple of 20 bytes",
                        pieces_bytes.len()
                    ),
                });
            }
            pieces_bytes.as_chunks::<20>().0.to_vec()
        } else {
            Vec::new()
        };

        // Parse BEP 52 file tree if present (maps relative path -> (length, pieces_root)).
        let mut v2_tree_entries: Vec<(String, u64, Option<[u8; 32]>)> = Vec::new();
        if let Some(tree_node) = info.dict_get(b"file tree") {
            parse_file_tree(tree_node, &mut Vec::new(), &mut v2_tree_entries)?;
        }
        let v2_root_by_path: HashMap<String, Option<[u8; 32]>> = v2_tree_entries
            .iter()
            .map(|(p, _, root)| (p.clone(), *root))
            .collect();

        // Build file table + flattened v1 stream offsets.
        let mut files = Vec::new();
        let mut total_v1_stream_length = 0u64;
        let is_multi_file;

        if let Some(files_node) = info.dict_get(b"files") {
            is_multi_file = true;
            let file_list = files_node.as_list().ok_or(TorrentError::InvalidField {
                field: "info.files",
                detail: "expected bencode list".into(),
            })?;
            let mut non_pad_idx = 0u32;
            for (raw_idx, item) in file_list.iter().enumerate() {
                let len_i64 = item
                    .dict_get(b"length")
                    .and_then(BencodeNode::as_int)
                    .ok_or(TorrentError::MissingField("info.files[].length"))?;
                if len_i64 < 0 {
                    return Err(TorrentError::InvalidField {
                        field: "info.files[].length",
                        detail: format!("negative length: {len_i64}"),
                    });
                }
                let length = len_i64 as u64;

                let path_list = item
                    .dict_get(b"path.utf-8")
                    .or_else(|| item.dict_get(b"path"))
                    .and_then(BencodeNode::as_list)
                    .ok_or(TorrentError::MissingField("info.files[].path"))?;

                if path_list.is_empty() {
                    return Err(TorrentError::InvalidField {
                        field: "info.files[].path",
                        detail: "path component list cannot be empty".into(),
                    });
                }
                let mut components = Vec::with_capacity(path_list.len());
                for comp in path_list {
                    let bytes = comp.as_bytes().ok_or(TorrentError::InvalidField {
                        field: "info.files[].path[]",
                        detail: "expected byte string".into(),
                    })?;
                    let seg = String::from_utf8_lossy(bytes).into_owned();
                    validate_torrent_path_component(&seg, "info.files[].path[]")?;
                    components.push(seg);
                }
                let rel_path = components.join("/");

                let attr_pad = item
                    .dict_get(b"attr")
                    .and_then(BencodeNode::as_bytes)
                    .map(|b| b.contains(&b'p'))
                    .unwrap_or(false);
                let path_pad = components.first().map(|c| c == ".pad").unwrap_or(false);
                let is_pad = attr_pad || path_pad;

                let file_index = if is_pad {
                    None
                } else {
                    let idx = non_pad_idx;
                    non_pad_idx += 1;
                    Some(idx)
                };

                let v2_pieces_root = v2_root_by_path.get(&rel_path).copied().flatten();

                files.push(TorrentFileEntry {
                    file_index,
                    raw_index: raw_idx as u32,
                    path: rel_path,
                    length,
                    v1_offset: total_v1_stream_length,
                    is_pad,
                    v2_pieces_root,
                });

                total_v1_stream_length = total_v1_stream_length
                    .checked_add(length)
                    .ok_or(TorrentError::InvalidField {
                        field: "info.files",
                        detail: "total stream length overflow".into(),
                    })?;
            }
        } else if let Some(length_node) = info.dict_get(b"length") {
            is_multi_file = false;
            let len_i64 = length_node.as_int().ok_or(TorrentError::InvalidField {
                field: "info.length",
                detail: "expected integer".into(),
            })?;
            if len_i64 < 0 {
                return Err(TorrentError::InvalidField {
                    field: "info.length",
                    detail: format!("negative length: {len_i64}"),
                });
            }
            let length = len_i64 as u64;
            let v2_pieces_root = v2_root_by_path
                .get(&name)
                .copied()
                .flatten()
                .or_else(|| v2_tree_entries.first().and_then(|(_, _, r)| *r));

            files.push(TorrentFileEntry {
                file_index: Some(0),
                raw_index: 0,
                path: name.clone(),
                length,
                v1_offset: 0,
                is_pad: false,
                v2_pieces_root,
            });
            total_v1_stream_length = length;
        } else if !v2_tree_entries.is_empty() {
            // Pure BitTorrent v2 torrent (no `files` or `length` keys).
            is_multi_file = v2_tree_entries.len() > 1
                || v2_tree_entries
                    .first()
                    .map(|(p, _, _)| p != &name)
                    .unwrap_or(false);
            for (idx, (rel_path, length, v2_pieces_root)) in
                v2_tree_entries.into_iter().enumerate()
            {
                files.push(TorrentFileEntry {
                    file_index: Some(idx as u32),
                    raw_index: idx as u32,
                    path: rel_path,
                    length,
                    v1_offset: 0,
                    is_pad: false,
                    v2_pieces_root,
                });
            }
        } else {
            return Err(TorrentError::InvalidField {
                field: "info",
                detail: "missing 'files', 'length', and 'file tree'".into(),
            });
        }

        // Verify v1 piece count matches total stream length when v1 is present.
        if has_v1 && total_v1_stream_length > 0 {
            let expected_pieces = total_v1_stream_length.div_ceil(piece_length as u64) as usize;
            if v1_pieces.len() != expected_pieces {
                return Err(TorrentError::InvalidField {
                    field: "info.pieces",
                    detail: format!(
                        "expected {expected_pieces} pieces for stream size {total_v1_stream_length} (piece_length={piece_length}), found {}",
                        v1_pieces.len()
                    ),
                });
            }
        }

        Ok(Self {
            version,
            v1_infohash,
            v2_infohash,
            name,
            piece_length,
            total_v1_stream_length,
            v1_pieces,
            is_multi_file,
            files,
        })
    }

    pub fn v1_infohash_hex(&self) -> Option<String> {
        self.v1_infohash.map(hex::encode)
    }

    pub fn v2_infohash_hex(&self) -> Option<String> {
        self.v2_infohash.map(hex::encode)
    }

    /// Returns the slice of v1 SHA-1 hashes for pieces `[start_piece..=end_piece]`.
    pub fn piece_hashes_range(&self, start_piece: u32, end_piece: u32) -> Result<Vec<[u8; 20]>, TorrentError> {
        if self.v1_pieces.is_empty() {
            return Ok(Vec::new());
        }
        let start = start_piece as usize;
        let end = end_piece as usize;
        if end < start || end >= self.v1_pieces.len() {
            return Err(TorrentError::InvalidField {
                field: "info.pieces",
                detail: format!(
                    "piece range {start}..={end} out of bounds (total pieces: {})",
                    self.v1_pieces.len()
                ),
            });
        }
        Ok(self.v1_pieces[start..=end].to_vec())
    }

    /// Iterates only real (non-pad) files in the torrent.
    pub fn real_files(&self) -> impl Iterator<Item = &TorrentFileEntry> {
        self.files.iter().filter(|f| !f.is_pad)
    }
}

fn validate_torrent_path_component(comp: &str, field: &'static str) -> Result<(), TorrentError> {
    if comp.is_empty()
        || comp == "."
        || comp == ".."
        || comp.contains('/')
        || comp.contains('\\')
        || comp.contains('\0')
    {
        return Err(TorrentError::InvalidField {
            field,
            detail: format!("unsafe path component '{comp}'"),
        });
    }
    Ok(())
}

fn parse_file_tree(
    node: &BencodeNode<'_>,
    prefix: &mut Vec<String>,
    out: &mut Vec<(String, u64, Option<[u8; 32]>)>,
) -> Result<(), TorrentError> {
    let dict = node.as_dict().ok_or(TorrentError::InvalidField {
        field: "info.file tree",
        detail: "expected bencode dictionary".into(),
    })?;

    for (key, val) in dict {
        if key.is_empty() {
            if prefix.is_empty() {
                return Err(TorrentError::InvalidField {
                    field: "info.file tree",
                    detail: "leaf file entry cannot have an empty path".into(),
                });
            }
            // Leaf file attributes dictionary.
            let len_i64 = val
                .dict_get(b"length")
                .and_then(BencodeNode::as_int)
                .ok_or(TorrentError::MissingField("info.file tree..length"))?;
            if len_i64 < 0 {
                return Err(TorrentError::InvalidField {
                    field: "info.file tree..length",
                    detail: format!("negative length: {len_i64}"),
                });
            }
            let pieces_root = match val.dict_get(b"pieces root") {
                Some(r) => {
                    let b = r.as_bytes().ok_or(TorrentError::InvalidField {
                        field: "info.file tree..pieces root",
                        detail: "expected 32-byte string".into(),
                    })?;
                    if b.len() != 32 {
                        return Err(TorrentError::InvalidField {
                            field: "info.file tree..pieces root",
                            detail: format!("expected 32 bytes, got {}", b.len()),
                        });
                    }
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(b);
                    Some(arr)
                }
                None => None,
            };
            out.push((prefix.join("/"), len_i64 as u64, pieces_root));
        } else {
            let seg = String::from_utf8_lossy(key).into_owned();
            validate_torrent_path_component(&seg, "info.file tree")?;
            prefix.push(seg);
            parse_file_tree(val, prefix, out)?;
            prefix.pop();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::OwnedBencode;

    #[test]
    fn parses_multi_file_v1_with_bep47_pad_file() {
        // Two real files separated by a BEP 47 pad file so second file aligns to piece 1 (16384)
        let piece_len = 16384u32;
        let f1 = vec![b'A'; 10000];
        let pad = vec![0u8; 6384];
        let f2 = vec![b'B'; 5000];

        let mut stream = Vec::new();
        stream.extend_from_slice(&f1);
        stream.extend_from_slice(&pad);
        stream.extend_from_slice(&f2);

        let mut pieces = Vec::new();
        for chunk in stream.chunks(piece_len as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        let info = OwnedBencode::Dict(vec![
            (b"name".to_vec(), OwnedBencode::bytes("test_pack")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
            (
                b"files".to_vec(),
                OwnedBencode::List(vec![
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(10000)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![OwnedBencode::bytes("book1.epub")]),
                        ),
                    ]),
                    OwnedBencode::Dict(vec![
                        (b"attr".to_vec(), OwnedBencode::bytes("p")),
                        (b"length".to_vec(), OwnedBencode::Int(6384)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![
                                OwnedBencode::bytes(".pad"),
                                OwnedBencode::bytes("6384"),
                            ]),
                        ),
                    ]),
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(5000)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![OwnedBencode::bytes("book2.pdf")]),
                        ),
                    ]),
                ]),
            ),
        ]);

        let torrent = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
        let meta = TorrentMeta::from_bytes(&torrent).unwrap();
        assert_eq!(meta.version, TorrentVersion::V1);
        assert_eq!(meta.files.len(), 3);
        assert_eq!(meta.real_files().count(), 2);

        let real: Vec<_> = meta.real_files().collect();
        assert_eq!(real[0].file_index, Some(0));
        assert_eq!(real[0].v1_offset, 0);
        assert_eq!(real[1].file_index, Some(1));
        assert_eq!(real[1].v1_offset, 16384); // Pad file offset properly accounted for!
        assert_eq!(meta.v1_pieces.len(), 2);
    }

    #[test]
    fn parses_hybrid_v1_v2_torrent_and_merges_file_tree_roots() {
        let piece_len = 16384u32;
        let payload = b"hybrid torrent payload";
        let v1_piece: [u8; 20] = Sha1::digest(payload).into();
        let v2_root: [u8; 32] = Sha256::digest(payload).into();

        let file_tree = OwnedBencode::Dict(vec![(
            b"sub".to_vec(),
            OwnedBencode::Dict(vec![(
                b"paper.pdf".to_vec(),
                OwnedBencode::Dict(vec![(
                    b"".to_vec(),
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(payload.len() as i64)),
                        (b"pieces root".to_vec(), OwnedBencode::Bytes(v2_root.to_vec())),
                    ]),
                )]),
            )]),
        )]);

        let info = OwnedBencode::Dict(vec![
            (b"file tree".to_vec(), file_tree),
            (
                b"files".to_vec(),
                OwnedBencode::List(vec![OwnedBencode::Dict(vec![
                    (b"length".to_vec(), OwnedBencode::Int(payload.len() as i64)),
                    (
                        b"path".to_vec(),
                        OwnedBencode::List(vec![
                            OwnedBencode::bytes("sub"),
                            OwnedBencode::bytes("paper.pdf"),
                        ]),
                    ),
                ])]),
            ),
            (b"meta version".to_vec(), OwnedBencode::Int(2)),
            (b"name".to_vec(), OwnedBencode::bytes("hybrid_pack")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(v1_piece.to_vec())),
        ]);

        let raw = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
        let meta = TorrentMeta::from_bytes(&raw).unwrap();
        assert_eq!(meta.version, TorrentVersion::Hybrid);
        assert!(meta.v1_infohash.is_some());
        assert!(meta.v2_infohash.is_some());
        assert_eq!(meta.files.len(), 1);
        assert_eq!(meta.files[0].path, "sub/paper.pdf");
        assert_eq!(meta.files[0].v2_pieces_root, Some(v2_root));
    }

    #[test]
    fn rejects_traversal_in_torrent_name_v1_paths_and_v2_file_tree() {
        let piece_len = 16384u32;
        let payload = b"payload";
        let v1_piece: [u8; 20] = Sha1::digest(payload).into();
        let v2_root: [u8; 32] = Sha256::digest(payload).into();

        // Traversal in info.name
        let bad_name_info = OwnedBencode::Dict(vec![
            (b"length".to_vec(), OwnedBencode::Int(payload.len() as i64)),
            (b"name".to_vec(), OwnedBencode::bytes("../escape")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(v1_piece.to_vec())),
        ]);
        let raw_bad_name = OwnedBencode::Dict(vec![(b"info".to_vec(), bad_name_info)]).encode();
        assert!(TorrentMeta::from_bytes(&raw_bad_name).is_err());

        // Traversal in info.files[].path
        let bad_path_info = OwnedBencode::Dict(vec![
            (
                b"files".to_vec(),
                OwnedBencode::List(vec![OwnedBencode::Dict(vec![
                    (b"length".to_vec(), OwnedBencode::Int(payload.len() as i64)),
                    (
                        b"path".to_vec(),
                        OwnedBencode::List(vec![
                            OwnedBencode::bytes(".."),
                            OwnedBencode::bytes("secret.epub"),
                        ]),
                    ),
                ])]),
            ),
            (b"name".to_vec(), OwnedBencode::bytes("pack")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(v1_piece.to_vec())),
        ]);
        let raw_bad_path = OwnedBencode::Dict(vec![(b"info".to_vec(), bad_path_info)]).encode();
        assert!(TorrentMeta::from_bytes(&raw_bad_path).is_err());

        // Traversal in BEP 52 file tree
        let bad_tree = OwnedBencode::Dict(vec![(
            b"..".to_vec(),
            OwnedBencode::Dict(vec![(
                b"evil.pdf".to_vec(),
                OwnedBencode::Dict(vec![(
                    b"".to_vec(),
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(payload.len() as i64)),
                        (b"pieces root".to_vec(), OwnedBencode::Bytes(v2_root.to_vec())),
                    ]),
                )]),
            )]),
        )]);
        let bad_v2_info = OwnedBencode::Dict(vec![
            (b"file tree".to_vec(), bad_tree),
            (b"meta version".to_vec(), OwnedBencode::Int(2)),
            (b"name".to_vec(), OwnedBencode::bytes("v2pack")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
        ]);
        let raw_bad_v2 = OwnedBencode::Dict(vec![(b"info".to_vec(), bad_v2_info)]).encode();
        assert!(TorrentMeta::from_bytes(&raw_bad_v2).is_err());
    }
}
