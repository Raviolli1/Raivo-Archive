//! Zero-metadata `BEP 3` BitTorrent v1 Peer Wire Protocol surgical piece-slicer.
//!
//! Unlike conventional BitTorrent clients that must first download the entire
//! 1–4 MB `.torrent` info dictionary via `BEP 9` (`ut_metadata`), this client
//! uses a pre-indexed [`ContainerOffsetRecord`] containing `(v1_infohash,
//! piece_length, start_piece..=end_piece, piece_sha1_list, intra_piece_offset,
//! byte_length)` to:
//! 1. Complete a standard 68-byte `BEP 3` handshake directly with a swarm peer.
//! 2. Request **only** the 16 KiB sub-blocks belonging to `[start_piece..=end_piece]`.
//! 3. Verify every piece's `SHA-1` against `record.piece_sha1_list`.
//! 4. Slice `[intra_piece_offset .. +byte_length]`, inflate `DEFLATE` if `.zip`,
//!    and validate `CRC-32`, `SHA-256`, `MD5`, and `BEP 52` Merkle root.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use archive_schema::{CompressionFlag, ContainerOffsetRecord, ContainerType, MultiHasher};
use flate2::read::DeflateDecoder;
use neural_codec::RnlmModel;
use sha1::{Digest as _, Sha1};
use thiserror::Error;
use tracing::{debug, warn};

const PROTOCOL_STR: &[u8; 19] = b"BitTorrent protocol";
const BLOCK_SIZE: u32 = 16_384; // Standard 16 KiB BEP 3 request block size
const MAX_INFLIGHT_REQUESTS: usize = 16;
const MAX_CHOKES_PER_PEER: usize = 4;
const MAX_IDLE_FRAMES: usize = 256;
const MAX_MESSAGE_LEN: u32 = 256 * 1024; // Guard against malicious giant frames

const MSG_CHOKE: u8 = 0;
const MSG_UNCHOKE: u8 = 1;
const MSG_INTERESTED: u8 = 2;
const MSG_HAVE: u8 = 4;
const MSG_BITFIELD: u8 = 5;
const MSG_REQUEST: u8 = 6;
const MSG_PIECE: u8 = 7;

#[derive(Debug, Error)]
pub enum WireSliceError {
    #[error("I/O error communicating with peer {peer}: {source}")]
    Io {
        peer: SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("record lacks v1_infohash or piece_sha1_list required for BEP 3 wire slicing")]
    MissingV1Metadata,
    #[error("invalid v1_infohash hex: {0}")]
    InvalidInfohash(String),
    #[error("piece hash count mismatch: expected {expected} hashes for {start}..={end}, got {actual}")]
    PieceHashCountMismatch {
        start: u32,
        end: u32,
        expected: usize,
        actual: usize,
    },
    #[error("protocol error from peer {peer}: {detail}")]
    Protocol { peer: SocketAddr, detail: String },
    #[error("peer {peer} does not advertise any needed pieces in {start}..={end}")]
    PeerMissingPieces {
        peer: SocketAddr,
        start: u32,
        end: u32,
    },
    #[error("SHA-1 mismatch on piece {piece_index} from peer {peer}: expected {expected}, got {actual}")]
    PieceSha1Mismatch {
        peer: SocketAddr,
        piece_index: u32,
        expected: String,
        actual: String,
    },
    #[error("CRC-32 mismatch: expected {expected:#010x}, got {actual:#010x}")]
    Crc32Mismatch { expected: u32, actual: u32 },
    #[error("SHA-256 mismatch: expected {expected}, got {actual}")]
    Sha256Mismatch { expected: String, actual: String },
    #[error("MD5 mismatch: expected {expected}, got {actual}")]
    Md5Mismatch { expected: String, actual: String },
    #[error("uncompressed length mismatch: expected {expected}, got {actual}")]
    UncompressedLengthMismatch { expected: u64, actual: u64 },
    #[error("unsupported compression flag {0:?}")]
    UnsupportedCompression(CompressionFlag),
    #[error("RaivoPack (.rpk) decode/reconstruct error: {0}")]
    Rpk(String),
    #[error("timed out fetching pieces {start}..={end}")]
    Timeout { start: u32, end: u32 },
    #[error("all {attempted} peer(s) failed to serve pieces {start}..={end}: {last_error}")]
    AllPeersFailed {
        attempted: usize,
        start: u32,
        end: u32,
        last_error: String,
    },
}

/// Verified payload and transfer telemetry produced by the zero-metadata `BEP 3` wire slicer.
#[derive(Debug, Clone)]
pub struct WireSliceOutcome {
    pub bytes: Vec<u8>,
    pub raw_piece_bytes_downloaded: u64,
    pub pieces_fetched: usize,
    pub peer_used: SocketAddr,
    pub sha256_hex: String,
    pub md5_hex: String,
    pub bt2_merkle_root_hex: Option<String>,
}

/// Attempts to fetch strictly `[record.start_piece ..= record.end_piece]` across
/// candidate `peers` using the zero-metadata `BEP 3` wire protocol, verifying
/// every piece `SHA-1` and returning the extracted, decompressed, verified file.
pub fn slice_record_from_peers(
    record: &ContainerOffsetRecord,
    peers: &[SocketAddr],
    total_torrent_len: Option<u64>,
    timeout: Duration,
) -> Result<WireSliceOutcome, WireSliceError> {
    slice_record_from_peers_with_dict(record, peers, total_torrent_len, None, timeout)
}

