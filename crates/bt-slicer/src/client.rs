//! Two-tier Cold/Hot archive transport client (`HybridArchiveClient`).
//!
//! Resolution strategy for every book/paper request:
//! 1. **Local CAS Hit** (`FetchTier::LocalCache`): Instant zero-network return if
//!    already verified in [`CasStore`].
//! 2. **Hot Tier (`FetchTier::HotSwarmV2`)**: Attempt standalone `BEP 52` BitTorrent v2
//!    swarm download (with optional `BEP 19` institutional open-access HTTP WebSeeds).
//! 3. **Cold Tier Fallback + Automatic Promotion (`FetchTier::ColdSlicedAndPromoted`)**:
//!    - Prefer zero-metadata `BEP 3` wire slicing ([`crate::wire_slicer`]) using peer
//!      endpoints (skipping `.torrent` / `BEP 9` download entirely).
//!    - Fallback to `libtorrent-rasterbar` selective piece-range prioritization when
//!      `.torrent` bytes are provided.
//!    - Store verified bytes into [`CasStore`], compile a standalone `BEP 52` v2 `.torrent`,
//!      and immediately announce/seed it in the Hot Tier so future readers never touch
//!      the bulk v1 Cold Seeder.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archive_schema::{CompressionFlag, ContainerOffsetRecord, ContainerType};
use libtorrent_bridge::{
    create_torrent, priority, BridgeError, LibtorrentSession, SessionConfig,
};
use neural_codec::{NeuralCodecError, RnlmModel};
use sha1::{Digest as _, Sha1};
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::cas::{CasError, CasStore, HotSwarmEntry};
use crate::wire_slicer::{
    extract_and_verify_payload_with_codec_resolvers, fetch_rpk_dictionary_from_peers,
    slice_record_from_peers_with_codec_resolvers, WireSliceError,
};

