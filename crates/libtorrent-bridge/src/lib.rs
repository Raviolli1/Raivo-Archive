//! Safe, idiomatic Rust wrapper around `libtorrent-rasterbar` 2.0.
//!
//! Provides:
//! - [`LibtorrentSession`]: thread-safe wrapper around `lt::session` supporting
//!   selective piece-range downloading, `read_piece`, direct peer connections,
//!   `BEP 19` WebSeeds, DHT peer lookups, and I2P SAM routing hooks.
//! - [`create_torrent`]: generates BitTorrent v2 (`BEP 52`) or hybrid v1+v2
//!   `.torrent` files with `BEP 19` institutional open-access HTTP WebSeeds.

mod ffi;

use std::path::Path;
use std::time::{Duration, Instant};

use cxx::UniquePtr;
use thiserror::Error;

pub use ffi::ffi::{
    AddTorrentOptions, CreateTorrentOptions, CreatedTorrent, DhtMutableItem, DhtScrapeResult,
    SessionConfig, TorrentStatusInfo,
};

/// `libtorrent-rasterbar` download priority constants (`0..=7`).
pub mod priority {
    pub const DONT_DOWNLOAD: u8 = 0;
    pub const LOW: u8 = 1;
    pub const DEFAULT: u8 = 4;
    pub const TOP: u8 = 7;
}

/// `libtorrent-rasterbar` proxy type constants for [`SessionConfig::proxy_type`].
pub mod proxy_type {
    pub const NONE: u8 = 0;
    pub const SOCKS5: u8 = 1;
    pub const SOCKS5_PW: u8 = 2;
    pub const HTTP: u8 = 3;
    pub const HTTP_PW: u8 = 4;
}

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("libtorrent-rasterbar error: {0}")]
    Libtorrent(#[from] cxx::Exception),
    #[error("timed out waiting after {timeout:?}: {context}")]
    Timeout {
        timeout: Duration,
        context: &'static str,
    },
    #[error("invalid path: non-UTF-8 path cannot be passed to libtorrent")]
    NonUtf8Path,
}

/// Returns the linked `libtorrent-rasterbar` runtime version string (e.g. `"2.0.10.0"`).
pub fn version() -> String {
    ffi::ffi::libtorrent_version().unwrap_or_else(|_| "unknown".to_string())
}

/// Builder helper for common [`SessionConfig`] profiles.
pub fn default_session_config() -> SessionConfig {
    SessionConfig {
        listen_interfaces: "0.0.0.0:0".to_string(),
        outgoing_interfaces: String::new(),
        enable_dht: true,
        dht_loopback_mode: false,
        dht_bootstrap_nodes: String::new(),
        enable_lsd: false,
        enable_upnp: false,
        enable_natpmp: false,
        anonymous_mode: false,
        allow_multiple_connections_per_ip: false,
        download_rate_limit: 0,
        upload_rate_limit: 0,
        proxy_type: proxy_type::NONE,
        proxy_hostname: String::new(),
        proxy_port: 0,
        proxy_username: String::new(),
        proxy_password: String::new(),
        proxy_hostnames: true,
        proxy_peer_connections: true,
        proxy_tracker_connections: true,
        i2p_hostname: String::new(),
        i2p_port: 7656,
        i2p_inbound_quantity: 3,
        i2p_outbound_quantity: 3,
        i2p_inbound_length: 3,
        i2p_outbound_length: 3,
        user_agent: "decentralized-library/0.1".to_string(),
    }
}

/// Loopback-isolated [`SessionConfig`] with DHT/LSD/UPnP disabled for deterministic
/// local P2P swarm testing over `127.0.0.1`.
pub fn loopback_session_config() -> SessionConfig {
    let mut cfg = default_session_config();
    cfg.listen_interfaces = "127.0.0.1:0".to_string();
    cfg.enable_dht = false;
    cfg.allow_multiple_connections_per_ip = true;
    cfg.user_agent = "decentralized-library-test/0.1".to_string();
    cfg
}

/// Loopback-isolated [`SessionConfig`] with local `BEP 44` / `BEP 33` DHT enabled (no external
/// internet bootstrap nodes, routing/search IP restrictions lifted for `127.0.0.1` meshes).
pub fn loopback_dht_session_config() -> SessionConfig {
    let mut cfg = loopback_session_config();
    cfg.enable_dht = true;
    cfg.dht_loopback_mode = true;
    cfg
}

/// Creates a BitTorrent v2 (`v2_only = true`) or hybrid v1+v2 (`v2_only = false`)
/// `.torrent` file using `libtorrent-rasterbar` 2.0's own `BEP 52` Merkle builder.
pub fn create_torrent(
    source_path: &Path,
    piece_size: i32,
    v2_only: bool,
    web_seeds: Vec<String>,
    comment: impl Into<String>,
) -> Result<CreatedTorrent, BridgeError> {
    let source_str = source_path
        .to_str()
        .ok_or(BridgeError::NonUtf8Path)?
        .to_string();
    let opts = CreateTorrentOptions {
        source_path: source_str,
        piece_size,
        v2_only,
        web_seeds,
        comment: comment.into(),
        creator: "decentralized-library/0.1 (libtorrent-rasterbar)".to_string(),
    };
    Ok(ffi::ffi::create_torrent_from_path(&opts)?)
}