/// Same as [`slice_record_from_peers`], accepting an optional trained `ZstdDictV1` dictionary
/// for `ContainerType::RaivoPack` frames compressed with `CompressionFlag::ZstdDict`.
pub fn slice_record_from_peers_with_dict(
    record: &ContainerOffsetRecord,
    peers: &[SocketAddr],
    total_torrent_len: Option<u64>,
    rpk_dict: Option<&[u8]>,
    timeout: Duration,
) -> Result<WireSliceOutcome, WireSliceError> {
    slice_record_from_peers_with_dict_resolver(
        record,
        peers,
        total_torrent_len,
        rpk_dict,
        |_| None,
        timeout,
    )
}

/// Same as [`slice_record_from_peers_with_dict`], accepting a `dict_resolver` closure keyed by
/// the 32-byte `RpfFrameHeader.dict_sha256` embedded inside the sliced solid frame header.
/// Enables strictly 1-piece slicing of external pinned Stage A dictionaries with zero Piece 0 I/O!
pub fn slice_record_from_peers_with_dict_resolver<F>(
    record: &ContainerOffsetRecord,
    peers: &[SocketAddr],
    total_torrent_len: Option<u64>,
    rpk_dict: Option<&[u8]>,
    dict_resolver: F,
    timeout: Duration,
) -> Result<WireSliceOutcome, WireSliceError>
where
    F: FnMut(&[u8; 32]) -> Option<Vec<u8>>,
{
    slice_record_from_peers_with_codec_resolvers(
        record,
        peers,
        total_torrent_len,
        rpk_dict,
        dict_resolver,
        |_| None,
        timeout,
    )
}

/// Same as [`slice_record_from_peers_with_dict_resolver`], additionally accepting a Stage B
/// `neural_resolver` closure keyed by `RpfFrameHeader.dict_sha256` (`model_sha256`) for strictly
/// 1-piece slicing of `CompressionFlag::NeuralAns` `.rpk` swarms!
pub fn slice_record_from_peers_with_codec_resolvers<F, N>(
    record: &ContainerOffsetRecord,
    peers: &[SocketAddr],
    total_torrent_len: Option<u64>,
    rpk_dict: Option<&[u8]>,
    mut dict_resolver: F,
    mut neural_resolver: N,
    timeout: Duration,
) -> Result<WireSliceOutcome, WireSliceError>
where
    F: FnMut(&[u8; 32]) -> Option<Vec<u8>>,
    N: FnMut(&[u8; 32]) -> Option<Arc<RnlmModel>>,
{
    let infohash = parse_v1_infohash(record)?;
    if record.piece_length == 0
        || record.piece_length > container_index::MAX_SLICE_PIECE_LENGTH
    {
        return Err(WireSliceError::Rpk(format!(
            "piece_length {} out of bounds (1..={})",
            record.piece_length,
            container_index::MAX_SLICE_PIECE_LENGTH
        )));
    }
    if record.end_piece < record.start_piece {
        return Err(WireSliceError::Rpk(format!(
            "invalid piece range {}..={}",
            record.start_piece, record.end_piece
        )));
    }
    if record.uncompressed_length > container_index::MAX_SLICE_UNCOMPRESSED_BYTES {
        return Err(WireSliceError::Rpk(format!(
            "uncompressed_length {} exceeds safety limit {}",
            record.uncompressed_length,
            container_index::MAX_SLICE_UNCOMPRESSED_BYTES
        )));
    }
    let expected_pieces_u64 = (record.end_piece as u64 - record.start_piece as u64) + 1;
    let expected_pieces = usize::try_from(expected_pieces_u64)
        .map_err(|_| WireSliceError::Rpk("piece range exceeds addressable usize".into()))?;
    if expected_pieces_u64.saturating_mul(record.piece_length as u64)
        > container_index::MAX_SLICE_RAW_BYTES.saturating_add(record.piece_length as u64)
    {
        return Err(WireSliceError::Rpk(format!(
            "requested piece range exceeds raw slice limit {}",
            container_index::MAX_SLICE_RAW_BYTES
        )));
    }
    if record.piece_sha1_list.len() != expected_pieces {
        return Err(WireSliceError::PieceHashCountMismatch {
            start: record.start_piece,
            end: record.end_piece,
            expected: expected_pieces,
            actual: record.piece_sha1_list.len(),
        });
    }
    if peers.is_empty() {
        return Err(WireSliceError::AllPeersFailed {
            attempted: 0,
            start: record.start_piece,
            end: record.end_piece,
            last_error: "empty peer list".into(),
        });
    }

    let mut last_err = String::new();
    for &peer in peers {
        match fetch_pieces_from_peer(peer, infohash, record, total_torrent_len, timeout) {
            Ok((raw_pieces_buf, raw_bytes_downloaded)) => {
                let outcome = extract_and_verify_payload_with_codec_resolvers(
                    record,
                    &raw_pieces_buf,
                    raw_bytes_downloaded,
                    expected_pieces,
                    peer,
                    rpk_dict,
                    &mut dict_resolver,
                    &mut neural_resolver,
                )?;
                return Ok(outcome);
            }
            Err(err) => {
                warn!(%peer, error = %err, "BEP 3 wire slice attempt failed; trying next peer");
                last_err = err.to_string();
            }
        }
    }

    Err(WireSliceError::AllPeersFailed {
        attempted: peers.len(),
        start: record.start_piece,
        end: record.end_piece,
        last_error: last_err,
    })
}