static DL_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("libtorrent-rasterbar error: {0}")]
    Libtorrent(#[from] BridgeError),
    #[error("CAS storage error: {0}")]
    Cas(#[from] CasError),
    #[error("Stage B neural codec error: {0}")]
    NeuralCodec(#[from] NeuralCodecError),
    #[error("BEP 3 wire slice error: {0}")]
    WireSlice(#[from] WireSliceError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("no available transport source (hot swarm, cold peers, or cold torrent bytes)")]
    NoTransportSource,
    #[error("piece {piece_index} SHA-1 mismatch via libtorrent fallback: expected {expected}, got {actual}")]
    ColdPieceSha1Mismatch {
        piece_index: u32,
        expected: String,
        actual: String,
    },
    #[error("empty file cannot be promoted to a BitTorrent v2 swarm")]
    EmptyFilePromotion,
}

/// Which storage/network tier fulfilled a [`FetchRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchTier {
    LocalCache,
    HotSwarmV2,
    ColdSlicedAndPromoted,
}

/// Request describing a target book/paper and available Hot/Cold swarm hints.
#[derive(Debug, Clone)]
pub struct FetchRequest {
    /// Indexed legacy container offset record (required for Cold Tier fallback).
    pub record: ContainerOffsetRecord,
    /// Optional total flattened byte length of the legacy v1 torrent (improves short-tail handling).
    pub cold_total_stream_len: Option<u64>,
    /// Optional known Hot Tier standalone `BEP 52` v2 `.torrent` bytes.
    pub hot_v2_torrent: Option<Vec<u8>>,
    /// Optional direct Hot Tier peer endpoints (e.g. from local discovery or tests).
    pub hot_peers: Vec<SocketAddr>,
    /// Optional direct Cold Tier v1 peer endpoints (if empty and DHT is enabled, DHT is queried).
    pub cold_peers: Vec<SocketAddr>,
    /// Optional legacy v1 `.torrent` bytes for `libtorrent` selective piece-range fallback.
    pub cold_torrent_bytes: Option<Vec<u8>>,
    /// Optional pre-loaded `.rpk` `ZstdDictV1` dictionary bytes (skips Piece 0 fetch completely).
    pub rpk_dict: Option<Vec<u8>>,
    /// Optional SHA-1 of Piece 0 of the `.rpk` swarm so `bt-slicer` can auto-fetch & cache
    /// the shard's `ZstdDictV1` dictionary once per swarm when `rpk_dict` is not cached yet.
    pub rpk_piece0_sha1: Option<[u8; 20]>,
    /// Optional institutional open-access HTTP URLs attached as `BEP 19` WebSeeds on promoted v2 torrents.
    pub web_seeds: Vec<String>,
    /// Timeout for Hot Tier attempt before falling back to Cold Tier.
    pub hot_timeout: Duration,
    /// Timeout for Cold Tier piece-slicing attempt.
    pub cold_timeout: Duration,
    /// If true, automatically promote & seed fetched files in the Hot Tier.
    pub auto_promote: bool,
}

impl FetchRequest {
    pub fn from_record(record: ContainerOffsetRecord) -> Self {
        Self {
            record,
            cold_total_stream_len: None,
            hot_v2_torrent: None,
            hot_peers: Vec::new(),
            cold_peers: Vec::new(),
            cold_torrent_bytes: None,
            rpk_dict: None,
            rpk_piece0_sha1: None,
            web_seeds: Vec::new(),
            hot_timeout: Duration::from_secs(10),
            cold_timeout: Duration::from_secs(20),
            auto_promote: true,
        }
    }
}

/// Result of a verified fetch or Cold-to-Hot promotion.
#[derive(Debug, Clone)]
pub struct FetchOutcome {
    pub tier: FetchTier,
    pub saved_path: PathBuf,
    pub file_sha256: String,
    pub file_md5: String,
    pub bt2_merkle_root: Option<String>,
    pub byte_len: u64,
    pub raw_network_bytes_fetched: u64,
    pub promoted_v2_infohash: Option<String>,
    pub promoted_v2_torrent: Option<Vec<u8>>,
}

/// Unified native desktop/mobile archive transport engine backed by
/// `libtorrent-rasterbar` 2.0, [`CasStore`], and zero-metadata `BEP 3` wire slicing.
pub struct HybridArchiveClient {
    session: LibtorrentSession,
    cas: CasStore,
    /// Active Hot Tier seeding handles keyed by `bt2_merkle_root` hex.
    active_hot_handles: Mutex<HashMap<String, i64>>,
    /// In-memory cache of verified Stage B frozen integer `.rnlm` models keyed by `model_sha256` hex.
    loaded_neural_models: Mutex<HashMap<String, Arc<RnlmModel>>>,
    dht_enabled: bool,
}

impl HybridArchiveClient {
    /// Initializes a new [`HybridArchiveClient`] backed by `cas_root` and `session_cfg`.
    /// Automatically resumes seeding any previously promoted Hot Tier files found in `hot_catalog.jsonl`.
    pub fn new(cas_root: impl AsRef<Path>, session_cfg: &SessionConfig) -> Result<Self, ClientError> {
        let cas = CasStore::open(cas_root)?;
        let session = LibtorrentSession::new(session_cfg)?;
        let client = Self {
            session,
            cas,
            active_hot_handles: Mutex::new(HashMap::new()),
            loaded_neural_models: Mutex::new(HashMap::new()),
            dht_enabled: session_cfg.enable_dht,
        };
        client.resume_hot_swarms()?;
        Ok(client)
    }

    pub fn listen_port(&self) -> u16 {
        self.session.listen_port()
    }

    pub fn cas(&self) -> &CasStore {
        &self.cas
    }

    pub fn session(&self) -> &LibtorrentSession {
        &self.session
    }

    pub fn active_hot_swarm_count(&self) -> usize {
        self.active_hot_handles.lock().unwrap().len()
    }

    /// Resumes seeding every standalone BitTorrent v2 swarm persisted in `hot_catalog.jsonl`.
    pub fn resume_hot_swarms(&self) -> Result<usize, ClientError> {
        let entries = self.cas.list_hot_entries()?;
        let mut resumed = 0usize;
        for entry in entries {
            if !entry.torrent_path.is_file() || !entry.payload_path.is_file() {
                continue;
            }
            let mut guard = self.active_hot_handles.lock().unwrap();
            if guard.contains_key(&entry.bt2_merkle_root) {
                continue;
            }
            let tbytes = fs::read(&entry.torrent_path)?;
            let parent = entry
                .payload_path
                .parent()
                .unwrap_or_else(|| self.cas.root());
            let hid = self
                .session
                .add_torrent_bytes(&tbytes, parent, true, false, false)?;
            guard.insert(entry.bt2_merkle_root, hid);
            resumed += 1;
        }
        Ok(resumed)
    }

    /// Verifies (`SHA-256` + `expected_len`) and globally caches a Stage A pinned codec artifact
    /// (e.g. `raivo-dict-en-prose-v1`) in [`CasStore`] so every `.rpk` swarm referencing its
    /// `dict_sha256` can be wire-sliced in 1 piece with zero Piece 0 traffic.
    pub fn install_verified_codec_artifact(
        &self,
        expected_sha256: &str,
        expected_len: u64,
        bytes: &[u8],
    ) -> Result<PathBuf, ClientError> {
        Ok(self
            .cas
            .put_verified_codec_artifact(expected_sha256, expected_len, bytes)?)
    }

    /// Ensures a pinned Stage A codec artifact (`RootManifestPayload.codec_artifacts` entry) is
    /// verified and cached locally in [`CasStore`].
    ///
    /// - Fast path: if already verified on disk under `<cas>/dicts/sha256/<sha256>.zdict`, returns
    ///   immediately with `FetchTier::LocalCache` and `0` network bytes.
    /// - Cold fetch: downloads once over BitTorrent v2 (`torrent_bytes`, `peers`, and `BEP 19`
    ///   `web_seeds`), verifies `SHA-256 == expected_sha256` and `byte_len == expected_len`, and
    ///   atomically caches it for all future `.rpk` shards.
    pub fn fetch_and_cache_codec_artifact(
        &self,
        expected_sha256: &str,
        expected_len: u64,
        torrent_bytes: Option<&[u8]>,
        peers: &[SocketAddr],
        web_seeds: &[String],
        timeout: Duration,
    ) -> Result<(PathBuf, FetchTier, u64), ClientError> {
        if let Some(cached) = self.cas.get_rpk_dict_by_sha256(expected_sha256)? {
            if cached.len() as u64 == expected_len {
                let path = self.cas.rpk_dict_sha256_path(expected_sha256)?;
                return Ok((path, FetchTier::LocalCache, 0));
            }
        }

        let Some(tbytes) = torrent_bytes else {
            return Err(ClientError::NoTransportSource);
        };

        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .cas
            .root()
            .join("tmp")
            .join(format!("codec_dl_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&stage_dir)?;

        let hid = self
            .session
            .add_torrent_bytes(tbytes, &stage_dir, false, false, false)?;

        for url in web_seeds {
            let _ = self.session.add_url_seed(hid, url);
        }
        for peer in peers {
            let _ = self
                .session
                .connect_peer(hid, &peer.ip().to_string(), peer.port());
        }

        let wait_res = self.session.wait_for_seeding(hid, timeout);
        let download_res = match wait_res {
            Ok(st) => {
                let target_file = stage_dir.join(&st.name);
                let bytes = fs::read(&target_file)?;
                let downloaded = st.total_payload_download.max(bytes.len() as u64);
                Ok((bytes, downloaded))
            }
            Err(err) => Err(ClientError::Libtorrent(err)),
        };

        let _ = self.session.remove_torrent(hid, true);
        let _ = fs::remove_dir_all(&stage_dir);

        let (bytes, downloaded) = download_res?;
        let saved_path =
            self.cas
                .put_verified_codec_artifact(expected_sha256, expected_len, &bytes)?;
        info!(
            codec_sha256 = %expected_sha256,
            bytes = expected_len,
            raw_downloaded = downloaded,
            "verified and cached pinned Stage A codec artifact in CAS"
        );
        Ok((saved_path, FetchTier::HotSwarmV2, downloaded))
    }

    /// Verifies (`SHA-256`, `expected_len`, and `RNLM1` binary structure), caches on disk under
    /// `<cas>/models/sha256/`, and loads a Stage B frozen integer `.rnlm` neural model into memory.
    pub fn install_verified_neural_model(
        &self,
        expected_sha256: &str,
        expected_len: u64,
        bytes: &[u8],
    ) -> Result<PathBuf, ClientError> {
        let model = Arc::new(RnlmModel::from_verified_bytes(expected_sha256, bytes)?);
        let saved_path =
            self.cas
                .put_verified_neural_model(expected_sha256, expected_len, bytes)?;
        self.loaded_neural_models
            .lock()
            .unwrap()
            .insert(model.sha256_hex.clone(), model);
        Ok(saved_path)
    }

    /// Ensures a pinned Stage B neural model (`RootManifestPayload.codec_artifacts` entry with
    /// `codec = neural_ans`) is downloaded ONCE via `BEP 52` BitTorrent v2 + WebSeeds, verified
    /// by `SHA-256` + `byte_len` + `RNLM1` schema, cached on disk, and pre-loaded in memory!
    pub fn fetch_and_cache_neural_model(
        &self,
        expected_sha256: &str,
        expected_len: u64,
        torrent_bytes: Option<&[u8]>,
        peers: &[SocketAddr],
        web_seeds: &[String],
        timeout: Duration,
    ) -> Result<(PathBuf, FetchTier, u64), ClientError> {
        let norm = expected_sha256.to_ascii_lowercase();
        if let Some(cached_bytes) = self.cas.get_neural_model_by_sha256(&norm)? {
            if cached_bytes.len() as u64 == expected_len {
                let path = self.cas.neural_model_sha256_path(&norm)?;
                let mut guard = self.loaded_neural_models.lock().unwrap();
                if let std::collections::hash_map::Entry::Vacant(e) = guard.entry(norm.clone()) {
                    let model = Arc::new(RnlmModel::from_verified_bytes(&norm, &cached_bytes)?);
                    e.insert(model);
                }
                return Ok((path, FetchTier::LocalCache, 0));
            }
        }

        let Some(tbytes) = torrent_bytes else {
            return Err(ClientError::NoTransportSource);
        };

        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .cas
            .root()
            .join("tmp")
            .join(format!("neural_dl_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&stage_dir)?;

        let hid = self
            .session
            .add_torrent_bytes(tbytes, &stage_dir, false, false, false)?;

        for url in web_seeds {
            let _ = self.session.add_url_seed(hid, url);
        }
        for peer in peers {
            let _ = self
                .session
                .connect_peer(hid, &peer.ip().to_string(), peer.port());
        }

        let wait_res = self.session.wait_for_seeding(hid, timeout);
        let download_res = match wait_res {
            Ok(st) => {
                let target_file = stage_dir.join(&st.name);
                let bytes = fs::read(&target_file)?;
                let downloaded = st.total_payload_download.max(bytes.len() as u64);
                Ok((bytes, downloaded))
            }
            Err(err) => Err(ClientError::Libtorrent(err)),
        };

        let _ = self.session.remove_torrent(hid, true);
        let _ = fs::remove_dir_all(&stage_dir);

        let (bytes, downloaded) = download_res?;
        let saved_path = self.install_verified_neural_model(&norm, expected_len, &bytes)?;
        info!(
            model_sha256 = %norm,
            bytes = expected_len,
            raw_downloaded = downloaded,
            "verified and cached pinned Stage B neural model (.rnlm) in CAS"
        );
        Ok((saved_path, FetchTier::HotSwarmV2, downloaded))
    }

    /// Resolves a verified Stage B `.rnlm` model by raw 32-byte `model_sha256`, checking the
    /// in-memory `Arc<RnlmModel>` cache first and falling back to `<cas>/models/sha256/`.
    fn resolve_cached_neural_model(&self, model_sha256: &[u8; 32]) -> Option<Arc<RnlmModel>> {
        let sha_hex = hex::encode(model_sha256);
        if let Some(m) = self.loaded_neural_models.lock().unwrap().get(&sha_hex) {
            return Some(Arc::clone(m));
        }
        let bytes = self.cas.get_neural_model_by_sha256(&sha_hex).ok()??;
        let model = Arc::new(RnlmModel::from_verified_bytes(&sha_hex, &bytes).ok()?);
        self.loaded_neural_models
            .lock()
            .unwrap()
            .insert(sha_hex, Arc::clone(&model));
        Some(model)
    }

    /// Fetches a verified book/paper via Local CAS -> Hot Tier v2 -> Cold Tier slice,
    /// promoting newly extracted files into the Hot Tier standalone BitTorrent v2 swarm.
    pub fn fetch_or_promote(&self, req: &FetchRequest) -> Result<FetchOutcome, ClientError> {
        // 1. Local Content-Addressed Store fast path.
        if let Some(ref sha256) = req.record.file_sha256 {
            if let Some(existing_path) = self.cas.get_by_sha256(sha256)? {
                let bytes = fs::read(&existing_path)?;
                let stored = self.cas.put_bytes(
                    &bytes,
                    req.record.file_sha256.as_deref(),
                    req.record.file_md5.as_deref(),
                )?;
                let existing_v2 = stored
                    .bt2_merkle_root
                    .as_deref()
                    .and_then(|r| self.cas.get_v2_torrent(r).ok().flatten());
                return Ok(FetchOutcome {
                    tier: FetchTier::LocalCache,
                    saved_path: stored.path,
                    file_sha256: stored.file_sha256,
                    file_md5: stored.file_md5,
                    bt2_merkle_root: stored.bt2_merkle_root,
                    byte_len: stored.byte_len,
                    raw_network_bytes_fetched: 0,
                    promoted_v2_infohash: None,
                    promoted_v2_torrent: existing_v2,
                });
            }
        }

        // 2. Hot Tier: standalone BEP 52 BitTorrent v2 swarm (plus any BEP 19 WebSeeds).
        if let Some(ref hot_tbytes) = req.hot_v2_torrent {
            match self.fetch_from_hot_v2_swarm(hot_tbytes, req) {
                Ok((bytes, raw_downloaded)) => {
                    let stored = self.cas.put_bytes(
                        &bytes,
                        req.record.file_sha256.as_deref(),
                        req.record.file_md5.as_deref(),
                    )?;
                    let (v2_ih, v2_bytes) = if req.auto_promote {
                        let (ih, tb) = self.promote_stored_file(&stored, &req.web_seeds)?;
                        (Some(ih), Some(tb))
                    } else {
                        (None, None)
                    };
                    return Ok(FetchOutcome {
                        tier: FetchTier::HotSwarmV2,
                        saved_path: stored.path,
                        file_sha256: stored.file_sha256,
                        file_md5: stored.file_md5,
                        bt2_merkle_root: stored.bt2_merkle_root,
                        byte_len: stored.byte_len,
                        raw_network_bytes_fetched: raw_downloaded,
                        promoted_v2_infohash: v2_ih,
                        promoted_v2_torrent: v2_bytes,
                    });
                }
                Err(err) => {
                    warn!(error = %err, "Hot Tier BitTorrent v2 fetch missed; falling back to Cold Tier");
                }
            }
        }

        // 3. Cold Tier: Surgical piece-range extraction from legacy v1 container swarm.
        let (extracted_bytes, raw_bytes_fetched) = self.fetch_from_cold_tier(req)?;

        // 4. Verify, write atomically into CAS, and promote to Hot Tier standalone v2 swarm.
        let stored = self.cas.put_bytes(
            &extracted_bytes,
            req.record.file_sha256.as_deref(),
            req.record.file_md5.as_deref(),
        )?;

        let (promoted_v2_infohash, promoted_v2_torrent) = if req.auto_promote {
            let (ih, tb) = self.promote_stored_file(&stored, &req.web_seeds)?;
            info!(
                sha256 = %stored.file_sha256,
                v2_infohash = %ih,
                bytes = stored.byte_len,
                "promoted cold-sliced file into Hot Tier BitTorrent v2 swarm"
            );
            (Some(ih), Some(tb))
        } else {
            (None, None)
        };

        Ok(FetchOutcome {
            tier: FetchTier::ColdSlicedAndPromoted,
            saved_path: stored.path,
            file_sha256: stored.file_sha256,
            file_md5: stored.file_md5,
            bt2_merkle_root: stored.bt2_merkle_root,
            byte_len: stored.byte_len,
            raw_network_bytes_fetched: raw_bytes_fetched,
            promoted_v2_infohash,
            promoted_v2_torrent,
        })
    }

    fn fetch_from_hot_v2_swarm(
        &self,
        hot_v2_torrent: &[u8],
        req: &FetchRequest,
    ) -> Result<(Vec<u8>, u64), ClientError> {
        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .cas
            .root()
            .join("tmp")
            .join(format!("hot_dl_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&stage_dir)?;

        let hid = self
            .session
            .add_torrent_bytes(hot_v2_torrent, &stage_dir, false, false, false)?;

        for url in &req.web_seeds {
            let _ = self.session.add_url_seed(hid, url);
        }
        for peer in &req.hot_peers {
            let _ = self
                .session
                .connect_peer(hid, &peer.ip().to_string(), peer.port());
        }

        let wait_res = self.session.wait_for_seeding(hid, req.hot_timeout);
        let status_after = self.session.status(hid);

        let result = match (wait_res, status_after) {
            (Ok(st), _) => {
                let target_file = stage_dir.join(&st.name);
                let bytes = fs::read(&target_file)?;
                let downloaded = st.total_payload_download.max(bytes.len() as u64);
                Ok((bytes, downloaded))
            }
            (Err(err), _) => Err(ClientError::Libtorrent(err)),
        };

        let _ = self.session.remove_torrent(hid, true);
        let _ = fs::remove_dir_all(&stage_dir);
        result
    }

    fn fetch_from_cold_tier(&self, req: &FetchRequest) -> Result<(Vec<u8>, u64), ClientError> {
        // 3a. Resolve Cold Tier peers (explicit list + optional Mainline DHT lookup).
        let mut peers = req.cold_peers.clone();
        if peers.is_empty() && self.dht_enabled {
            if let Some(ref v1_ih) = req.record.v1_infohash {
                if let Ok(found) = self
                    .session
                    .dht_get_peers_blocking(v1_ih, req.cold_timeout.min(Duration::from_secs(5)))
                {
                    for s in found {
                        if let Ok(addr) = s.parse::<SocketAddr>() {
                            peers.push(addr);
                        }
                    }
                }
            }
        }

        // Resolve optional `.rpk` ZstdDictV1 dictionary (caller-provided -> CasStore swarm cache -> Piece 0 one-time fetch).
        let mut dict_bytes_fetched = 0u64;
        let resolved_rpk_dict: Option<Vec<u8>> = if req.record.container_type
            == ContainerType::RaivoPack
            && req.record.compression_flag == CompressionFlag::ZstdDict
        {
            if let Some(ref provided) = req.rpk_dict {
                let _ = self
                    .cas
                    .put_rpk_dict(provided, req.record.v1_infohash.as_deref());
                Some(provided.clone())
            } else if let Some(cached) = req
                .record
                .v1_infohash
                .as_deref()
                .and_then(|ih| self.cas.get_rpk_dict_for_swarm(ih).ok().flatten())
            {
                Some(cached)
            } else if let (Some(p0_sha1), false) = (req.rpk_piece0_sha1, peers.is_empty()) {
                match fetch_rpk_dictionary_from_peers(
                    &req.record,
                    p0_sha1,
                    &peers,
                    req.cold_total_stream_len,
                    req.cold_timeout,
                ) {
                    Ok((Some((_, dict)), fetched)) => {
                        dict_bytes_fetched = fetched;
                        let _ = self
                            .cas
                            .put_rpk_dict(&dict, req.record.v1_infohash.as_deref());
                        Some(dict)
                    }
                    Ok((None, fetched)) => {
                        dict_bytes_fetched = fetched;
                        None
                    }
                    Err(err) => {
                        warn!(error = %err, "failed fetching .rpk Piece 0 dictionary over BEP 3");
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let cas_dict_resolver = |dict_sha256: &[u8; 32]| -> Option<Vec<u8>> {
            let sha_hex = hex::encode(dict_sha256);
            self.cas.get_rpk_dict_by_sha256(&sha_hex).ok().flatten()
        };
        let cas_neural_resolver = |model_sha256: &[u8; 32]| -> Option<Arc<RnlmModel>> {
            self.resolve_cached_neural_model(model_sha256)
        };

        // Prefer zero-metadata BEP 3 wire slicer whenever peer addresses are known.
        if !peers.is_empty() {
            match slice_record_from_peers_with_codec_resolvers(
                &req.record,
                &peers,
                req.cold_total_stream_len,
                resolved_rpk_dict.as_deref(),
                cas_dict_resolver,
                cas_neural_resolver,
                req.cold_timeout,
            ) {
                Ok(outcome) => {
                    debug!(
                        peer = %outcome.peer_used,
                        raw_bytes = outcome.raw_piece_bytes_downloaded + dict_bytes_fetched,
                        extracted = outcome.bytes.len(),
                        "fetched Cold Tier file via zero-metadata BEP 3 wire slicer"
                    );
                    return Ok((
                        outcome.bytes,
                        outcome.raw_piece_bytes_downloaded + dict_bytes_fetched,
                    ));
                }
                Err(err) => {
                    if req.cold_torrent_bytes.is_none() {
                        return Err(ClientError::WireSlice(err));
                    }
                    warn!(
                        error = %err,
                        "BEP 3 wire slice failed; falling back to libtorrent selective piece download"
                    );
                }
            }
        }

        // 3b. Fallback: libtorrent-rasterbar selective piece-range prioritization.
        let Some(ref cold_tbytes) = req.cold_torrent_bytes else {
            return Err(ClientError::NoTransportSource);
        };

        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .cas
            .root()
            .join("tmp")
            .join(format!("cold_dl_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&stage_dir)?;

        let hid = self
            .session
            .add_torrent_bytes(cold_tbytes, &stage_dir, false, true, false)?;

        let fetch_res = (|| -> Result<(Vec<u8>, u64), ClientError> {
            self.session.prioritize_piece_range(
                hid,
                req.record.start_piece,
                req.record.end_piece,
                priority::TOP,
            )?;
            for peer in &peers {
                let _ = self
                    .session
                    .connect_peer(hid, &peer.ip().to_string(), peer.port());
            }

            self.session.wait_for_piece_range(
                hid,
                req.record.start_piece,
                req.record.end_piece,
                req.cold_timeout,
            )?;

            let mut combined = Vec::new();
            for (idx, piece_idx) in (req.record.start_piece..=req.record.end_piece).enumerate() {
                let piece_bytes =
                    self.session
                        .read_piece_blocking(hid, piece_idx, Duration::from_secs(5))?;
                if let Some(expected_sha1) = req.record.piece_sha1_list.get(idx) {
                    let actual: [u8; 20] = Sha1::digest(&piece_bytes).into();
                    if actual != *expected_sha1 {
                        return Err(ClientError::ColdPieceSha1Mismatch {
                            piece_index: piece_idx,
                            expected: hex::encode(expected_sha1),
                            actual: hex::encode(actual),
                        });
                    }
                }
                combined.extend_from_slice(&piece_bytes);
            }

            let pieces_count = (req.record.end_piece - req.record.start_piece + 1) as usize;
            let dummy_peer: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let base_downloaded = combined.len() as u64;

            // Fast path: resolve external pinned Stage A dict OR Stage B neural model directly
            // from CasStore by `RpfFrameHeader.dict_sha256` with ZERO Piece 0 network traffic!
            match extract_and_verify_payload_with_codec_resolvers(
                &req.record,
                &combined,
                base_downloaded,
                pieces_count,
                dummy_peer,
                resolved_rpk_dict.as_deref(),
                cas_dict_resolver,
                cas_neural_resolver,
            ) {
                Ok(outcome) => Ok((outcome.bytes, base_downloaded)),
                Err(first_err) => {
                    // Lazy inline Piece 0 fallback only if it's an inline-dict `.rpk` missing from CAS
                    let can_try_piece0 = req.record.container_type == ContainerType::RaivoPack
                        && req.record.compression_flag == CompressionFlag::ZstdDict
                        && resolved_rpk_dict.is_none()
                        && req.record.start_piece > 0;
                    if !can_try_piece0 {
                        return Err(ClientError::WireSlice(first_err));
                    }
                    self.session
                        .prioritize_piece_range(hid, 0, 0, priority::TOP)?;
                    self.session
                        .wait_for_piece_range(hid, 0, 0, req.cold_timeout)?;
                    let p0 = self
                        .session
                        .read_piece_blocking(hid, 0, Duration::from_secs(5))?;
                    let extra_dict_bytes = p0.len() as u64;
                    let fallback_dict =
                        if let Ok(Some((_, dict))) = container_index::parse_rpk_dictionary_from_piece0(&p0) {
                            let _ = self
                                .cas
                                .put_rpk_dict(&dict, req.record.v1_infohash.as_deref());
                            Some(dict)
                        } else {
                            None
                        };
                    let raw_downloaded = base_downloaded + extra_dict_bytes;
                    let outcome = extract_and_verify_payload_with_codec_resolvers(
                        &req.record,
                        &combined,
                        raw_downloaded,
                        pieces_count,
                        dummy_peer,
                        fallback_dict.as_deref(),
                        cas_dict_resolver,
                        cas_neural_resolver,
                    )?;
                    Ok((outcome.bytes, raw_downloaded))
                }
            }
        })();

        let _ = self.session.remove_torrent(hid, true);
        let _ = fs::remove_dir_all(&stage_dir);
        fetch_res
    }

    /// Generates a standalone `BEP 52` BitTorrent v2 `.torrent` for a CAS file,
    /// persists it, and starts seeding it immediately in `self.session`.
    pub fn promote_stored_file(
        &self,
        stored: &crate::cas::StoredFile,
        web_seeds: &[String],
    ) -> Result<(String, Vec<u8>), ClientError> {
        let bt2_root = stored
            .bt2_merkle_root
            .clone()
            .ok_or(ClientError::EmptyFilePromotion)?;

        // Pick a clean power-of-two piece size appropriate for single-file ebooks/papers.
        let piece_size: i32 = if stored.byte_len <= 1024 * 1024 {
            16_384
        } else if stored.byte_len <= 16 * 1024 * 1024 {
            65_536
        } else {
            262_144
        };

        let created = create_torrent(
            &stored.path,
            piece_size,
            true, // pure BEP 52 v2 standalone file swarm
            web_seeds.to_vec(),
            format!("sha256:{}", stored.file_sha256),
        )?;

        let torrent_path = self.cas.put_v2_torrent(&bt2_root, &created.torrent_bytes)?;
        let parent_dir = stored.path.parent().unwrap_or_else(|| self.cas.root());

        {
            let mut guard = self.active_hot_handles.lock().unwrap();
            if let std::collections::hash_map::Entry::Vacant(e) = guard.entry(bt2_root.clone()) {
                let hid = self.session.add_torrent_bytes(
                    &created.torrent_bytes,
                    parent_dir,
                    true,
                    false,
                    false,
                )?;
                self.session
                    .wait_for_seeding(hid, Duration::from_secs(10))?;
                e.insert(hid);

                self.cas.record_hot_entry(&HotSwarmEntry {
                    file_sha256: stored.file_sha256.clone(),
                    file_md5: stored.file_md5.clone(),
                    bt2_merkle_root: bt2_root,
                    v2_infohash: created.v2_infohash.clone(),
                    byte_len: stored.byte_len,
                    torrent_path,
                    payload_path: stored.path.clone(),
                })?;
            }
        }

        Ok((created.v2_infohash, created.torrent_bytes))
    }
}