/// Safe, thread-safe Rust handle over a live `libtorrent-rasterbar` 2.0 session.
pub struct LibtorrentSession {
    inner: UniquePtr<ffi::ffi::BridgeSession>,
}

impl LibtorrentSession {
    pub fn new(cfg: &SessionConfig) -> Result<Self, BridgeError> {
        let inner = ffi::ffi::create_session(cfg)?;
        Ok(Self { inner })
    }

    pub fn listen_port(&self) -> u16 {
        self.inner.listen_port().unwrap_or(0)
    }

    pub fn add_torrent_bytes(
        &self,
        torrent_bytes: &[u8],
        save_path: &Path,
        seed_mode: bool,
        default_dont_download: bool,
        paused: bool,
    ) -> Result<i64, BridgeError> {
        let save_str = save_path
            .to_str()
            .ok_or(BridgeError::NonUtf8Path)?
            .to_string();
        let opts = AddTorrentOptions {
            save_path: save_str,
            seed_mode,
            default_dont_download,
            paused,
        };
        Ok(self.inner.add_torrent_bytes(torrent_bytes, &opts)?)
    }

    pub fn add_magnet_uri(
        &self,
        magnet_uri: &str,
        save_path: &Path,
        default_dont_download: bool,
        paused: bool,
    ) -> Result<i64, BridgeError> {
        let save_str = save_path
            .to_str()
            .ok_or(BridgeError::NonUtf8Path)?
            .to_string();
        let opts = AddTorrentOptions {
            save_path: save_str,
            seed_mode: false,
            default_dont_download,
            paused,
        };
        Ok(self.inner.add_magnet_uri(magnet_uri, &opts)?)
    }

    pub fn remove_torrent(&self, handle_id: i64, delete_files: bool) -> Result<(), BridgeError> {
        Ok(self.inner.remove_torrent(handle_id, delete_files)?)
    }

    pub fn pause_torrent(&self, handle_id: i64) -> Result<(), BridgeError> {
        Ok(self.inner.pause_torrent(handle_id)?)
    }

    pub fn resume_torrent(&self, handle_id: i64) -> Result<(), BridgeError> {
        Ok(self.inner.resume_torrent(handle_id)?)
    }

    pub fn set_all_piece_priorities(
        &self,
        handle_id: i64,
        prio: u8,
    ) -> Result<(), BridgeError> {
        Ok(self.inner.set_all_piece_priorities(handle_id, prio)?)
    }

    pub fn prioritize_piece_range(
        &self,
        handle_id: i64,
        start_piece: u32,
        end_piece: u32,
        prio: u8,
    ) -> Result<(), BridgeError> {
        Ok(self
            .inner
            .prioritize_piece_range(handle_id, start_piece, end_piece, prio)?)
    }

    pub fn have_piece(&self, handle_id: i64, piece_index: u32) -> Result<bool, BridgeError> {
        Ok(self.inner.have_piece(handle_id, piece_index)?)
    }

    pub fn have_piece_range(
        &self,
        handle_id: i64,
        start_piece: u32,
        end_piece: u32,
    ) -> Result<bool, BridgeError> {
        Ok(self
            .inner
            .have_piece_range(handle_id, start_piece, end_piece)?)
    }

    pub fn read_piece_blocking(
        &self,
        handle_id: i64,
        piece_index: u32,
        timeout: Duration,
    ) -> Result<Vec<u8>, BridgeError> {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        Ok(self.inner.read_piece_blocking(handle_id, piece_index, ms)?)
    }

    pub fn connect_peer(
        &self,
        handle_id: i64,
        ip: &str,
        port: u16,
    ) -> Result<(), BridgeError> {
        Ok(self.inner.connect_peer(handle_id, ip, port)?)
    }

    pub fn add_url_seed(&self, handle_id: i64, url: &str) -> Result<(), BridgeError> {
        Ok(self.inner.add_url_seed(handle_id, url)?)
    }

    pub fn status(&self, handle_id: i64) -> Result<TorrentStatusInfo, BridgeError> {
        Ok(self.inner.torrent_status(handle_id)?)
    }

    /// Exports the bencoded `.torrent` bytes for a handle once metadata is available
    /// (including metadata fetched via `BEP 9` `ut_metadata` from a bare magnet URI),
    /// preserving the exact verbatim info dictionary and infohash.
    pub fn export_torrent_bytes(&self, handle_id: i64) -> Result<Vec<u8>, BridgeError> {
        Ok(self.inner.export_torrent_bytes(handle_id)?)
    }