/// Fetches Piece 0 of a `.rpk` swarm over `BEP 3` to retrieve and SHA-256-verify
/// its shared `ZstdDictV1` domain dictionary once per swarm.
pub fn fetch_rpk_dictionary_from_peers(
    record: &ContainerOffsetRecord,
    piece0_sha1: [u8; 20],
    peers: &[SocketAddr],
    total_torrent_len: Option<u64>,
    timeout: Duration,
) -> Result<(Option<container_index::rpk::RpkDictionary>, u64), WireSliceError> {
    let infohash = parse_v1_infohash(record)?;
    if peers.is_empty() {
        return Err(WireSliceError::AllPeersFailed {
            attempted: 0,
            start: 0,
            end: 0,
            last_error: "empty peer list".into(),
        });
    }

    let mut p0_rec = record.clone();
    p0_rec.start_piece = 0;
    p0_rec.end_piece = 0;
    p0_rec.piece_sha1_list = vec![piece0_sha1];
    p0_rec.global_byte_offset = 0;
    p0_rec.intra_piece_offset = 0;
    p0_rec.byte_length = record.piece_length as u64;

    let mut last_err = String::new();
    for &peer in peers {
        match fetch_pieces_from_peer(peer, infohash, &p0_rec, total_torrent_len, timeout) {
            Ok((piece0_buf, raw_downloaded)) => {
                let parsed = container_index::parse_rpk_dictionary_from_piece0(&piece0_buf)
                    .map_err(|e| WireSliceError::Rpk(e.to_string()))?;
                return Ok((parsed, raw_downloaded));
            }
            Err(err) => {
                last_err = err.to_string();
            }
        }
    }

    Err(WireSliceError::AllPeersFailed {
        attempted: peers.len(),
        start: 0,
        end: 0,
        last_error: last_err,
    })
}

fn parse_v1_infohash(record: &ContainerOffsetRecord) -> Result<[u8; 20], WireSliceError> {
    let ih_hex = record
        .v1_infohash
        .as_deref()
        .ok_or(WireSliceError::MissingV1Metadata)?;
    if record.piece_sha1_list.is_empty() {
        return Err(WireSliceError::MissingV1Metadata);
    }
    let bytes = hex::decode(ih_hex).map_err(|_| WireSliceError::InvalidInfohash(ih_hex.into()))?;
    if bytes.len() != 20 {
        return Err(WireSliceError::InvalidInfohash(ih_hex.into()));
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&bytes);
    Ok(out)
}

struct PieceAssembly {
    piece_index: u32,
    piece_length: u32,
    expected_sha1: [u8; 20],
    expected_len: Option<usize>,
    /// Minimum bytes needed inside this piece for our file slice (used for unknown-length tail detection).
    min_needed_len: usize,
    blocks: HashMap<u32, Vec<u8>>,
    inflight_blocks: HashSet<u32>,
    verified_bytes: Option<Vec<u8>>,
}

impl PieceAssembly {
    fn is_done(&self) -> bool {
        self.verified_bytes.is_some()
    }

    fn clear_inflight(&mut self) {
        self.inflight_blocks.clear();
    }

    /// Returns the next `(begin, length)` 16 KiB block request not yet received or inflight.
    fn next_block_to_request(&mut self) -> Option<(u32, u32)> {
        if self.is_done() {
            return None;
        }
        let max_len = self
            .expected_len
            .map(|l| l as u32)
            .unwrap_or(self.piece_length);
        let mut begin = 0u32;
        while begin < max_len {
            if !self.blocks.contains_key(&begin) && !self.inflight_blocks.contains(&begin) {
                let len = BLOCK_SIZE.min(max_len - begin);
                self.inflight_blocks.insert(begin);
                return Some((begin, len));
            }
            begin = begin.checked_add(BLOCK_SIZE)?;
        }
        None
    }

    /// Inserts a received block after strict bounds/alignment checks and verifies `SHA-1` on completion.
    fn insert_block(&mut self, begin: u32, data: Vec<u8>, peer: SocketAddr) -> Result<bool, WireSliceError> {
        if self.is_done() {
            return Ok(true);
        }
        if data.is_empty() {
            return Err(WireSliceError::Protocol {
                peer,
                detail: "empty PIECE block payload".into(),
            });
        }
        if data.len() > BLOCK_SIZE as usize {
            return Err(WireSliceError::Protocol {
                peer,
                detail: format!("oversized PIECE block payload ({} bytes)", data.len()),
            });
        }
        if !begin.is_multiple_of(BLOCK_SIZE) {
            return Err(WireSliceError::Protocol {
                peer,
                detail: format!("unaligned PIECE block offset {begin}"),
            });
        }
        let max_len = self.expected_len.unwrap_or(self.piece_length as usize);
        let end = (begin as usize)
            .checked_add(data.len())
            .ok_or_else(|| WireSliceError::Protocol {
                peer,
                detail: "PIECE block offset overflow".into(),
            })?;
        if end > max_len {
            return Err(WireSliceError::Protocol {
                peer,
                detail: format!("PIECE block {begin}..{end} exceeds piece length {max_len}"),
            });
        }
        if self.expected_len.is_some() && end < max_len && data.len() < BLOCK_SIZE as usize {
            return Err(WireSliceError::Protocol {
                peer,
                detail: format!("short non-final PIECE block ({} bytes at {begin})", data.len()),
            });
        }

        self.inflight_blocks.remove(&begin);
        self.blocks.insert(begin, data);

        // Assemble contiguous prefix starting from offset 0.
        let mut assembled = Vec::new();
        let mut cursor = 0u32;
        while let Some(chunk) = self.blocks.get(&cursor) {
            if chunk.is_empty() {
                break;
            }
            let Some(next) = cursor.checked_add(chunk.len() as u32) else {
                break;
            };
            assembled.extend_from_slice(chunk);
            cursor = next;
        }

        if let Some(target_len) = self.expected_len {
            if assembled.len() == target_len {
                let actual: [u8; 20] = Sha1::digest(&assembled).into();
                if actual != self.expected_sha1 {
                    return Err(WireSliceError::PieceSha1Mismatch {
                        peer,
                        piece_index: self.piece_index,
                        expected: hex::encode(self.expected_sha1),
                        actual: hex::encode(actual),
                    });
                }
                self.verified_bytes = Some(assembled);
                return Ok(true);
            }
        } else if assembled.len() >= self.min_needed_len {
            // Unknown-length final piece: verify SHA-1 at contiguous block boundaries.
            let actual: [u8; 20] = Sha1::digest(&assembled).into();
            if actual == self.expected_sha1 {
                self.verified_bytes = Some(assembled);
                return Ok(true);
            }
        }

        Ok(false)
    }
}

