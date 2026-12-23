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

use std::collections::{HashMap, HashSet};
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
    #[error("failed fetching pinned codec artifact '{artifact_sha256}': {reason}")]
    CodecFetchFailed {
        artifact_sha256: String,
        reason: String,
    },
    #[error("privacy transport policy blocked network operation: {0}")]
    PrivacyTransportBlocked(String),
}

/// Optional HTTP(S)/Tor mirror transport supplied by higher layers (such as `reader-core`)
/// so `bt-slicer` can auto-fetch missing pinned codec artifacts over verified mirrors while
/// strictly honoring the application's privacy transport policy (Tor SOCKS5h / fail-closed I2P).
pub trait CodecHttpFetcher: Send + Sync + std::fmt::Debug {
    fn fetch_url(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String>;
}

/// Signed codec artifact source hint (derived from `RootManifestPayload.codec_artifacts`)
/// allowing [`HybridArchiveClient`] to auto-fetch, SHA-256-verify, and cache a missing
/// Stage A (`.zdict`) or Stage B (`.rnlm`) codec on demand mid-slice.
#[derive(Debug, Clone)]
pub struct PinnedCodecHint {
    pub codec_id: String,
    /// `false` for Stage A (`ZstdDict`), `true` for Stage B (`NeuralAns`).
    pub is_neural: bool,
    /// Lowercase 64-hex SHA-256 digest matching `RpfFrameHeader.dict_sha256`.
    pub artifact_sha256: String,
    /// BitTorrent v2 infohash (`64-hex`, `btmh:1220...`, `urn:btmh:1220...`, or `magnet:?...`).
    pub bt2_infohash: String,
    /// Expected verified byte length (`0` disables exact-length check while keeping SHA-256 check).
    pub byte_len: u64,
    /// Optional HTTP(S)/Tor mirror URLs hosting the identical content-addressed artifact.
    pub mirror_urls: Vec<String>,
    /// Optional local BitTorrent v2 `.torrent` bytes for instant peer seeding/download without BEP 9.
    pub torrent_bytes: Option<Vec<u8>>,
    /// Optional direct peer endpoints seeding this codec swarm.
    pub peers: Vec<SocketAddr>,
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
    /// Optional signed Stage A / Stage B codec artifact pins (from subscribed curators'
    /// verified `RootManifestPayload.codec_artifacts`) used to auto-fetch missing codecs
    /// on demand mid-slice via BitTorrent v2 (`bt2_infohash`) or HTTP(S)/Tor mirrors.
    pub pinned_codecs: Vec<PinnedCodecHint>,
    /// Optional privacy-policy-aware HTTP(S)/Tor mirror fetcher for `pinned_codecs`.
    pub codec_http_fetcher: Option<Arc<dyn CodecHttpFetcher>>,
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
            pinned_codecs: Vec::new(),
            codec_http_fetcher: None,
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