    /// Immediately pauses all network activity in this `libtorrent-rasterbar` session
    /// (used by the Phase 5 privacy kill-switch if I2P SAM / SOCKS5 / WireGuard drops).
    pub fn pause(&self) {
        let _ = self.inner.pause_session();
    }

    pub fn resume(&self) {
        let _ = self.inner.resume_session();
    }

    pub fn is_paused(&self) -> bool {
        self.inner.is_session_paused().unwrap_or(true)
    }

    pub fn is_i2p_only(&self) -> bool {
        self.inner.is_i2p_only()
    }

    pub fn is_proxied(&self) -> bool {
        self.inner.is_proxied()
    }

    pub fn has_outgoing_interface(&self) -> bool {
        self.inner.has_outgoing_interface()
    }

    /// Returns `true` only when no I2P SAM bridge, proxy, or outgoing VPN interface binding
    /// is configured, meaning direct Rust `TcpStream` connections cannot bypass privacy routing.
    pub fn allows_direct_clearnet_tcp(&self) -> bool {
        !self.is_i2p_only() && !self.is_proxied() && !self.has_outgoing_interface()
    }

    pub fn torrent_is_i2p(&self, handle_id: i64) -> Result<bool, BridgeError> {
        Ok(self.inner.torrent_is_i2p(handle_id)?)
    }

    /// Drains any `lt::i2p_alert` errors recorded since the last poll.
    pub fn pop_i2p_errors(&self) -> Vec<String> {
        self.inner
            .pop_i2p_errors()
            .unwrap_or_else(|e| vec![format!("i2p alert poll error: {e}")])
    }

    pub fn dht_get_peers_blocking(
        &self,
        infohash_hex: &str,
        timeout: Duration,
    ) -> Result<Vec<String>, BridgeError> {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        Ok(self.inner.dht_get_peers_blocking(infohash_hex, ms)?)
    }

    pub fn add_dht_node(&self, host: &str, port: u16) -> Result<(), BridgeError> {
        Ok(self.inner.add_dht_node(host, port)?)
    }

    /// Announces this session as a seeder (`is_seed = true`) or peer on the Mainline DHT
    /// for a 40-hex v1 or 64-hex v2 infohash (truncated to 20 bytes per BEP 52).
    pub fn dht_announce(
        &self,
        infohash_hex: &str,
        port: u16,
        is_seed: bool,
    ) -> Result<(), BridgeError> {
        Ok(self.inner.dht_announce(infohash_hex, port, is_seed)?)
    }

    /// Performs an iterative `BEP 33` DHT scrape (`get_peers` with `scrape = 1`),
    /// returning bitwise-OR merged `BFsd` (seeders) and `BFpe` (peers) 256-byte Bloom filters.
    pub fn dht_scrape_bep33_blocking(
        &self,
        infohash_hex: &str,
        extra_nodes: &[String],
        timeout: Duration,
    ) -> Result<DhtScrapeResult, BridgeError> {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        Ok(self
            .inner
            .dht_scrape_bep33_blocking(infohash_hex, extra_nodes, ms)?)
    }

    /// Publishes a pre-signed `BEP 44` mutable item into the Mainline DHT and returns
    /// the number of DHT nodes that cryptographically verified and stored it.
    pub fn dht_put_mutable_bep44(
        &self,
        public_key: &[u8; 32],
        salt: &str,
        seq: i64,
        bencoded_value: &[u8],
        signature: &[u8; 64],
        timeout: Duration,
    ) -> Result<u32, BridgeError> {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        Ok(self
            .inner
            .dht_put_mutable_bep44(public_key, salt, seq, bencoded_value, signature, ms)?)
    }

    /// Queries the Mainline DHT for a `BEP 44` mutable item under `(public_key, salt)`.
    pub fn dht_get_mutable_bep44(
        &self,
        public_key: &[u8; 32],
        salt: &str,
        timeout: Duration,
    ) -> Result<DhtMutableItem, BridgeError> {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        Ok(self.inner.dht_get_mutable_bep44(public_key, salt, ms)?)
    }