fn fetch_pieces_from_peer(
    peer: SocketAddr,
    infohash: [u8; 20],
    record: &ContainerOffsetRecord,
    total_torrent_len: Option<u64>,
    timeout: Duration,
) -> Result<(Vec<u8>, u64), WireSliceError> {
    let deadline = Instant::now() + timeout;
    let mut stream = TcpStream::connect_timeout(&peer, timeout.min(Duration::from_secs(5)))
        .map_err(|source| WireSliceError::Io { peer, source })?;
    stream
        .set_nodelay(true)
        .map_err(|source| WireSliceError::Io { peer, source })?;
    let io_timeout = timeout.min(Duration::from_secs(5));
    stream
        .set_read_timeout(Some(io_timeout))
        .map_err(|source| WireSliceError::Io { peer, source })?;
    stream
        .set_write_timeout(Some(io_timeout))
        .map_err(|source| WireSliceError::Io { peer, source })?;

    // 1. Send standard 68-byte BEP 3 handshake (zero reserved bytes -> clean BEP 3 BITFIELD).
    let mut handshake = [0u8; 68];
    handshake[0] = 19;
    handshake[1..20].copy_from_slice(PROTOCOL_STR);
    // bytes 20..28 remain 0 (pure BEP 3)
    handshake[28..48].copy_from_slice(&infohash);
    handshake[48..68].copy_from_slice(b"-DL0100-SLICER000001");
    stream
        .write_all(&handshake)
        .map_err(|source| WireSliceError::Io { peer, source })?;

    // 2. Read and validate remote handshake.
    let mut remote_hs = [0u8; 68];
    stream
        .read_exact(&mut remote_hs)
        .map_err(|source| WireSliceError::Io { peer, source })?;
    if remote_hs[0] != 19 || &remote_hs[1..20] != PROTOCOL_STR {
        return Err(WireSliceError::Protocol {
            peer,
            detail: "invalid BitTorrent protocol handshake header".into(),
        });
    }
    if remote_hs[28..48] != infohash {
        return Err(WireSliceError::Protocol {
            peer,
            detail: "remote peer returned mismatched v1 infohash".into(),
        });
    }

    // 3. Express INTERESTED immediately.
    send_frame(&mut stream, MSG_INTERESTED, &[], peer)?;

    // 4. Initialize piece assemblies strictly for [start_piece..=end_piece].
    let effective_total_len = total_torrent_len
        .or((record.torrent_total_length > 0).then_some(record.torrent_total_length));
    let pl = record.piece_length as u64;
    let slice_end_global = record.global_byte_offset.saturating_add(record.byte_length);
    let mut assemblies: Vec<PieceAssembly> = record
        .piece_sha1_list
        .iter()
        .enumerate()
        .map(|(idx, &expected_sha1)| {
            let piece_index = record.start_piece + idx as u32;
            let piece_start_global = piece_index as u64 * pl;
            let expected_len = effective_total_len.map(|total| {
                pl.min(total.saturating_sub(piece_start_global)) as usize
            });
            let min_needed_len = if piece_index == record.end_piece {
                slice_end_global.saturating_sub(piece_start_global) as usize
            } else {
                record.piece_length as usize
            };
            // Any piece strictly before end_piece is guaranteed to be a full piece_length.
            let final_expected_len = if piece_index < record.end_piece {
                Some(record.piece_length as usize)
            } else {
                expected_len
            };
            PieceAssembly {
                piece_index,
                piece_length: record.piece_length,
                expected_sha1,
                expected_len: final_expected_len,
                min_needed_len,
                blocks: HashMap::new(),
                inflight_blocks: HashSet::new(),
                verified_bytes: None,
            }
        })
        .collect();

    let mut peer_choking = true;
    let mut peer_has_pieces: HashSet<u32> = HashSet::new();
    let mut saw_bitfield = false;
    let mut raw_bytes_downloaded: u64 = 0;
    let mut choke_count: usize = 0;
    let mut idle_frames: usize = 0;

    // 5. Message loop until every target piece passes SHA-1 verification.
    while !assemblies.iter().all(PieceAssembly::is_done) {
        if Instant::now() >= deadline {
            return Err(WireSliceError::Timeout {
                start: record.start_piece,
                end: record.end_piece,
            });
        }

        // Pipeline up to MAX_INFLIGHT_REQUESTS when unchoked.
        if !peer_choking {
            let mut inflight: usize = assemblies.iter().map(|a| a.inflight_blocks.len()).sum();
            for asm in &mut assemblies {
                while inflight < MAX_INFLIGHT_REQUESTS {
                    if saw_bitfield && !peer_has_pieces.contains(&asm.piece_index) {
                        break;
                    }
                    let Some((begin, len)) = asm.next_block_to_request() else {
                        break;
                    };
                    send_request(&mut stream, asm.piece_index, begin, len, peer)?;
                    inflight += 1;
                }
            }
        }

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(WireSliceError::Timeout {
                start: record.start_piece,
                end: record.end_piece,
            });
        };
        stream
            .set_read_timeout(Some(remaining.min(Duration::from_secs(2))))
            .map_err(|source| WireSliceError::Io { peer, source })?;

        let Some((msg_id, payload)) = read_frame(&mut stream, peer)? else {
            idle_frames += 1;
            if idle_frames > MAX_IDLE_FRAMES {
                return Err(WireSliceError::Protocol {
                    peer,
                    detail: "peer exceeded maximum idle frames without piece progress".into(),
                });
            }
            continue; // keep-alive
        };

        match msg_id {
            MSG_CHOKE => {
                peer_choking = true;
                choke_count += 1;
                for asm in &mut assemblies {
                    asm.clear_inflight();
                }
                if choke_count > MAX_CHOKES_PER_PEER {
                    return Err(WireSliceError::Protocol {
                        peer,
                        detail: format!("peer choked {choke_count} times"),
                    });
                }
                idle_frames += 1;
            }
            MSG_UNCHOKE => {
                peer_choking = false;
                debug!(%peer, "BEP 3 peer unchoked");
            }
            MSG_HAVE => {
                if payload.len() == 4 {
                    let idx = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    if idx >= record.start_piece && idx <= record.end_piece {
                        peer_has_pieces.insert(idx);
                    }
                }
                idle_frames += 1;
            }
            MSG_BITFIELD => {
                saw_bitfield = true;
                for p in record.start_piece..=record.end_piece {
                    let byte_idx = (p / 8) as usize;
                    let bit_mask = 0x80u8 >> (p % 8);
                    if payload.get(byte_idx).map(|&b| (b & bit_mask) != 0).unwrap_or(false) {
                        peer_has_pieces.insert(p);
                    }
                }
                if (record.start_piece..=record.end_piece)
                    .any(|p| !peer_has_pieces.contains(&p))
                {
                    return Err(WireSliceError::PeerMissingPieces {
                        peer,
                        start: record.start_piece,
                        end: record.end_piece,
                    });
                }
            }
            MSG_PIECE => {
                if payload.len() < 8 {
                    return Err(WireSliceError::Protocol {
                        peer,
                        detail: "truncated PIECE message".into(),
                    });
                }
                let piece_idx =
                    u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let begin =
                    u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let block = payload[8..].to_vec();
                raw_bytes_downloaded += block.len() as u64;

                if piece_idx >= record.start_piece && piece_idx <= record.end_piece {
                    let slot = (piece_idx - record.start_piece) as usize;
                    let is_new_block = !assemblies[slot].blocks.contains_key(&begin);
                    assemblies[slot].insert_block(begin, block, peer)?;
                    if is_new_block {
                        idle_frames = 0;
                    } else {
                        idle_frames += 1;
                    }
                } else {
                    idle_frames += 1;
                }
            }
            _ => {
                // Ignore irrelevant messages (NOT_INTERESTED, PORT, CANCEL, etc.).
                idle_frames += 1;
            }
        }

        if idle_frames > MAX_IDLE_FRAMES {
            return Err(WireSliceError::Protocol {
                peer,
                detail: "peer exceeded maximum idle frames without piece progress".into(),
            });
        }
    }

    let mut combined = Vec::new();
    for asm in assemblies {
        combined.extend_from_slice(asm.verified_bytes.as_deref().unwrap_or(&[]));
    }
    Ok((combined, raw_bytes_downloaded))
}

