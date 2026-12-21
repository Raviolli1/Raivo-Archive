//! Zero-full-download `BEP 9` (`ut_metadata`) + Remote ZIP/ZIP64 Tail Harvester.
//!
//! Connects to an existing BitTorrent swarm using only a magnet URI (or cached `.torrent`),
//! pulls its metadata dictionary via `BEP 9` with `default_dont_download = true`, and—for any
//! `.zip` / ZIP64 containers inside the torrent—prioritizes and reads **strictly** the trailing
//! EOCD + ZIP64 + Central Directory pieces (`<0.1%` of multi-GB archives) to emit surgical
//! [`ContainerOffsetRecord`] rows without ever downloading the full archive payload.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use archive_schema::{
    compute_piece_span, extract_md5_from_path, CompressionFlag, ContainerOffsetRecord,
    ContainerType,
};
use container_index::{
    build_zip_tail_records, locate_zip_central_directory_from_tail, parse_zip64_eocd_record,
    parse_zip_central_directory_bytes, IndexError, TorrentError, TorrentFileEntry, TorrentMeta,
    ZipScanError, ZipTailLocation, ZIP_TAIL_WINDOW_MAX,
};
use libtorrent_bridge::{priority, BridgeError, LibtorrentSession};
use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};
use thiserror::Error;
use tracing::{debug, warn};

static HARVEST_SEQ: AtomicU64 = AtomicU64::new(1);