    /// Blocks until `BEP 9` (`ut_metadata`) resolves the torrent metadata dictionary
    /// (`has_metadata == true`), or returns [`BridgeError::Timeout`].
    pub fn wait_for_metadata(
        &self,
        handle_id: i64,
        timeout: Duration,
    ) -> Result<TorrentStatusInfo, BridgeError> {
        let deadline = Instant::now() + timeout;
        loop {
            let st = self.status(handle_id)?;
            if st.has_metadata {
                return Ok(st);
            }
            if Instant::now() >= deadline {
                return Err(BridgeError::Timeout {
                    timeout,
                    context: "waiting for BEP 9 torrent metadata",
                });
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Blocks until every piece in `[start_piece..=end_piece]` is verified locally,
    /// or returns [`BridgeError::Timeout`].
    pub fn wait_for_piece_range(
        &self,
        handle_id: i64,
        start_piece: u32,
        end_piece: u32,
        timeout: Duration,
    ) -> Result<(), BridgeError> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.have_piece_range(handle_id, start_piece, end_piece)? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(BridgeError::Timeout {
                    timeout,
                    context: "waiting for prioritized piece range",
                });
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Blocks until the torrent transitions to `is_seeding == true` (all pieces verified).
    pub fn wait_for_seeding(
        &self,
        handle_id: i64,
        timeout: Duration,
    ) -> Result<TorrentStatusInfo, BridgeError> {
        let deadline = Instant::now() + timeout;
        loop {
            let st = self.status(handle_id)?;
            if st.is_seeding {
                return Ok(st);
            }
            if Instant::now() >= deadline {
                return Err(BridgeError::Timeout {
                    timeout,
                    context: "waiting for torrent to reach seeding state",
                });
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive_schema::Bep52Hasher;
    use container_index::{TorrentMeta, TorrentVersion};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn linked_libtorrent_is_2_x() {
        let v = version();
        assert!(v.starts_with("2."), "expected libtorrent 2.x, got {v}");
    }

    #[test]
    fn pause_and_resume_torrent_updates_status_flag() {
        let dir = tempdir().unwrap();
        let sample = dir.path().join("pause_test.bin");
        fs::write(&sample, vec![0x42u8; 32_768]).unwrap();
        let created = create_torrent(&sample, 16_384, true, vec![], "pause-test").unwrap();

        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let hid = session
            .add_torrent_bytes(&created.torrent_bytes, dir.path(), true, false, false)
            .unwrap();

        session.pause_torrent(hid).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            session.status(hid).unwrap().is_paused,
            "pause_torrent must set status.is_paused"
        );

        session.resume_torrent(hid).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !session.status(hid).unwrap().is_paused,
            "resume_torrent must clear status.is_paused"
        );
    }

    /// Mathematically verifies that our Phase 1 streaming Rust `Bep52Hasher`
    /// computes the EXACT SAME 32-byte `pieces root` as `libtorrent-rasterbar` 2.0
    /// across non-power-of-two multi-block file sizes (1, 3, 5, 9 blocks)!
    #[test]
    fn phase1_bep52_merkle_root_matches_libtorrent_rasterbar_byte_for_byte() {
        let dir = tempdir().unwrap();

        for (idx, file_len) in [1_000usize, 16_385, 49_015, 81_921, 147_450].iter().enumerate() {
            let data: Vec<u8> = (0..*file_len)
                .map(|i| ((i * 29 + idx * 13 + 7) % 251) as u8)
                .collect();
            let file_path = dir.path().join(format!("sample_{idx}.bin"));
            fs::write(&file_path, &data).unwrap();

            // 1. Compute BEP 52 root with our Phase 1 streaming Rust hasher
            let mut hasher = Bep52Hasher::new();
            hasher.update(&data);
            let rust_root = hasher.finalize().unwrap();

            // 2. Generate BitTorrent v2 torrent via real C++ libtorrent-rasterbar 2.0
            let created = create_torrent(
                &file_path,
                32_768,
                true,
                vec!["https://example.org/open-access/sample.bin".into()],
                "BEP 52 equivalence test",
            )
            .unwrap();
            assert!(created.v1_infohash.is_empty());
            assert_eq!(created.v2_infohash.len(), 64);

            // 3. Parse libtorrent's generated `.torrent` with our Phase 1 TorrentMeta parser
            let meta = TorrentMeta::from_bytes(&created.torrent_bytes).unwrap();
            assert_eq!(meta.version, TorrentVersion::V2);
            assert_eq!(meta.v2_infohash_hex().as_deref(), Some(created.v2_infohash.as_str()));
            let lt_root = meta.files[0].v2_pieces_root.unwrap();

            assert_eq!(
                hex::encode(rust_root),
                hex::encode(lt_root),
                "BEP 52 pieces root mismatch vs libtorrent-rasterbar for len={file_len}"
            );
        }
    }

    /// Real loopback P2P test between two live `libtorrent-rasterbar` 2.0 sessions:
    /// Seeder serves a 10-piece hybrid torrent; Reader adds it with `default_dont_download`,
    /// prioritizes strictly pieces [4..=5], verifies ONLY pieces 4 and 5 are fetched,
    /// reads their bytes via `read_piece_blocking`, and checks exact equality!
    #[test]
    fn loopback_selective_piece_range_download_only_fetches_requested_pieces() {
        let dir = tempdir().unwrap();
        let seed_dir = dir.path().join("seed");
        let leech_dir = dir.path().join("leech");
        fs::create_dir_all(&seed_dir).unwrap();
        fs::create_dir_all(&leech_dir).unwrap();

        let piece_len = 16_384usize;
        let payload: Vec<u8> = (0..piece_len * 10)
            .map(|i| ((i * 7 + (i / piece_len) * 37) % 251) as u8)
            .collect();
        let seed_file = seed_dir.join("archive.tar");
        fs::write(&seed_file, &payload).unwrap();

        let created = create_torrent(&seed_file, piece_len as i32, false, vec![], "loopback").unwrap();
        assert_eq!(created.num_pieces, 10);

        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let reader = LibtorrentSession::new(&loopback_session_config()).unwrap();

        let seed_h = seeder
            .add_torrent_bytes(&created.torrent_bytes, &seed_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(seed_h, Duration::from_secs(10)).unwrap();

        // Reader starts with every single piece at priority 0 (`default_dont_download = true`)
        let read_h = reader
            .add_torrent_bytes(&created.torrent_bytes, &leech_dir, false, true, false)
            .unwrap();
        // Prioritize strictly pieces 4..=5 out of 0..=9
        reader
            .prioritize_piece_range(read_h, 4, 5, priority::TOP)
            .unwrap();
        let seed_port = seeder.listen_port();
        let read_port = reader.listen_port();
        eprintln!("seed_port={seed_port}, read_port={read_port}");
        reader.connect_peer(read_h, "127.0.0.1", seed_port).unwrap();

        if let Err(err) = reader.wait_for_piece_range(read_h, 4, 5, Duration::from_secs(5)) {
            let ss = seeder.status(seed_h).unwrap();
            let rs = reader.status(read_h).unwrap();
            panic!("wait failed: {err}\nseeder={ss:?}\nreader={rs:?}");
        }

        // Verify ONLY pieces 4 and 5 were downloaded!
        for p in 0..10u32 {
            let has = reader.have_piece(read_h, p).unwrap();
            if p == 4 || p == 5 {
                assert!(has, "expected piece {p} to be present");
            } else {
                assert!(!has, "piece {p} should NOT have been downloaded");
            }
        }

        let p4 = reader
            .read_piece_blocking(read_h, 4, Duration::from_secs(5))
            .unwrap();
        let p5 = reader
            .read_piece_blocking(read_h, 5, Duration::from_secs(5))
            .unwrap();
        assert_eq!(p4, &payload[4 * piece_len..5 * piece_len]);
        assert_eq!(p5, &payload[5 * piece_len..6 * piece_len]);
    }

    /// Live 4-node loopback `libtorrent-rasterbar` 2.0 `BEP 33` DHT scrape test:
    /// Node 1 announces an infohash as a seeder (`is_seed = true`), and Node 3 scrapes
    /// both the announced swarm and an empty swarm via `get_peers(scrape=1)`, verifying
    /// real 256-byte `BFsd` Bloom filters returned by C++ `libtorrent` DHT nodes!
    #[test]
    fn live_loopback_bep33_dht_scrape_and_session_pause_resume() {
        let cfg = loopback_dht_session_config();
        let nodes: Vec<LibtorrentSession> = (0..4)
            .map(|_| LibtorrentSession::new(&cfg).unwrap())
            .collect();
        let ports: Vec<u16> = nodes.iter().map(LibtorrentSession::listen_port).collect();

        for (i, node) in nodes.iter().enumerate() {
            for (j, &p) in ports.iter().enumerate() {
                if i != j {
                    node.add_dht_node("127.0.0.1", p).unwrap();
                }
            }
        }
        std::thread::sleep(Duration::from_millis(800));

        // 64-char BitTorrent v2 infohash (truncated to 20 bytes per BEP 52)
        let active_v2_ih = "a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccddeeff";
        let empty_v2_ih = "ffeeddccbbaa0099887766554433221100998877665544332211ffeeddccbbaa";

        // Announce Node 1 as a seeder on the active swarm
        nodes[1]
            .dht_announce(active_v2_ih, ports[1], true)
            .unwrap();
        std::thread::sleep(Duration::from_millis(700));

        let extra: Vec<String> = ports
            .iter()
            .take(3)
            .map(|p| format!("127.0.0.1:{p}"))
            .collect();

        let active_scrape = nodes[3]
            .dht_scrape_bep33_blocking(active_v2_ih, &extra, Duration::from_secs(5))
            .unwrap();
        assert!(
            active_scrape.nodes_responded >= 1,
            "expected >=1 DHT node to respond to BEP 33 scrape, got {active_scrape:?}"
        );
        assert!(
            active_scrape.has_bfsd,
            "expected BEP 33 BFsd Bloom filter from libtorrent DHT nodes, got {active_scrape:?}"
        );
        assert_eq!(active_scrape.bfsd.len(), 256);
        let bfsd_ones: u32 = active_scrape.bfsd.iter().map(|b| b.count_ones()).sum();
        assert!(
            bfsd_ones >= 2,
            "announced seeder must set >=2 bits in BFsd Bloom filter, got {bfsd_ones}"
        );

        // Scraping an unannounced swarm must report 0 seeder bits
        let empty_scrape = nodes[3]
            .dht_scrape_bep33_blocking(empty_v2_ih, &extra, Duration::from_secs(5))
            .unwrap();
        assert!(empty_scrape.nodes_responded >= 1);
        let empty_ones: u32 = empty_scrape.bfsd.iter().map(|b| b.count_ones()).sum();
        assert_eq!(empty_ones, 0, "unannounced swarm must have 0 BFsd bits set");

        // Verify instant kill-switch pause / resume
        assert!(!nodes[3].is_paused());
        nodes[3].pause();
        assert!(nodes[3].is_paused());
        nodes[3].resume();
        assert!(!nodes[3].is_paused());
    }

    /// Live loopback `BEP 9` (`ut_metadata`) test:
    /// Seeder serves a multi-file hybrid torrent; Harvester joins ONLY by bare
    /// `magnet:?xt=urn:btih:...` URI with `default_dont_download = true`, waits for
    /// BEP 9 metadata, exports `.torrent` bytes, and verifies exact infohash, piece
    /// hashes, and file list while downloading ZERO payload bytes!
    #[test]
    fn loopback_bep9_metadata_export_downloads_zero_payload_bytes() {
        let dir = tempdir().unwrap();
        let seed_dir = dir.path().join("seed");
        let bundle_dir = seed_dir.join("corpus_bundle");
        let harvest_dir = dir.path().join("harvest");
        fs::create_dir_all(&bundle_dir).unwrap();
        fs::create_dir_all(&harvest_dir).unwrap();

        let f1: Vec<u8> = (0..40_000).map(|i| ((i * 17 + 3) % 251) as u8).collect();
        let f2: Vec<u8> = (0..25_000).map(|i| ((i * 31 + 11) % 251) as u8).collect();
        fs::write(bundle_dir.join("alpha.pdf"), &f1).unwrap();
        fs::write(bundle_dir.join("beta.epub"), &f2).unwrap();

        let created = create_torrent(&bundle_dir, 16_384, false, vec![], "bep9 test").unwrap();
        assert_eq!(created.v1_infohash.len(), 40);
        let original_meta = TorrentMeta::from_bytes(&created.torrent_bytes).unwrap();

        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let harvester = LibtorrentSession::new(&loopback_session_config()).unwrap();

        let seed_h = seeder
            .add_torrent_bytes(&created.torrent_bytes, &seed_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(seed_h, Duration::from_secs(10)).unwrap();

        let magnet = format!(
            "magnet:?xt=urn:btih:{}&dn=corpus_bundle",
            created.v1_infohash
        );
        let harv_h = harvester
            .add_magnet_uri(&magnet, &harvest_dir, true, false)
            .unwrap();
        harvester
            .connect_peer(harv_h, "127.0.0.1", seeder.listen_port())
            .unwrap();

        let st = harvester
            .wait_for_metadata(harv_h, Duration::from_secs(10))
            .unwrap();
        assert!(st.has_metadata);
        assert_eq!(st.total_payload_download, 0);

        let exported_bytes = harvester.export_torrent_bytes(harv_h).unwrap();
        let exported_meta = TorrentMeta::from_bytes(&exported_bytes).unwrap();
        assert_eq!(exported_meta.v1_infohash_hex(), original_meta.v1_infohash_hex());
        assert_eq!(exported_meta.piece_length, original_meta.piece_length);
        assert_eq!(exported_meta.v1_pieces, original_meta.v1_pieces);
        let orig_paths: Vec<&str> = original_meta
            .files
            .iter()
            .filter(|f| !f.is_pad)
            .map(|f| f.path.as_str())
            .collect();
        let exp_paths: Vec<&str> = exported_meta
            .files
            .iter()
            .filter(|f| !f.is_pad)
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(exp_paths, orig_paths);

        // Give the session a brief moment and confirm still ZERO payload pieces were downloaded.
        std::thread::sleep(Duration::from_millis(150));
        let st_after = harvester.status(harv_h).unwrap();
        assert_eq!(st_after.have_pieces, 0);
        assert_eq!(st_after.total_payload_download, 0);
    }

    #[test]
    fn i2p_only_session_isolates_torrents_and_rejects_clearnet_calls() {
        let dir = tempdir().unwrap();
        let sample = dir.path().join("i2p_sample.bin");
        fs::write(&sample, vec![0x5au8; 32_768]).unwrap();
        let created = create_torrent(
            &sample,
            16_384,
            true,
            vec!["https://example.org/clearnet-seed.bin".into()],
            "i2p-isolation-test",
        )
        .unwrap();

        let mut cfg = loopback_session_config();
        cfg.i2p_hostname = "127.0.0.1".into();
        cfg.i2p_port = 1;
        cfg.enable_dht = true; // Must be forcibly overridden by BridgeSession!
        cfg.enable_lsd = true;
        cfg.enable_upnp = true;
        cfg.enable_natpmp = true;

        let session = LibtorrentSession::new(&cfg).unwrap();
        assert!(session.is_i2p_only());
        assert!(!session.allows_direct_clearnet_tcp());

        // .torrent with clearnet WebSeed must be tagged i2p_torrent and stripped of WebSeeds.
        let hid = session
            .add_torrent_bytes(&created.torrent_bytes, dir.path(), false, false, true)
            .unwrap();
        assert!(session.torrent_is_i2p(hid).unwrap());
        let exported = session.export_torrent_bytes(hid).unwrap();
        let exported_meta = TorrentMeta::from_bytes(&exported).unwrap();
        assert_eq!(
            exported_meta.v2_infohash_hex().as_deref(),
            Some(created.v2_infohash.as_str())
        );
        assert!(
            !exported
                .windows(b"clearnet-seed.bin".len())
                .any(|w| w == b"clearnet-seed.bin"),
            "clearnet WebSeeds must be stripped in I2P-only mode"
        );
        assert!(
            !exported
                .windows(b"url-list".len())
                .any(|w| w == b"url-list"),
            "exported torrent must not carry url-list in I2P-only mode"
        );

        // Bare clearnet magnet with clearnet tracker + WebSeed + .i2p tracker must be tagged i2p_torrent.
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\
            &tr=http%3A%2F%2Ftracker.example.org%2Fannounce\
            &ws=https%3A%2F%2Fexample.org%2Fbook.epub\
            &tr=http%3A%2F%2Flegit.i2p%2Fannounce";
        let mhid = session
            .add_magnet_uri(magnet, dir.path(), false, true)
            .unwrap();
        assert!(session.torrent_is_i2p(mhid).unwrap());

        // Every direct clearnet peer, WebSeed, and Mainline DHT call MUST fail closed.
        assert!(session.connect_peer(hid, "127.0.0.1", 6881).is_err());
        assert!(session
            .add_url_seed(hid, "https://example.org/leak.bin")
            .is_err());
        assert!(session
            .dht_get_peers_blocking(
                "0123456789abcdef0123456789abcdef01234567",
                Duration::from_millis(50)
            )
            .is_err());
        assert!(session.add_dht_node("127.0.0.1", 6881).is_err());
        assert!(session
            .dht_announce("0123456789abcdef0123456789abcdef01234567", 6881, true)
            .is_err());
        assert!(session
            .dht_get_mutable_bep44(&[1u8; 32], "salt", Duration::from_millis(50))
            .is_err());
        assert!(session
            .dht_put_mutable_bep44(&[1u8; 32], "salt", 1, b"i1e", &[2u8; 64], Duration::from_millis(50))
            .is_err());
        assert!(session
            .dht_scrape_bep33_blocking(
                "0123456789abcdef0123456789abcdef01234567",
                &[],
                Duration::from_millis(50)
            )
            .is_err());
    }

    #[test]
    fn non_utf8_torrent_name_and_session_controls_do_not_crash() {
        let dir = tempfile::tempdir().unwrap();
        let raw_name = b"book_\xff\xfe\x80_latin1.bin";
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d4:infod6:lengthi16e4:name");
        torrent.extend_from_slice(format!("{}:", raw_name.len()).as_bytes());
        torrent.extend_from_slice(raw_name);
        torrent.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
        torrent.extend_from_slice(&[0u8; 20]);
        torrent.extend_from_slice(b"ee");

        let ver = version();
        assert!(!ver.is_empty());

        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();
        assert!(session.listen_port() > 0);
        session.pause();
        assert!(session.is_paused());
        session.resume();
        assert!(!session.is_paused());
        assert!(session.pop_i2p_errors().is_empty());

        let hid = session
            .add_torrent_bytes(&torrent, dir.path(), false, false, true)
            .unwrap();
        let st = session.status(hid).unwrap();
        assert!(!st.name.is_empty());
        assert!(
            st.name.contains('\u{FFFD}') || st.name.contains("book_____latin1.bin"),
            "unexpected sanitized torrent name: {:?}",
            st.name
        );
        assert!(st.name.contains("book_"));
    }

    #[test]
    fn concurrent_read_piece_blocking_same_and_distinct_pieces_no_races() {
        let dir = tempdir().unwrap();
        let seed_dir = dir.path().join("seed");
        let read_dir = dir.path().join("read");
        fs::create_dir_all(&seed_dir).unwrap();
        fs::create_dir_all(&read_dir).unwrap();

        let piece_len = 16_384usize;
        let payload: Vec<u8> = (0..(10 * piece_len))
            .map(|i| ((i * 29 + 7) % 251) as u8)
            .collect();
        let file_path = seed_dir.join("concurrent.bin");
        fs::write(&file_path, &payload).unwrap();

        let created = create_torrent(&file_path, piece_len as i32, true, vec![], "concurrent-test")
            .unwrap();
        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let reader = std::sync::Arc::new(LibtorrentSession::new(&loopback_session_config()).unwrap());

        let sh = seeder
            .add_torrent_bytes(&created.torrent_bytes, &seed_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(sh, Duration::from_secs(5)).unwrap();

        let rh = reader
            .add_torrent_bytes(&created.torrent_bytes, &read_dir, false, false, false)
            .unwrap();
        reader
            .connect_peer(rh, "127.0.0.1", seeder.listen_port())
            .unwrap();
        reader.wait_for_seeding(rh, Duration::from_secs(10)).unwrap();

        let targets = [4u32, 4, 4, 4, 0, 1, 2, 3];
        let mut handles = Vec::new();
        for piece in targets {
            let r = std::sync::Arc::clone(&reader);
            let expected = payload[(piece as usize) * piece_len..((piece as usize) + 1) * piece_len]
                .to_vec();
            handles.push(std::thread::spawn(move || {
                let got = r
                    .read_piece_blocking(rh, piece, Duration::from_secs(5))
                    .expect("concurrent read_piece_blocking must succeed");
                assert_eq!(got, expected, "piece {piece} bytes mismatch");
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn high_piece_count_transfer_does_not_saturate_alert_queue_or_drop_read_piece() {
        let dir = tempdir().unwrap();
        let seed_dir = dir.path().join("seed");
        let read_dir = dir.path().join("read");
        fs::create_dir_all(&seed_dir).unwrap();
        fs::create_dir_all(&read_dir).unwrap();

        let piece_len = 16_384usize;
        let num_pieces = 200usize;
        let payload: Vec<u8> = (0..(num_pieces * piece_len))
            .map(|i| ((i * 13 + 5) % 253) as u8)
            .collect();
        let file_path = seed_dir.join("many_pieces.bin");
        fs::write(&file_path, &payload).unwrap();

        let created = create_torrent(&file_path, piece_len as i32, true, vec![], "many-pieces")
            .unwrap();
        assert_eq!(created.num_pieces as usize, num_pieces);

        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let reader = LibtorrentSession::new(&loopback_session_config()).unwrap();

        let sh = seeder
            .add_torrent_bytes(&created.torrent_bytes, &seed_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(sh, Duration::from_secs(10)).unwrap();

        let rh = reader
            .add_torrent_bytes(&created.torrent_bytes, &read_dir, false, false, false)
            .unwrap();
        reader
            .connect_peer(rh, "127.0.0.1", seeder.listen_port())
            .unwrap();
        reader.wait_for_seeding(rh, Duration::from_secs(15)).unwrap();

        for piece in [0u32, 100, 199] {
            let got = reader
                .read_piece_blocking(rh, piece, Duration::from_secs(5))
                .expect("read_piece_blocking must not time out after 200-piece transfer");
            assert_eq!(
                got,
                &payload[(piece as usize) * piece_len..((piece as usize) + 1) * piece_len]
            );
        }
    }

    #[test]
    fn concurrent_dht_scrape_and_bep44_waiters_do_not_clobber_each_other() {
        let cfg = loopback_dht_session_config();
        let mut nodes: Vec<LibtorrentSession> = (0..4)
            .map(|_| LibtorrentSession::new(&cfg).unwrap())
            .collect();
        let ports: Vec<u16> = nodes.iter().map(LibtorrentSession::listen_port).collect();

        for (i, node) in nodes.iter().enumerate() {
            for (j, &p) in ports.iter().enumerate() {
                if i != j {
                    node.add_dht_node("127.0.0.1", p).unwrap();
                }
            }
        }
        std::thread::sleep(Duration::from_millis(800));

        let active_v2_ih = "a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccddeeff";
        let empty_v2_ih = "ffeeddccbbaa0099887766554433221100998877665544332211ffeeddccbbaa";
        nodes[1]
            .dht_announce(active_v2_ih, ports[1], true)
            .unwrap();
        std::thread::sleep(Duration::from_millis(700));

        let extra: Vec<String> = ports
            .iter()
            .take(3)
            .map(|p| format!("127.0.0.1:{p}"))
            .collect();

        let shared_node = std::sync::Arc::new(nodes.pop().unwrap());
        let _peer_nodes = nodes;
        let mut threads = Vec::new();
        for ih in [active_v2_ih, active_v2_ih, empty_v2_ih, empty_v2_ih] {
            let n = std::sync::Arc::clone(&shared_node);
            let extra_c = extra.clone();
            let expect_active = ih == active_v2_ih;
            threads.push(std::thread::spawn(move || {
                let res = n
                    .dht_scrape_bep33_blocking(ih, &extra_c, Duration::from_secs(5))
                    .unwrap();
                assert!(
                    res.nodes_responded >= 1,
                    "expected >=1 DHT node response for {ih}, got {res:?}"
                );
                let ones: u32 = res.bfsd.iter().map(|b| b.count_ones()).sum();
                if expect_active {
                    assert!(res.has_bfsd && ones >= 2, "expected active BFsd, got {res:?}");
                } else {
                    assert_eq!(ones, 0, "expected empty BFsd, got {res:?}");
                }
            }));
        }
        for _ in 0..2 {
            let n = std::sync::Arc::clone(&shared_node);
            threads.push(std::thread::spawn(move || {
                let item = n
                    .dht_get_mutable_bep44(&[0x42u8; 32], "raivo-concurrent", Duration::from_millis(600))
                    .unwrap();
                assert!(!item.found);
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
    }
}