fn send_frame(stream: &mut TcpStream, msg_id: u8, payload: &[u8], peer: SocketAddr) -> Result<(), WireSliceError> {
    let len = (1 + payload.len()) as u32;
    let mut header = [0u8; 5];
    header[..4].copy_from_slice(&len.to_be_bytes());
    header[4] = msg_id;
    stream
        .write_all(&header)
        .map_err(|source| WireSliceError::Io { peer, source })?;
    if !payload.is_empty() {
        stream
            .write_all(payload)
            .map_err(|source| WireSliceError::Io { peer, source })?;
    }
    Ok(())
}

fn send_request(
    stream: &mut TcpStream,
    piece_index: u32,
    begin: u32,
    length: u32,
    peer: SocketAddr,
) -> Result<(), WireSliceError> {
    let mut body = [0u8; 12];
    body[0..4].copy_from_slice(&piece_index.to_be_bytes());
    body[4..8].copy_from_slice(&begin.to_be_bytes());
    body[8..12].copy_from_slice(&length.to_be_bytes());
    send_frame(stream, MSG_REQUEST, &body, peer)
}

fn read_frame(stream: &mut TcpStream, peer: SocketAddr) -> Result<Option<(u8, Vec<u8>)>, WireSliceError> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .map_err(|source| WireSliceError::Io { peer, source })?;
    let len = u32::from_be_bytes(len_buf);
    if len == 0 {
        return Ok(None);
    }
    if len > MAX_MESSAGE_LEN {
        return Err(WireSliceError::Protocol {
            peer,
            detail: format!("oversized BEP 3 message length {len}"),
        });
    }
    let mut id_buf = [0u8; 1];
    stream
        .read_exact(&mut id_buf)
        .map_err(|source| WireSliceError::Io { peer, source })?;
    let mut payload = vec![0u8; (len - 1) as usize];
    if !payload.is_empty() {
        stream
            .read_exact(&mut payload)
            .map_err(|source| WireSliceError::Io { peer, source })?;
    }
    Ok(Some((id_buf[0], payload)))
}

/// Slices `[intra_piece_offset .. +byte_length]`, decompresses if needed, and
/// cryptographically verifies `CRC-32`, `SHA-256`, and `MD5`.
pub fn extract_and_verify_payload(
    record: &ContainerOffsetRecord,
    raw_pieces_buf: &[u8],
    raw_piece_bytes_downloaded: u64,
    pieces_fetched: usize,
    peer_used: SocketAddr,
) -> Result<WireSliceOutcome, WireSliceError> {
    extract_and_verify_payload_with_dict(
        record,
        raw_pieces_buf,
        raw_piece_bytes_downloaded,
        pieces_fetched,
        peer_used,
        None,
    )
}