    fn ensure_session_active(&self) -> Result<(), ClientError> {
        if self.session.is_paused() {
            return Err(ClientError::PrivacyTransportBlocked(
                "libtorrent session is paused by privacy kill-switch".into(),
            ));
        }
        Ok(())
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
        self.ensure_session_active()?;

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
        let mut guard = StageCleanupGuard::new(&self.session, Some(stage_dir.clone()), true);

        let hid = self
            .session
            .add_torrent_bytes(tbytes, &stage_dir, false, false, false)?;
        guard.set_handle(hid);

        if !self.session.is_i2p_only() {
            for url in web_seeds {
                let _ = self.session.add_url_seed(hid, url);
            }
            for peer in peers {
                let _ = self
                    .session
                    .connect_peer(hid, &peer.ip().to_string(), peer.port());
            }
        }

        let st = self.session.wait_for_seeding(hid, timeout)?;
        let target_file = find_downloaded_artifact_file(&stage_dir, &st.name)?;
        let bytes = fs::read(&target_file)?;
        let downloaded = st.total_payload_download.max(bytes.len() as u64);
        drop(guard);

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
        self.ensure_session_active()?;

        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .cas
            .root()
            .join("tmp")
            .join(format!("neural_dl_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&stage_dir)?;
        let mut guard = StageCleanupGuard::new(&self.session, Some(stage_dir.clone()), true);

        let hid = self
            .session
            .add_torrent_bytes(tbytes, &stage_dir, false, false, false)?;
        guard.set_handle(hid);

        if !self.session.is_i2p_only() {
            for url in web_seeds {
                let _ = self.session.add_url_seed(hid, url);
            }
            for peer in peers {
                let _ = self
                    .session
                    .connect_peer(hid, &peer.ip().to_string(), peer.port());
            }
        }

        let st = self.session.wait_for_seeding(hid, timeout)?;
        let target_file = find_downloaded_artifact_file(&stage_dir, &st.name)?;
        let bytes = fs::read(&target_file)?;
        let downloaded = st.total_payload_download.max(bytes.len() as u64);
        drop(guard);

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

    /// Ensures a signed [`PinnedCodecHint`] (Stage A `.zdict` or Stage B `.rnlm`) is verified
    /// and cached in [`CasStore`], resolving on demand across:
    /// 1. Local [`CasStore`] hit (`FetchTier::LocalCache`, `0` network bytes).
    /// 2. **BitTorrent v2 P2P** via `hint.torrent_bytes` OR `hint.bt2_infohash` magnet URI
    ///    (`magnet:?xt=urn:btmh:1220<64-hex>`) using `hint.peers` + `extra_peers` + DHT.
    /// 3. **Verified HTTP(S) / Tor Mirrors** across `hint.mirror_urls` via `http_fetcher`.
    ///
    /// Strictly verifies `SHA-256 == hint.artifact_sha256`, `byte_len` (when non-zero), and
    /// `RNLM1` header/weights (for Stage B neural models) before persisting atomically.
    pub fn fetch_and_cache_pinned_codec(
        &self,
        hint: &PinnedCodecHint,
        extra_peers: &[SocketAddr],
        http_fetcher: Option<&dyn CodecHttpFetcher>,
        timeout: Duration,
    ) -> Result<(PathBuf, FetchTier, u64), ClientError> {
        let norm_sha = hint.artifact_sha256.trim().to_ascii_lowercase();
        if norm_sha.len() != 64 || !norm_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ClientError::CodecFetchFailed {
                artifact_sha256: hint.artifact_sha256.clone(),
                reason: "artifact_sha256 must be a 64-character lowercase hex digest".into(),
            });
        }

        // 1. Local CAS fast path.
        if hint.is_neural {
            if let Some(cached) = self.cas.get_neural_model_by_sha256(&norm_sha)? {
                if hint.byte_len == 0 || cached.len() as u64 == hint.byte_len {
                    let path = self.cas.neural_model_sha256_path(&norm_sha)?;
                    let mut guard = self.loaded_neural_models.lock().unwrap();
                    if let std::collections::hash_map::Entry::Vacant(e) = guard.entry(norm_sha) {
                        let model = Arc::new(RnlmModel::from_verified_bytes(&hint.artifact_sha256, &cached)?);
                        e.insert(model);
                    }
                    return Ok((path, FetchTier::LocalCache, 0));
                }
            }
        } else if let Some(cached) = self.cas.get_rpk_dict_by_sha256(&norm_sha)? {
            if hint.byte_len == 0 || cached.len() as u64 == hint.byte_len {
                let path = self.cas.rpk_dict_sha256_path(&norm_sha)?;
                return Ok((path, FetchTier::LocalCache, 0));
            }
        }
        self.ensure_session_active()?;

        let mut errors: Vec<String> = Vec::new();

        // 2. BitTorrent v2 P2P attempt (.torrent bytes OR bare bt2_infohash magnet URI).
        let mut combined_peers: Vec<SocketAddr> = Vec::new();
        for p in hint.peers.iter().chain(extra_peers.iter()) {
            if !combined_peers.contains(p) {
                combined_peers.push(*p);
            }
        }

        let can_try_bt2 = hint.torrent_bytes.is_some()
            || (!hint.bt2_infohash.trim().is_empty()
                && (!combined_peers.is_empty() || self.dht_enabled));

        if can_try_bt2 {
            let has_http_fallback = http_fetcher.is_some() && !hint.mirror_urls.is_empty();
            let p2p_timeout = if has_http_fallback {
                timeout.min(Duration::from_secs(12))
            } else {
                timeout
            };
            let tag = if hint.is_neural { "neural_pin" } else { "dict_pin" };
            match self.download_single_file_from_bt2(
                hint.torrent_bytes.as_deref(),
                &hint.bt2_infohash,
                &combined_peers,
                &[],
                p2p_timeout,
                tag,
            ) {
                Ok((bytes, downloaded)) => {
                    match self.verify_and_store_codec(&norm_sha, hint.byte_len, hint.is_neural, &bytes) {
                        Ok(saved_path) => {
                            info!(
                                codec_id = %hint.codec_id,
                                artifact_sha256 = %norm_sha,
                                is_neural = hint.is_neural,
                                raw_downloaded = downloaded,
                                "auto-fetched and verified pinned codec artifact over BitTorrent v2"
                            );
                            return Ok((saved_path, FetchTier::HotSwarmV2, downloaded));
                        }
                        Err(err) => {
                            warn!(
                                codec_id = %hint.codec_id,
                                artifact_sha256 = %norm_sha,
                                error = %err,
                                "rejected tampered BitTorrent v2 pinned codec payload; trying mirrors"
                            );
                            errors.push(format!("bt2-verify: {err}"));
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        codec_id = %hint.codec_id,
                        artifact_sha256 = %norm_sha,
                        error = %err,
                        "BitTorrent v2 pinned codec fetch did not complete; trying mirrors"
                    );
                    errors.push(format!("bt2: {err}"));
                }
            }
        }

        // 3. Verified HTTP(S) / Tor mirror fallback via caller's privacy-aware CodecHttpFetcher.
        if let Some(fetcher) = http_fetcher {
            let max_bytes = if hint.byte_len > 0 {
                (hint.byte_len as usize)
                    .saturating_add(1024)
                    .min(512 * 1024 * 1024)
            } else {
                512 * 1024 * 1024
            };
            for url in &hint.mirror_urls {
                let trimmed = url.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match fetcher.fetch_url(trimmed, max_bytes) {
                    Ok(bytes) => {
                        match self.verify_and_store_codec(
                            &norm_sha,
                            hint.byte_len,
                            hint.is_neural,
                            &bytes,
                        ) {
                            Ok(saved_path) => {
                                let downloaded = bytes.len() as u64;
                                info!(
                                    codec_id = %hint.codec_id,
                                    artifact_sha256 = %norm_sha,
                                    is_neural = hint.is_neural,
                                    mirror = %trimmed,
                                    bytes = downloaded,
                                    "auto-fetched and verified pinned codec artifact from mirror"
                                );
                                return Ok((saved_path, FetchTier::HotSwarmV2, downloaded));
                            }
                            Err(err) => {
                                warn!(
                                    codec_id = %hint.codec_id,
                                    mirror = %trimmed,
                                    error = %err,
                                    "rejected tampered pinned codec artifact from mirror"
                                );
                                errors.push(format!("mirror({trimmed})-verify: {err}"));
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            codec_id = %hint.codec_id,
                            mirror = %trimmed,
                            error = %err,
                            "pinned codec HTTP mirror fetch failed"
                        );
                        errors.push(format!("mirror({trimmed}): {err}"));
                    }
                }
            }
        }

        Err(ClientError::CodecFetchFailed {
            artifact_sha256: norm_sha,
            reason: if errors.is_empty() {
                "no reachable BitTorrent v2 peer/DHT source or mirror URL available".into()
            } else {
                errors.join("; ")
            },
        })
    }

    fn verify_and_store_codec(
        &self,
        expected_sha256: &str,
        expected_len: u64,
        is_neural: bool,
        bytes: &[u8],
    ) -> Result<PathBuf, ClientError> {
        let len_to_verify = if expected_len > 0 {
            expected_len
        } else {
            bytes.len() as u64
        };
        if is_neural {
            self.install_verified_neural_model(expected_sha256, len_to_verify, bytes)
        } else {
            self.install_verified_codec_artifact(expected_sha256, len_to_verify, bytes)
        }
    }

    fn download_single_file_from_bt2(
        &self,
        torrent_bytes: Option<&[u8]>,
        bt2_infohash: &str,
        peers: &[SocketAddr],
        web_seeds: &[String],
        timeout: Duration,
        tag: &str,
    ) -> Result<(Vec<u8>, u64), ClientError> {
        self.ensure_session_active()?;
        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .cas
            .root()
            .join("tmp")
            .join(format!("{tag}_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&stage_dir)?;
        let mut guard = StageCleanupGuard::new(&self.session, Some(stage_dir.clone()), true);

        let hid = if let Some(tbytes) = torrent_bytes {
            self.session
                .add_torrent_bytes(tbytes, &stage_dir, false, false, false)?
        } else {
            let Some(magnet) = build_bt2_codec_magnet(bt2_infohash, web_seeds) else {
                return Err(ClientError::NoTransportSource);
            };
            self.session
                .add_magnet_uri(&magnet, &stage_dir, false, false)?
        };
        guard.set_handle(hid);

        if !self.session.is_i2p_only() {
            if torrent_bytes.is_some() {
                for url in web_seeds {
                    let _ = self.session.add_url_seed(hid, url);
                }
            }
            for peer in peers {
                let _ = self
                    .session
                    .connect_peer(hid, &peer.ip().to_string(), peer.port());
            }
        }

        let st = self.session.wait_for_seeding(hid, timeout)?;
        let target_file = find_downloaded_artifact_file(&stage_dir, &st.name)?;
        let bytes = fs::read(&target_file)?;
        let downloaded = st.total_payload_download.max(bytes.len() as u64);
        Ok((bytes, downloaded))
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
                Err(ClientError::PrivacyTransportBlocked(msg)) => {
                    return Err(ClientError::PrivacyTransportBlocked(msg));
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
        self.ensure_session_active()?;
        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .cas
            .root()
            .join("tmp")
            .join(format!("hot_dl_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&stage_dir)?;
        let mut guard = StageCleanupGuard::new(&self.session, Some(stage_dir.clone()), true);

        let hid = self
            .session
            .add_torrent_bytes(hot_v2_torrent, &stage_dir, false, false, false)?;
        guard.set_handle(hid);

        if !self.session.is_i2p_only() {
            for url in &req.web_seeds {
                let _ = self.session.add_url_seed(hid, url);
            }
            for peer in &req.hot_peers {
                let _ = self
                    .session
                    .connect_peer(hid, &peer.ip().to_string(), peer.port());
            }
        }

        let st = self.session.wait_for_seeding(hid, req.hot_timeout)?;
        let target_file = find_downloaded_artifact_file(&stage_dir, &st.name)?;
        let bytes = fs::read(&target_file)?;
        let downloaded = st.total_payload_download.max(bytes.len() as u64);
        Ok((bytes, downloaded))
    }

    fn fetch_from_cold_tier(&self, req: &FetchRequest) -> Result<(Vec<u8>, u64), ClientError> {
        self.ensure_session_active()?;
        let direct_wire_allowed = self.session.allows_direct_clearnet_tcp();

        // 3a. Resolve Cold Tier peers (explicit list + optional Mainline DHT lookup).
        let mut peers = req.cold_peers.clone();
        if peers.is_empty()
            && self.dht_enabled
            && !self.session.is_i2p_only()
            && !self.session.is_proxied()
        {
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
            } else if let (true, Some(p0_sha1), false) =
                (direct_wire_allowed, req.rpk_piece0_sha1, peers.is_empty())
            {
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

        let auto_fetched_codec_bytes = AtomicU64::new(0);
        let attempted_codecs: Mutex<HashSet<[u8; 32]>> = Mutex::new(HashSet::new());
        let mut codec_extra_peers: Vec<SocketAddr> = Vec::new();
        for p in req.hot_peers.iter().chain(peers.iter()) {
            if !codec_extra_peers.contains(p) {
                codec_extra_peers.push(*p);
            }
        }
        let codec_timeout = req.cold_timeout.max(Duration::from_secs(15));

        let cas_dict_resolver = |dict_sha256: &[u8; 32]| -> Option<Vec<u8>> {
            let sha_hex = hex::encode(dict_sha256);
            if let Some(cached) = self.cas.get_rpk_dict_by_sha256(&sha_hex).ok().flatten() {
                return Some(cached);
            }
            if !attempted_codecs.lock().unwrap().insert(*dict_sha256) {
                return None;
            }
            let hint = req
                .pinned_codecs
                .iter()
                .find(|h| !h.is_neural && h.artifact_sha256.eq_ignore_ascii_case(&sha_hex))?;
            match self.fetch_and_cache_pinned_codec(
                hint,
                &codec_extra_peers,
                req.codec_http_fetcher.as_deref(),
                codec_timeout,
            ) {
                Ok((_, _, fetched)) => {
                    auto_fetched_codec_bytes.fetch_add(fetched, Ordering::Relaxed);
                    self.cas.get_rpk_dict_by_sha256(&sha_hex).ok().flatten()
                }
                Err(err) => {
                    warn!(
                        codec_id = %hint.codec_id,
                        dict_sha256 = %sha_hex,
                        error = %err,
                        "on-demand Stage A ZstdDict auto-fetch failed during .rpk slice"
                    );
                    None
                }
            }
        };
        let cas_neural_resolver = |model_sha256: &[u8; 32]| -> Option<Arc<RnlmModel>> {
            if let Some(cached) = self.resolve_cached_neural_model(model_sha256) {
                return Some(cached);
            }
            if !attempted_codecs.lock().unwrap().insert(*model_sha256) {
                return None;
            }
            let sha_hex = hex::encode(model_sha256);
            let hint = req
                .pinned_codecs
                .iter()
                .find(|h| h.is_neural && h.artifact_sha256.eq_ignore_ascii_case(&sha_hex))?;
            match self.fetch_and_cache_pinned_codec(
                hint,
                &codec_extra_peers,
                req.codec_http_fetcher.as_deref(),
                codec_timeout,
            ) {
                Ok((_, _, fetched)) => {
                    auto_fetched_codec_bytes.fetch_add(fetched, Ordering::Relaxed);
                    self.resolve_cached_neural_model(model_sha256)
                }
                Err(err) => {
                    warn!(
                        codec_id = %hint.codec_id,
                        model_sha256 = %sha_hex,
                        error = %err,
                        "on-demand Stage B NeuralAns (.rnlm) auto-fetch failed during .rpk slice"
                    );
                    None
                }
            }
        };

        // Prefer zero-metadata BEP 3 wire slicer whenever direct TCP is allowed and peer addresses are known.
        if direct_wire_allowed && !peers.is_empty() {
            match slice_record_from_peers_with_codec_resolvers(
                &req.record,
                &peers,
                req.cold_total_stream_len,
                resolved_rpk_dict.as_deref(),
                &cas_dict_resolver,
                &cas_neural_resolver,
                req.cold_timeout,
            ) {
                Ok(outcome) => {
                    let codec_fetched = auto_fetched_codec_bytes.load(Ordering::Relaxed);
                    let total_raw =
                        outcome.raw_piece_bytes_downloaded + dict_bytes_fetched + codec_fetched;
                    debug!(
                        peer = %outcome.peer_used,
                        raw_bytes = total_raw,
                        extracted = outcome.bytes.len(),
                        "fetched Cold Tier file via zero-metadata BEP 3 wire slicer"
                    );
                    return Ok((outcome.bytes, total_raw));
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
            if !direct_wire_allowed {
                return Err(ClientError::PrivacyTransportBlocked(
                    "direct BEP 3 TCP wire slicing is disabled under I2P / SOCKS5 / WireGuard privacy isolation and no cold .torrent bytes were supplied for proxied libtorrent fallback".into(),
                ));
            }
            return Err(ClientError::NoTransportSource);
        };

        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .cas
            .root()
            .join("tmp")
            .join(format!("cold_dl_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&stage_dir)?;
        let mut guard = StageCleanupGuard::new(&self.session, Some(stage_dir.clone()), true);

        let hid = self
            .session
            .add_torrent_bytes(cold_tbytes, &stage_dir, false, true, false)?;
        guard.set_handle(hid);

        let fetch_res = (|| -> Result<(Vec<u8>, u64), ClientError> {
            self.session.prioritize_piece_range(
                hid,
                req.record.start_piece,
                req.record.end_piece,
                priority::TOP,
            )?;
            if !self.session.is_i2p_only() {
                for peer in &peers {
                    let _ = self
                        .session
                        .connect_peer(hid, &peer.ip().to_string(), peer.port());
                }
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
            // from CasStore (or auto-fetch on demand!) by `RpfFrameHeader.dict_sha256` with ZERO Piece 0 traffic!
            match extract_and_verify_payload_with_codec_resolvers(
                &req.record,
                &combined,
                base_downloaded,
                pieces_count,
                dummy_peer,
                resolved_rpk_dict.as_deref(),
                &cas_dict_resolver,
                &cas_neural_resolver,
            ) {
                Ok(outcome) => Ok((
                    outcome.bytes,
                    base_downloaded + auto_fetched_codec_bytes.load(Ordering::Relaxed),
                )),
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
                    let raw_downloaded = base_downloaded
                        + extra_dict_bytes
                        + auto_fetched_codec_bytes.load(Ordering::Relaxed);
                    let outcome = extract_and_verify_payload_with_codec_resolvers(
                        &req.record,
                        &combined,
                        raw_downloaded,
                        pieces_count,
                        dummy_peer,
                        fallback_dict.as_deref(),
                        &cas_dict_resolver,
                        &cas_neural_resolver,
                    )?;
                    Ok((outcome.bytes, raw_downloaded))
                }
            }
        })();

        drop(guard);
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
                let mut handle_guard = StageCleanupGuard::new(&self.session, None, false);
                let hid = self.session.add_torrent_bytes(
                    &created.torrent_bytes,
                    parent_dir,
                    true,
                    false,
                    false,
                )?;
                handle_guard.set_handle(hid);
                self.session
                    .wait_for_seeding(hid, Duration::from_secs(10))?;

                self.cas.record_hot_entry(&HotSwarmEntry {
                    file_sha256: stored.file_sha256.clone(),
                    file_md5: stored.file_md5.clone(),
                    bt2_merkle_root: bt2_root,
                    v2_infohash: created.v2_infohash.clone(),
                    byte_len: stored.byte_len,
                    torrent_path,
                    payload_path: stored.path.clone(),
                })?;
                e.insert(hid);
                handle_guard.disarm();
            }
        }

        Ok((created.v2_infohash, created.torrent_bytes))
    }
}

struct StageCleanupGuard<'a> {
    session: &'a LibtorrentSession,
    handle_id: Option<i64>,
    delete_files: bool,
    stage_dir: Option<PathBuf>,
}

impl<'a> StageCleanupGuard<'a> {
    fn new(session: &'a LibtorrentSession, stage_dir: Option<PathBuf>, delete_files: bool) -> Self {
        Self {
            session,
            handle_id: None,
            delete_files,
            stage_dir,
        }
    }

    fn set_handle(&mut self, hid: i64) {
        self.handle_id = Some(hid);
    }

    fn disarm(mut self) {
        self.handle_id = None;
        self.stage_dir = None;
    }
}

impl Drop for StageCleanupGuard<'_> {
    fn drop(&mut self) {
        if let Some(hid) = self.handle_id.take() {
            let _ = self.session.remove_torrent(hid, self.delete_files);
        }
        if let Some(ref dir) = self.stage_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn build_bt2_codec_magnet(raw: &str, web_seeds: &[String]) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut uri = if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        trimmed.to_owned()
    } else {
        let hex_hash = trimmed
            .strip_prefix("urn:btmh:1220")
            .or_else(|| trimmed.strip_prefix("btmh:1220"))
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        if hex_hash.len() != 64 || !hex_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        format!("magnet:?xt=urn:btmh:1220{hex_hash}")
    };
    for ws in web_seeds.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        uri.push_str("&ws=");
        for b in ws.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                uri.push(b as char);
            } else {
                uri.push_str(&format!("%{b:02X}"));
            }
        }
    }
    Some(uri)
}

fn find_downloaded_artifact_file(stage_dir: &Path, preferred_name: &str) -> Result<PathBuf, ClientError> {
    let canon_root = fs::canonicalize(stage_dir)?;
    let trimmed = preferred_name.trim();
    if !trimmed.is_empty() && !trimmed.contains('\\') && !trimmed.contains('\0') {
        let rel = Path::new(trimmed);
        let safe_rel = !rel.is_absolute()
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir));
        if safe_rel {
            let direct = stage_dir.join(rel);
            if let Ok(meta) = fs::symlink_metadata(&direct) {
                if !meta.file_type().is_symlink() && meta.file_type().is_file() {
                    if let Ok(canon) = fs::canonicalize(&direct) {
                        if canon.starts_with(&canon_root) {
                            return Ok(canon);
                        }
                    }
                }
            }
        }
    }
    let mut files = Vec::new();
    collect_stage_files(stage_dir, &canon_root, &mut files)?;
    files.sort_by_key(|p| {
        std::cmp::Reverse(fs::metadata(p).map(|m| m.len()).unwrap_or(0))
    });
    files.into_iter().next().ok_or_else(|| {
        ClientError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no downloaded artifact file found under {}", stage_dir.display()),
        ))
    })
}

fn collect_stage_files(
    dir: &Path,
    canon_root: &Path,
    out: &mut Vec<PathBuf>,
) -> Result<(), ClientError> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_file() {
            if let Ok(canon) = fs::canonicalize(&path) {
                if canon.starts_with(canon_root) {
                    out.push(canon);
                }
            }
        } else if meta.file_type().is_dir() {
            if let Ok(canon) = fs::canonicalize(&path) {
                if canon.starts_with(canon_root) {
                    collect_stage_files(&canon, canon_root, out)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use libtorrent_bridge::{loopback_session_config, proxy_type};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    fn sample_cold_record() -> ContainerOffsetRecord {
        ContainerOffsetRecord {
            file_sha256: Some("a".repeat(64)),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: Some("0123456789abcdef0123456789abcdef01234567".into()),
            v2_infohash: None,
            torrent_name: "cold_pack".into(),
            torrent_file_index: 0,
            torrent_file_path: "cold_pack.zip".into(),
            inner_path: Some("book.epub".into()),
            container_type: ContainerType::Zip,
            piece_length: 16_384,
            torrent_total_length: 16_384,
            start_piece: 0,
            end_piece: 0,
            piece_sha1_list: vec![[0u8; 20]],
            global_byte_offset: 0,
            intra_piece_offset: 0,
            container_byte_offset: 0,
            byte_length: 1024,
            uncompressed_length: 1024,
            compression_flag: CompressionFlag::None,
            raw_compression_method: 0,
            crc32: None,
            local_header_offset: None,
        }
    }

    #[test]
    fn privacy_and_kill_switch_block_direct_bep3_wire_slicer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let tcp_hit = Arc::new(AtomicBool::new(false));
        let tcp_hit_bg = Arc::clone(&tcp_hit);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok(_) => tcp_hit_bg.store(true, Ordering::SeqCst),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let make_req = || {
            let mut req = FetchRequest::from_record(sample_cold_record());
            req.cold_peers = vec![peer_addr];
            req.cold_torrent_bytes = None;
            req.cold_timeout = Duration::from_millis(400);
            req.auto_promote = false;
            req
        };

        // 1. Kill-switch paused session
        {
            let dir = tempfile::tempdir().unwrap();
            let client = HybridArchiveClient::new(dir.path(), &loopback_session_config()).unwrap();
            client.session().pause();
            let err = client.fetch_or_promote(&make_req()).unwrap_err();
            assert!(
                matches!(err, ClientError::PrivacyTransportBlocked(_)),
                "paused session must block fetch_or_promote, got {err:?}"
            );
        }

        // 2. I2P SAM session
        {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = loopback_session_config();
            cfg.i2p_hostname = "127.0.0.1".into();
            cfg.i2p_port = 1;
            let client = HybridArchiveClient::new(dir.path(), &cfg).unwrap();
            let err = client.fetch_or_promote(&make_req()).unwrap_err();
            assert!(
                matches!(err, ClientError::PrivacyTransportBlocked(_)),
                "I2P session must block direct BEP 3 TCP wire slice, got {err:?}"
            );
        }

        // 3. SOCKS5 proxied session
        {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = loopback_session_config();
            cfg.proxy_type = proxy_type::SOCKS5;
            cfg.proxy_hostname = "127.0.0.1".into();
            cfg.proxy_port = 1;
            let client = HybridArchiveClient::new(dir.path(), &cfg).unwrap();
            let err = client.fetch_or_promote(&make_req()).unwrap_err();
            assert!(
                matches!(err, ClientError::PrivacyTransportBlocked(_)),
                "SOCKS5 session must block direct BEP 3 TCP wire slice, got {err:?}"
            );
        }

        // 4. WireGuard / outgoing interface bound session
        {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = loopback_session_config();
            cfg.outgoing_interfaces = "wg0".into();
            let client = HybridArchiveClient::new(dir.path(), &cfg).unwrap();
            let err = client.fetch_or_promote(&make_req()).unwrap_err();
            assert!(
                matches!(err, ClientError::PrivacyTransportBlocked(_)),
                "WireGuard-bound session must block direct BEP 3 TCP wire slice, got {err:?}"
            );
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        assert!(
            !tcp_hit.load(Ordering::SeqCst),
            "BEP 3 wire slicer leaked a raw TCP connection while privacy/kill-switch was active!"
        );
    }

    #[test]
    fn stage_cleanup_guard_cleans_dir_and_handle_on_early_return() {
        let dir = tempfile::tempdir().unwrap();
        let src_file = dir.path().join("sample.bin");
        fs::write(&src_file, vec![7u8; 2048]).unwrap();
        let created =
            create_torrent(&src_file, 16_384, true, Vec::new(), "guard-test").unwrap();
        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();

        // Early return cleans up both the handle and staging directory.
        let stage_drop = dir.path().join("stage_drop");
        fs::create_dir_all(&stage_drop).unwrap();
        let mut dropped_hid = None;
        let res: Result<(), ClientError> = (|| {
            let mut guard = StageCleanupGuard::new(&session, Some(stage_drop.clone()), true);
            let hid = session.add_torrent_bytes(&created.torrent_bytes, &stage_drop, false, true, false)?;
            dropped_hid = Some(hid);
            guard.set_handle(hid);
            assert!(session.status(hid).is_ok());
            Err(ClientError::NoTransportSource)
        })();
        assert!(res.is_err());
        assert!(!stage_drop.exists(), "stage_dir must be removed on early return");
        assert!(
            session.status(dropped_hid.unwrap()).is_err(),
            "torrent handle must be removed on early return"
        );

        // Disarming leaves both the handle and staging directory intact.
        let stage_keep = dir.path().join("stage_keep");
        fs::create_dir_all(&stage_keep).unwrap();
        let kept_hid = {
            let mut guard = StageCleanupGuard::new(&session, Some(stage_keep.clone()), true);
            let hid = session.add_torrent_bytes(&created.torrent_bytes, &stage_keep, false, true, false).unwrap();
            guard.set_handle(hid);
            guard.disarm();
            hid
        };
        assert!(stage_keep.exists(), "disarmed guard must keep stage_dir");
        assert!(session.status(kept_hid).is_ok(), "disarmed guard must keep handle");
        let _ = session.remove_torrent(kept_hid, true);
    }
}