/// Default Central Directory byte safety cap per remote `.zip` (64 MiB).
pub const DEFAULT_MAX_ZIP_CD_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum HarvestError {
    #[error("neither a magnet URI nor initial .torrent bytes were provided")]
    MissingSource,
    #[error("libtorrent bridge error: {0}")]
    Libtorrent(#[from] BridgeError),
    #[error("torrent metadata parse error: {0}")]
    Torrent(#[from] TorrentError),
    #[error("container index error: {0}")]
    Index(#[from] IndexError),
    #[error("ZIP tail scan error: {0}")]
    Zip(#[from] ZipScanError),
    #[error("SHA-1 mismatch on harvested piece {piece_index}: expected {expected}, got {actual}")]
    PieceSha1Mismatch {
        piece_index: u32,
        expected: String,
        actual: String,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Configuration controlling a remote `BEP 9` + ZIP-tail harvest operation.
#[derive(Debug, Clone)]
pub struct HarvestOptions {
    /// When true, selectively fetch trailing EOCD + ZIP64 + Central Directory pieces
    /// for `.zip` files inside the torrent so individual inner files become sliceable.
    pub zip_tail: bool,
    /// Optional directory to read cached `<infohash>.torrent` files from and save
    /// newly exported `BEP 9` `.torrent` files into.
    pub save_torrents_dir: Option<PathBuf>,
    /// Temporary scratch directory for piece reads (cleaned up automatically per torrent).
    pub work_dir: PathBuf,
    /// Direct peer addresses (`ip:port`) to connect immediately (e.g. private/local seeders).
    pub direct_peers: Vec<SocketAddr>,
    /// Maximum time to wait for `BEP 9` (`ut_metadata`) metadata resolution.
    pub metadata_timeout: Duration,
    /// Maximum time to wait for each prioritized ZIP tail / Central Directory piece span.
    pub piece_timeout: Duration,
    /// Safety limit on Central Directory size fetched per remote `.zip`.
    pub max_cd_bytes: u64,
    /// Infer 32-hex MD5 digests from filenames when present.
    pub infer_md5_from_filename: bool,
}

impl HarvestOptions {
    pub fn with_work_dir(work_dir: impl Into<PathBuf>) -> Self {
        Self {
            zip_tail: true,
            save_torrents_dir: None,
            work_dir: work_dir.into(),
            direct_peers: Vec::new(),
            metadata_timeout: Duration::from_secs(30),
            piece_timeout: Duration::from_secs(30),
            max_cd_bytes: DEFAULT_MAX_ZIP_CD_BYTES,
            infer_md5_from_filename: true,
        }
    }
}

/// Structured summary of harvesting one torrent via `BEP 9` + optional remote ZIP-tail scanning.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedTorrentReport {
    pub name: String,
    pub v1_infohash: Option<String>,
    pub v2_infohash: Option<String>,
    pub torrent_total_length: u64,
    pub metadata_bytes: usize,
    pub used_cached_torrent: bool,
    pub saved_torrent_path: Option<PathBuf>,
    pub loose_records: usize,
    pub zip_containers_seen: usize,
    pub zip_containers_harvested: usize,
    pub zip_records: usize,
    pub zip_tail_bytes_downloaded: u64,
    pub warnings: Vec<String>,
}

/// Harvests a single torrent from either a bare magnet URI (via `BEP 9` `ut_metadata`)
/// or pre-existing `.torrent` bytes, emitting [`ContainerOffsetRecord`] rows for all
/// loose files and (when `opts.zip_tail == true`) every member inside remote `.zip`/ZIP64
/// containers by downloading strictly their trailing EOCD + Central Directory pieces.
pub fn harvest_magnet_or_torrent(
    session: &LibtorrentSession,
    magnet_uri: Option<&str>,
    initial_torrent_bytes: Option<&[u8]>,
    infohash_hint: Option<&str>,
    opts: &HarvestOptions,
) -> Result<(Vec<ContainerOffsetRecord>, HarvestedTorrentReport), HarvestError> {
    if magnet_uri.is_none() && initial_torrent_bytes.is_none() {
        return Err(HarvestError::MissingSource);
    }

    // 1. Check optional on-disk `.torrent` cache if no initial bytes were passed.
    let mut cached_bytes: Option<Vec<u8>> = initial_torrent_bytes.map(|b| b.to_vec());
    let mut used_cached_torrent = false;
    if cached_bytes.is_none() {
        if let (Some(ref cache_dir), Some(hint)) = (&opts.save_torrents_dir, infohash_hint) {
            let candidate = cache_dir.join(format!("{}.torrent", hint.to_ascii_lowercase()));
            if candidate.is_file() {
                if let Ok(bytes) = fs::read(&candidate) {
                    cached_bytes = Some(bytes);
                    used_cached_torrent = true;
                }
            }
        }
    }

    let seq = HARVEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_dir = opts
        .work_dir
        .join(format!("harvest_{}_{}", std::process::id(), seq));
    fs::create_dir_all(&stage_dir)?;

    // 2. Register handle with `default_dont_download = true` so ZERO unwanted payload is pulled.
    let hid = if let Some(ref bytes) = cached_bytes {
        session.add_torrent_bytes(bytes, &stage_dir, false, true, false)?
    } else {
        let magnet = magnet_uri.ok_or(HarvestError::MissingSource)?;
        session.add_magnet_uri(magnet, &stage_dir, true, false)?
    };

    let result = (|| -> Result<(Vec<ContainerOffsetRecord>, HarvestedTorrentReport), HarvestError> {
        for peer in &opts.direct_peers {
            let _ = session.connect_peer(hid, &peer.ip().to_string(), peer.port());
        }

        let torrent_bytes = if let Some(bytes) = cached_bytes {
            bytes
        } else {
            session.wait_for_metadata(hid, opts.metadata_timeout)?;
            session.export_torrent_bytes(hid)?
        };

        let meta = TorrentMeta::from_bytes(&torrent_bytes)?;
        let v1_hex = meta.v1_infohash_hex();
        let v2_hex = meta.v2_infohash_hex();

        let saved_torrent_path = if let Some(ref dir) = opts.save_torrents_dir {
            fs::create_dir_all(dir)?;
            let stem = v2_hex
                .as_deref()
                .or(v1_hex.as_deref())
                .or(infohash_hint)
                .unwrap_or("harvested")
                .to_ascii_lowercase();
            let path = dir.join(format!("{stem}.torrent"));
            if !used_cached_torrent || !path.is_file() {
                write_atomic(&path, &torrent_bytes)?;
            }
            Some(path)
        } else {
            None
        };

        let mut records = Vec::new();
        let mut piece_cache: HashMap<u32, Vec<u8>> = HashMap::new();
        let mut zip_tail_bytes_downloaded = 0u64;
        let mut loose_records = 0usize;
        let mut zip_containers_seen = 0usize;
        let mut zip_containers_harvested = 0usize;
        let mut zip_records = 0usize;
        let mut warnings = Vec::new();

        for entry in meta.real_files() {
            let is_zip = entry.path.to_ascii_lowercase().ends_with(".zip");
            if is_zip {
                zip_containers_seen += 1;
            }

            if opts.zip_tail && is_zip && entry.length >= 22 && !meta.v1_pieces.is_empty() {
                match harvest_single_remote_zip(
                    session,
                    hid,
                    &meta,
                    entry,
                    &mut piece_cache,
                    &mut zip_tail_bytes_downloaded,
                    opts,
                ) {
                    Ok(z_recs) => {
                        debug!(
                            torrent = %meta.name,
                            container = %entry.path,
                            members = z_recs.len(),
                            tail_bytes = zip_tail_bytes_downloaded,
                            "harvested remote ZIP Central Directory"
                        );
                        zip_containers_harvested += 1;
                        zip_records += z_recs.len();
                        records.extend(z_recs);
                        continue;
                    }
                    Err(err) => {
                        let msg = format!(
                            "ZIP-tail harvest failed for '{}' in '{}' (falling back to LooseFile): {err}",
                            entry.path, meta.name
                        );
                        warn!("{msg}");
                        warnings.push(msg);
                    }
                }
            }

            // Loose file (or fallback when ZIP-tail is disabled / fails).
            let (start_piece, end_piece, intra_piece_offset) =
                compute_piece_span(entry.v1_offset, entry.length, meta.piece_length);
            let piece_sha1_list = meta.piece_hashes_range(start_piece, end_piece)?;
            let file_md5 = if opts.infer_md5_from_filename {
                extract_md5_from_path(&entry.path)
            } else {
                None
            };
            let bt2_merkle_root = entry.v2_pieces_root.map(hex::encode);

            records.push(ContainerOffsetRecord {
                file_sha256: None,
                file_md5,
                bt2_merkle_root,
                v1_infohash: v1_hex.clone(),
                v2_infohash: v2_hex.clone(),
                torrent_name: meta.name.clone(),
                torrent_file_index: entry.file_index.unwrap_or(0),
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
            loose_records += 1;
        }

        let report = HarvestedTorrentReport {
            name: meta.name,
            v1_infohash: v1_hex,
            v2_infohash: v2_hex,
            torrent_total_length: meta.total_v1_stream_length,
            metadata_bytes: torrent_bytes.len(),
            used_cached_torrent,
            saved_torrent_path,
            loose_records,
            zip_containers_seen,
            zip_containers_harvested,
            zip_records,
            zip_tail_bytes_downloaded,
            warnings,
        };
        Ok((records, report))
    })();

    let _ = session.remove_torrent(hid, true);
    let _ = fs::remove_dir_all(&stage_dir);
    result
}

fn harvest_single_remote_zip(
    session: &LibtorrentSession,
    hid: i64,
    meta: &TorrentMeta,
    entry: &TorrentFileEntry,
    piece_cache: &mut HashMap<u32, Vec<u8>>,
    downloaded_bytes: &mut u64,
    opts: &HarvestOptions,
) -> Result<Vec<ContainerOffsetRecord>, HarvestError> {
    let tail_len = entry.length.min(ZIP_TAIL_WINDOW_MAX);
    let tail_rel_start = entry.length - tail_len;
    let tail_bytes = fetch_remote_range(
        session,
        hid,
        meta,
        entry.v1_offset + tail_rel_start,
        tail_len,
        piece_cache,
        downloaded_bytes,
        opts.piece_timeout,
    )?;

    let (cd_offset, cd_size) =
        match locate_zip_central_directory_from_tail(&tail_bytes, tail_rel_start, entry.length)? {
            ZipTailLocation::CentralDirectory {
                cd_offset,
                cd_size,
                ..
            } => (cd_offset, cd_size),
            ZipTailLocation::NeedsZip64Eocd { z64_eocd_offset } => {
                let z64_bytes = fetch_remote_range(
                    session,
                    hid,
                    meta,
                    entry.v1_offset + z64_eocd_offset,
                    56,
                    piece_cache,
                    downloaded_bytes,
                    opts.piece_timeout,
                )?;
                let (off, sz, _) = parse_zip64_eocd_record(&z64_bytes, entry.length)?;
                (off, sz)
            }
        };

    if cd_size > opts.max_cd_bytes {
        return Err(HarvestError::Zip(ZipScanError::Corrupt(format!(
            "Central Directory size {cd_size} exceeds safety cap {}",
            opts.max_cd_bytes
        ))));
    }

    let cd_bytes = fetch_remote_range(
        session,
        hid,
        meta,
        entry.v1_offset + cd_offset,
        cd_size,
        piece_cache,
        downloaded_bytes,
        opts.piece_timeout,
    )?;

    let cd_entries = parse_zip_central_directory_bytes(&cd_bytes, entry.length)?;
    let records = build_zip_tail_records(
        meta,
        entry,
        &cd_entries,
        cd_offset,
        opts.infer_md5_from_filename,
    )?;
    Ok(records)
}

#[allow(clippy::too_many_arguments)]
fn fetch_remote_range(
    session: &LibtorrentSession,
    hid: i64,
    meta: &TorrentMeta,
    global_start: u64,
    length: u64,
    piece_cache: &mut HashMap<u32, Vec<u8>>,
    downloaded_bytes: &mut u64,
    piece_timeout: Duration,
) -> Result<Vec<u8>, HarvestError> {
    if length == 0 {
        return Ok(Vec::new());
    }
    let (start_piece, end_piece, intra_offset) =
        compute_piece_span(global_start, length, meta.piece_length);

    let missing: Vec<u32> = (start_piece..=end_piece)
        .filter(|p| !piece_cache.contains_key(p))
        .collect();

    if !missing.is_empty() {
        let first_m = *missing.first().unwrap();
        let last_m = *missing.last().unwrap();
        session.prioritize_piece_range(hid, first_m, last_m, priority::TOP)?;
        session.wait_for_piece_range(hid, first_m, last_m, piece_timeout)?;

        for piece_idx in missing {
            let piece_bytes =
                session.read_piece_blocking(hid, piece_idx, piece_timeout.min(Duration::from_secs(10)))?;
            if let Some(expected_sha1) = meta.v1_pieces.get(piece_idx as usize) {
                let actual: [u8; 20] = Sha1::digest(&piece_bytes).into();
                if actual != *expected_sha1 {
                    return Err(HarvestError::PieceSha1Mismatch {
                        piece_index: piece_idx,
                        expected: hex::encode(expected_sha1),
                        actual: hex::encode(actual),
                    });
                }
            }
            *downloaded_bytes = downloaded_bytes.saturating_add(piece_bytes.len() as u64);
            piece_cache.insert(piece_idx, piece_bytes);
        }
    }

    let mut combined = Vec::new();
    for piece_idx in start_piece..=end_piece {
        if let Some(bytes) = piece_cache.get(&piece_idx) {
            combined.extend_from_slice(bytes);
        }
    }

    let start = intra_offset as usize;
    let end = start + length as usize;
    if end > combined.len() {
        return Err(HarvestError::Zip(ZipScanError::Corrupt(format!(
            "remote piece range {start}..{end} exceeded fetched buffer {}",
            combined.len()
        ))));
    }
    Ok(combined[start..end].to_vec())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    let tmp = path.with_extension("torrent.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FetchRequest, FetchTier, HybridArchiveClient};
    use container_index::bencode::OwnedBencode;
    use container_index::zip::build_test_zip;
    use libtorrent_bridge::loopback_session_config;
    use tempfile::tempdir;

    /// Live End-to-End Loopback Test:
    /// 1. Cold Seeder seeds a multi-piece `.zip` (~180 KiB, 11+ pieces) containing
    ///    padded filler + a STORE book + a DEFLATE book (with mismatched 4-byte LFH extras).
    /// 2. Harvester joins ONLY via a bare `magnet:?xt=urn:btih:...` URI -> pulls BEP 9
    ///    metadata -> fetches ONLY the trailing ZIP Central Directory piece(s)
    ///    (`zip_tail_bytes_downloaded < total_archive_bytes / 2`) -> emits surgical
    ///    `ContainerOffsetRecord`s!
    /// 3. `HybridArchiveClient` takes a harvested record, surgically slices ONLY that
    ///    book's pieces over loopback BitTorrent (resolving the variable-length LFH on the
    ///    fly!), verifies CRC-32, and promotes it to a standalone Hot Tier BitTorrent v2 swarm!
    #[test]
    fn live_bep9_zip_tail_harvest_and_surgical_cold_to_hot_extraction() {
        let dir = tempdir().unwrap();
        let seed_dir = dir.path().join("seed");
        let work_dir = dir.path().join("work");
        let cache_dir = dir.path().join("torrents");
        fs::create_dir_all(&seed_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        let filler1: Vec<u8> = (0..130_000).map(|i| ((i * 13 + 7) % 251) as u8).collect();
        let target_book = b"Decentralized Library Monograph - Compressed DEFLATE edition! ".repeat(400);
        let mut mh = archive_schema::MultiHasher::new();
        mh.update(&target_book);
        let target_md5 = mh.finalize().md5_hex();
        let book_inner_path = format!("books/{target_md5}.epub");
        let filler2: Vec<u8> = (0..90_000).map(|i| ((i * 29 + 5) % 251) as u8).collect();
        let zip_bytes = build_test_zip(&[
            ("padding/filler1.bin", &filler1, false),
            (&book_inner_path, &target_book, true),
            ("padding/filler2.bin", &filler2, false),
        ]);
        fs::write(seed_dir.join("mega_corpus.zip"), &zip_bytes).unwrap();

        let piece_len = 16_384u32;
        let mut pieces = Vec::new();
        for chunk in zip_bytes.chunks(piece_len as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let info = OwnedBencode::Dict(vec![
            (b"length".to_vec(), OwnedBencode::Int(zip_bytes.len() as i64)),
            (b"name".to_vec(), OwnedBencode::bytes("mega_corpus.zip")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
        ]);
        let torrent_bytes = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
        let orig_meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
        let v1_ih = orig_meta.v1_infohash_hex().unwrap();

        // Start live Cold Seeder
        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let seed_h = seeder
            .add_torrent_bytes(&torrent_bytes, &seed_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(seed_h, Duration::from_secs(10)).unwrap();
        let seeder_addr: SocketAddr = format!("127.0.0.1:{}", seeder.listen_port())
            .parse()
            .unwrap();

        // Harvester joins strictly by bare magnet URI!
        let harvester_session = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let magnet = format!("magnet:?xt=urn:btih:{v1_ih}&dn=mega_corpus.zip");
        let mut opts = HarvestOptions::with_work_dir(&work_dir);
        opts.save_torrents_dir = Some(cache_dir.clone());
        opts.direct_peers = vec![seeder_addr];

        let (records, report) = harvest_magnet_or_torrent(
            &harvester_session,
            Some(&magnet),
            None,
            Some(&v1_ih),
            &opts,
        )
        .unwrap();

        assert_eq!(report.v1_infohash.as_deref(), Some(v1_ih.as_str()));
        assert_eq!(report.zip_containers_seen, 1);
        assert_eq!(report.zip_containers_harvested, 1);
        assert_eq!(report.zip_records, 3);
        assert!(report.saved_torrent_path.as_ref().unwrap().is_file());
        assert!(
            report.zip_tail_bytes_downloaded < zip_bytes.len() as u64 / 2,
            "expected tail-only harvest (<50% of ZIP), downloaded {} / {} bytes",
            report.zip_tail_bytes_downloaded,
            zip_bytes.len()
        );

        let book_rec = records
            .iter()
            .find(|r| r.inner_path.as_deref() == Some(book_inner_path.as_str()))
            .unwrap()
            .clone();
        assert_eq!(book_rec.file_md5.as_deref(), Some(target_md5.as_str()));
        assert!(container_index::is_deferred_lfh_zip_record(&book_rec));

        // Now surgically extract THAT single book via HybridArchiveClient (Cold -> Hot v2!)
        let reader = HybridArchiveClient::new(
            dir.path().join("reader_cas"),
            &loopback_session_config(),
        )
        .unwrap();
        let mut req = FetchRequest::from_record(book_rec);
        req.cold_peers = vec![seeder_addr];
        req.cold_total_stream_len = Some(orig_meta.total_v1_stream_length);

        let outcome = reader.fetch_or_promote(&req).unwrap();
        assert_eq!(outcome.tier, FetchTier::ColdSlicedAndPromoted);
        assert_eq!(fs::read(&outcome.saved_path).unwrap(), target_book);
        assert!(
            outcome.raw_network_bytes_fetched < zip_bytes.len() as u64 / 3,
            "expected surgical book extraction (<33% of ZIP), fetched {} / {} bytes",
            outcome.raw_network_bytes_fetched,
            zip_bytes.len()
        );
        assert_eq!(outcome.promoted_v2_infohash.as_deref().unwrap().len(), 64);
    }
}