/// Same as [`extract_and_verify_payload`], accepting an optional trained `ZstdDictV1` dictionary
/// for `ContainerType::RaivoPack` solid frames (reconstructing both `FullRbk` and intra-frame `EditionDelta`).
pub fn extract_and_verify_payload_with_dict(
    record: &ContainerOffsetRecord,
    raw_pieces_buf: &[u8],
    raw_piece_bytes_downloaded: u64,
    pieces_fetched: usize,
    peer_used: SocketAddr,
    rpk_dict: Option<&[u8]>,
) -> Result<WireSliceOutcome, WireSliceError> {
    extract_and_verify_payload_with_dict_resolver(
        record,
        raw_pieces_buf,
        raw_piece_bytes_downloaded,
        pieces_fetched,
        peer_used,
        rpk_dict,
        |_| None,
    )
}

/// Same as [`extract_and_verify_payload_with_dict`], accepting a `dict_resolver` closure keyed by
/// the 32-byte `RpfFrameHeader.dict_sha256` embedded inside the sliced solid frame header.
pub fn extract_and_verify_payload_with_dict_resolver<F>(
    record: &ContainerOffsetRecord,
    raw_pieces_buf: &[u8],
    raw_piece_bytes_downloaded: u64,
    pieces_fetched: usize,
    peer_used: SocketAddr,
    rpk_dict: Option<&[u8]>,
    dict_resolver: F,
) -> Result<WireSliceOutcome, WireSliceError>
where
    F: FnMut(&[u8; 32]) -> Option<Vec<u8>>,
{
    extract_and_verify_payload_with_codec_resolvers(
        record,
        raw_pieces_buf,
        raw_piece_bytes_downloaded,
        pieces_fetched,
        peer_used,
        rpk_dict,
        dict_resolver,
        |_| None,
    )
}

/// Same as [`extract_and_verify_payload_with_dict_resolver`], additionally accepting a Stage B
/// `neural_resolver` keyed by `RpfFrameHeader.dict_sha256` (`model_sha256`) to decode
/// `CompressionFlag::NeuralAns` solid frames in 1 BitTorrent piece with zero Piece 0 traffic!
#[allow(clippy::too_many_arguments)]
pub fn extract_and_verify_payload_with_codec_resolvers<F, N>(
    record: &ContainerOffsetRecord,
    raw_pieces_buf: &[u8],
    raw_piece_bytes_downloaded: u64,
    pieces_fetched: usize,
    peer_used: SocketAddr,
    rpk_dict: Option<&[u8]>,
    mut dict_resolver: F,
    mut neural_resolver: N,
) -> Result<WireSliceOutcome, WireSliceError>
where
    F: FnMut(&[u8; 32]) -> Option<Vec<u8>>,
    N: FnMut(&[u8; 32]) -> Option<Arc<RnlmModel>>,
{
    if record.uncompressed_length > container_index::MAX_SLICE_UNCOMPRESSED_BYTES {
        return Err(WireSliceError::Protocol {
            peer: peer_used,
            detail: format!(
                "uncompressed_length {} exceeds safety limit {}",
                record.uncompressed_length,
                container_index::MAX_SLICE_UNCOMPRESSED_BYTES
            ),
        });
    }
    let slice_start = usize::try_from(record.intra_piece_offset).map_err(|_| {
        WireSliceError::Protocol {
            peer: peer_used,
            detail: "intra_piece_offset exceeds usize".into(),
        }
    })?;
    let stored = if container_index::is_deferred_lfh_zip_record(record) {
        container_index::resolve_lfh_payload_slice(raw_pieces_buf, slice_start, record.byte_length)
            .map_err(|err| WireSliceError::Protocol {
                peer: peer_used,
                detail: format!("ZIP local file header resolution failed: {err}"),
            })?
    } else {
        let byte_len = usize::try_from(record.byte_length).map_err(|_| {
            WireSliceError::Protocol {
                peer: peer_used,
                detail: "byte_length exceeds usize".into(),
            }
        })?;
        let slice_end = slice_start
            .checked_add(byte_len)
            .ok_or_else(|| WireSliceError::Protocol {
                peer: peer_used,
                detail: "slice range overflow".into(),
            })?;
        if slice_end > raw_pieces_buf.len() {
            return Err(WireSliceError::Protocol {
                peer: peer_used,
                detail: format!(
                    "sliced range {slice_start}..{slice_end} exceeds downloaded piece bytes {}",
                    raw_pieces_buf.len()
                ),
            });
        }
        &raw_pieces_buf[slice_start..slice_end]
    };

    let extracted = if record.container_type == ContainerType::RaivoPack {
        let resolved_dict_owned: Option<Vec<u8>> =
            if rpk_dict.is_none() && record.compression_flag == CompressionFlag::ZstdDict {
                container_index::RpfFrameHeader::decode(stored)
                    .ok()
                    .filter(|hdr| hdr.dict_sha256 != [0u8; 32])
                    .and_then(|hdr| dict_resolver(&hdr.dict_sha256))
            } else {
                None
            };
        let resolved_neural: Option<Arc<RnlmModel>> =
            if record.compression_flag == CompressionFlag::NeuralAns {
                container_index::RpfFrameHeader::decode(stored)
                    .ok()
                    .filter(|hdr| hdr.dict_sha256 != [0u8; 32])
                    .and_then(|hdr| neural_resolver(&hdr.dict_sha256))
            } else {
                None
            };
        let effective_dict = rpk_dict.or(resolved_dict_owned.as_deref());
        corpus_pack::reconstruct_rbk_from_rpk_frame_with_codecs(
            stored,
            record.raw_compression_method,
            effective_dict,
            resolved_neural.as_deref(),
        )
        .map_err(|e| WireSliceError::Rpk(e.to_string()))?
    } else {
        match record.compression_flag {
            CompressionFlag::None => stored.to_vec(),
            CompressionFlag::ZipDeflate => {
                let limit = record.uncompressed_length.saturating_add(1);
                let init_cap = stored
                    .len()
                    .saturating_mul(4)
                    .min(record.uncompressed_length as usize)
                    .min(4 * 1024 * 1024);
                let mut dec = DeflateDecoder::new(stored).take(limit);
                let mut out = Vec::with_capacity(init_cap);
                dec.read_to_end(&mut out)
                    .map_err(|source| WireSliceError::Io {
                        peer: peer_used,
                        source,
                    })?;
                if out.len() as u64 > record.uncompressed_length {
                    return Err(WireSliceError::UncompressedLengthMismatch {
                        expected: record.uncompressed_length,
                        actual: out.len() as u64,
                    });
                }
                out
            }
            CompressionFlag::ZipZstd => {
                let limit = record.uncompressed_length.saturating_add(1);
                let init_cap = stored
                    .len()
                    .saturating_mul(4)
                    .min(record.uncompressed_length as usize)
                    .min(4 * 1024 * 1024);
                let mut dec = zstd::stream::Decoder::new(stored)
                    .map_err(|source| WireSliceError::Io {
                        peer: peer_used,
                        source,
                    })?
                    .take(limit);
                let mut out = Vec::with_capacity(init_cap);
                dec.read_to_end(&mut out)
                    .map_err(|source| WireSliceError::Io {
                        peer: peer_used,
                        source,
                    })?;
                if out.len() as u64 > record.uncompressed_length {
                    return Err(WireSliceError::UncompressedLengthMismatch {
                        expected: record.uncompressed_length,
                        actual: out.len() as u64,
                    });
                }
                out
            }
            other => return Err(WireSliceError::UnsupportedCompression(other)),
        }
    };

    if extracted.len() as u64 != record.uncompressed_length {
        return Err(WireSliceError::UncompressedLengthMismatch {
            expected: record.uncompressed_length,
            actual: extracted.len() as u64,
        });
    }

    if let Some(expected_crc) = record.crc32 {
        let actual_crc = crc32fast::hash(&extracted);
        if actual_crc != expected_crc {
            return Err(WireSliceError::Crc32Mismatch {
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

    if let Some(ref exp) = record.file_sha256 {
        if !exp.eq_ignore_ascii_case(&sha256_hex) {
            return Err(WireSliceError::Sha256Mismatch {
                expected: exp.clone(),
                actual: sha256_hex,
            });
        }
    }
    if let Some(ref exp) = record.file_md5 {
        if !exp.eq_ignore_ascii_case(&md5_hex) {
            return Err(WireSliceError::Md5Mismatch {
                expected: exp.clone(),
                actual: md5_hex,
            });
        }
    }

    Ok(WireSliceOutcome {
        bytes: extracted,
        raw_piece_bytes_downloaded,
        pieces_fetched,
        peer_used,
        sha256_hex,
        md5_hex,
        bt2_merkle_root_hex: digests.bt2_merkle_root_hex(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn make_record(piece_bytes: &[u8]) -> ContainerOffsetRecord {
        let infohash = [0x42u8; 20];
        let piece_sha1: [u8; 20] = Sha1::digest(piece_bytes).into();
        let mut h = MultiHasher::new();
        h.update(piece_bytes);
        let d = h.finalize();
        ContainerOffsetRecord {
            file_sha256: Some(d.sha256_hex()),
            file_md5: Some(d.md5_hex()),
            bt2_merkle_root: None,
            v1_infohash: Some(hex::encode(infohash)),
            v2_infohash: None,
            torrent_name: "book-torrent".into(),
            torrent_file_index: 0,
            torrent_file_path: "book.bin".into(),
            inner_path: None,
            container_type: ContainerType::LooseFile,
            piece_length: 32_768,
            torrent_total_length: piece_bytes.len() as u64,
            start_piece: 0,
            end_piece: 0,
            piece_sha1_list: vec![piece_sha1],
            global_byte_offset: 0,
            container_byte_offset: 0,
            intra_piece_offset: 0,
            local_header_offset: None,
            byte_length: piece_bytes.len() as u64,
            uncompressed_length: piece_bytes.len() as u64,
            compression_flag: CompressionFlag::None,
            raw_compression_method: 0,
            crc32: Some(crc32fast::hash(piece_bytes)),
        }
    }

    fn peer_handshake(stream: &mut TcpStream, infohash: [u8; 20]) {
        let mut hs = [0u8; 68];
        stream.read_exact(&mut hs).unwrap();
        let mut reply = [0u8; 68];
        reply[0] = 19;
        reply[1..20].copy_from_slice(PROTOCOL_STR);
        reply[28..48].copy_from_slice(&infohash);
        reply[48..68].copy_from_slice(b"-MOCK00-PEER00000001");
        stream.write_all(&reply).unwrap();
        // Drain INTERESTED frame
        let _ = read_frame(stream, stream.peer_addr().unwrap());
    }

    #[test]
    fn empty_piece_block_13_byte_packet_is_rejected_immediately() {
        let peer: SocketAddr = "127.0.0.1:6881".parse().unwrap();
        let mut asm = PieceAssembly {
            piece_index: 0,
            piece_length: 32_768,
            expected_sha1: [0u8; 20],
            expected_len: Some(32_768),
            min_needed_len: 32_768,
            blocks: HashMap::new(),
            inflight_blocks: HashSet::new(),
            verified_bytes: None,
        };
        assert!(asm.insert_block(0, vec![], peer).is_err());
        assert!(asm.insert_block(1, vec![0u8; 16_384], peer).is_err());
        assert!(asm.insert_block(0, vec![0u8; 16_385], peer).is_err());
        assert!(asm.insert_block(0, vec![0u8; 512], peer).is_err());
        assert!(asm.insert_block(32_768, vec![0u8; 16_384], peer).is_err());

        // Now test the exact 13-byte MSG_PIECE packet ([len=9, id=7, piece=0, begin=0]) over loopback TCP.
        let payload = vec![0xABu8; 16_384];
        let rec = make_record(&payload);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            peer_handshake(&mut sock, [0x42u8; 20]);
            send_frame(&mut sock, MSG_UNCHOKE, &[], addr).unwrap();
            let _ = read_frame(&mut sock, addr); // REQUEST
            // 13-byte frame: len=9, id=MSG_PIECE(7), piece=0, begin=0, 0-byte block
            let mut empty_piece = [0u8; 13];
            empty_piece[..4].copy_from_slice(&9u32.to_be_bytes());
            empty_piece[4] = MSG_PIECE;
            sock.write_all(&empty_piece).unwrap();
        });

        let err = slice_record_from_peers(&rec, &[addr], Some(payload.len() as u64), Duration::from_secs(2))
            .unwrap_err();
        server.join().unwrap();
        let msg = err.to_string();
        assert!(msg.contains("empty PIECE block"), "unexpected error: {msg}");
    }

    #[test]
    fn choke_then_unchoke_requeues_dropped_requests_and_completes_cleanly() {
        let mut payload = vec![0x5Au8; 32_768];
        payload[0] = 0x11;
        payload[16_384] = 0x22;
        let rec = make_record(&payload);
        let data = payload.clone();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            peer_handshake(&mut sock, [0x42u8; 20]);
            send_frame(&mut sock, MSG_UNCHOKE, &[], addr).unwrap();
            // Client pipelines both 16 KiB requests; drop them by sending CHOKE!
            let _req1 = read_frame(&mut sock, addr).unwrap();
            let _req2 = read_frame(&mut sock, addr).unwrap();
            send_frame(&mut sock, MSG_CHOKE, &[], addr).unwrap();
            // Unchoke again: client MUST re-request both blocks from 0 and 16384.
            send_frame(&mut sock, MSG_UNCHOKE, &[], addr).unwrap();
            for _ in 0..2 {
                let (msg_id, req) = read_frame(&mut sock, addr).unwrap().unwrap();
                assert_eq!(msg_id, MSG_REQUEST);
                let piece = u32::from_be_bytes([req[0], req[1], req[2], req[3]]);
                let begin = u32::from_be_bytes([req[4], req[5], req[6], req[7]]);
                let len = u32::from_be_bytes([req[8], req[9], req[10], req[11]]);
                let mut body = Vec::with_capacity(8 + len as usize);
                body.extend_from_slice(&piece.to_be_bytes());
                body.extend_from_slice(&begin.to_be_bytes());
                body.extend_from_slice(&data[begin as usize..(begin + len) as usize]);
                send_frame(&mut sock, MSG_PIECE, &body, addr).unwrap();
            }
        });

        let out = slice_record_from_peers(&rec, &[addr], Some(payload.len() as u64), Duration::from_secs(3))
            .unwrap();
        server.join().unwrap();
        assert_eq!(out.bytes, payload);
    }

    #[test]
    fn repeated_choke_aborts_without_stalling() {
        let payload = vec![0x77u8; 16_384];
        let rec = make_record(&payload);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            peer_handshake(&mut sock, [0x42u8; 20]);
            for _ in 0..=MAX_CHOKES_PER_PEER {
                let _ = send_frame(&mut sock, MSG_CHOKE, &[], addr);
            }
        });

        let err = slice_record_from_peers(&rec, &[addr], Some(payload.len() as u64), Duration::from_secs(3))
            .unwrap_err();
        server.join().unwrap();
        assert!(err.to_string().contains("choked"), "unexpected error: {err}");
    }

    #[test]
    fn extract_and_verify_rejects_forged_len_and_compression_bombs() {
        use flate2::{write::DeflateEncoder, Compression};

        let peer: SocketAddr = "127.0.0.1:6881".parse().unwrap();
        let zeros = vec![0u8; 128 * 1024];
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&zeros).unwrap();
        let deflate_payload = enc.finish().unwrap();
        let zstd_payload = zstd::bulk::compress(&zeros, 3).unwrap();

        let make_rec = |data: &[u8], flag: CompressionFlag, uncomp: u64| {
            let mut r = make_record(data);
            r.compression_flag = flag;
            r.uncompressed_length = uncomp;
            r.crc32 = None;
            r.file_sha256 = None;
            r.file_md5 = None;
            r
        };

        let run = |r: &ContainerOffsetRecord, data: &[u8]| {
            extract_and_verify_payload_with_codec_resolvers(
                r,
                data,
                data.len() as u64,
                1,
                peer,
                None,
                |_| None,
                |_| None,
            )
            .unwrap_err()
        };

        assert!(matches!(
            run(&make_rec(&deflate_payload, CompressionFlag::ZipDeflate, u64::MAX), &deflate_payload),
            WireSliceError::Protocol { .. }
        ));
        assert!(matches!(
            run(&make_rec(&zstd_payload, CompressionFlag::ZipZstd, u64::MAX), &zstd_payload),
            WireSliceError::Protocol { .. }
        ));
        assert!(matches!(
            run(&make_rec(&deflate_payload, CompressionFlag::ZipDeflate, 1024), &deflate_payload),
            WireSliceError::UncompressedLengthMismatch { .. }
        ));
        assert!(matches!(
            run(&make_rec(&zstd_payload, CompressionFlag::ZipZstd, 1024), &zstd_payload),
            WireSliceError::UncompressedLengthMismatch { .. }
        ));
    }
}
