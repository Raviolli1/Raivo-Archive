//! `cxx` FFI schema between Rust and C++ `libtorrent-rasterbar` 2.0.

#[allow(clippy::module_inception)]
#[cxx::bridge(namespace = "libtorrent_bridge")]
pub mod ffi {
    #[derive(Debug, Clone)]
    struct SessionConfig {
        listen_interfaces: String,
        outgoing_interfaces: String,
        enable_dht: bool,
        dht_loopback_mode: bool,
        dht_bootstrap_nodes: String,
        enable_lsd: bool,
        enable_upnp: bool,
        enable_natpmp: bool,
        anonymous_mode: bool,
        allow_multiple_connections_per_ip: bool,
        download_rate_limit: i32,
        upload_rate_limit: i32,
        proxy_type: u8,
        proxy_hostname: String,
        proxy_port: u16,
        proxy_username: String,
        proxy_password: String,
        proxy_hostnames: bool,
        proxy_peer_connections: bool,
        proxy_tracker_connections: bool,
        i2p_hostname: String,
        i2p_port: i32,
        i2p_inbound_quantity: i32,
        i2p_outbound_quantity: i32,
        i2p_inbound_length: i32,
        i2p_outbound_length: i32,
        user_agent: String,
    }

    #[derive(Debug, Clone)]
    struct DhtMutableItem {
        found: bool,
        authoritative: bool,
        public_key: Vec<u8>,
        signature: Vec<u8>,
        seq: i64,
        salt: String,
        bencoded_value: Vec<u8>,
    }

    #[derive(Debug, Clone)]
    struct DhtScrapeResult {
        has_bfsd: bool,
        bfsd: Vec<u8>,
        has_bfpe: bool,
        bfpe: Vec<u8>,
        compact_peers_count: u32,
        nodes_queried: u32,
        nodes_responded: u32,
    }

    #[derive(Debug, Clone)]
    struct CreateTorrentOptions {
        source_path: String,
        piece_size: i32,
        v2_only: bool,
        web_seeds: Vec<String>,
        comment: String,
        creator: String,
    }

    #[derive(Debug, Clone)]
    struct CreatedTorrent {
        torrent_bytes: Vec<u8>,
        v1_infohash: String,
        v2_infohash: String,
        piece_length: u32,
        num_pieces: u32,
        total_size: u64,
    }

    #[derive(Debug, Clone)]
    struct AddTorrentOptions {
        save_path: String,
        seed_mode: bool,
        default_dont_download: bool,
        paused: bool,
    }

    #[derive(Debug, Clone)]
    struct TorrentStatusInfo {
        handle_id: i64,
        name: String,
        v1_infohash: String,
        v2_infohash: String,
        state_code: u8,
        is_seeding: bool,
        is_finished: bool,
        has_metadata: bool,
        num_pieces: u32,
        have_pieces: u32,
        piece_length: u32,
        total_size: u64,
        total_wanted: u64,
        total_wanted_done: u64,
        total_payload_download: u64,
        total_payload_upload: u64,
        download_payload_rate: i32,
        upload_payload_rate: i32,
        is_paused: bool,
        num_peers: i32,
        num_seeds: i32,
        error_message: String,
    }

    unsafe extern "C++" {
        include!("bridge.hpp");

        type BridgeSession;

        fn create_session(cfg: &SessionConfig) -> Result<UniquePtr<BridgeSession>>;

        fn listen_port(self: &BridgeSession) -> Result<u16>;

        fn pause_session(self: &BridgeSession) -> Result<()>;
        fn resume_session(self: &BridgeSession) -> Result<()>;
        fn is_session_paused(self: &BridgeSession) -> Result<bool>;
        fn is_i2p_only(self: &BridgeSession) -> bool;
        fn is_proxied(self: &BridgeSession) -> bool;
        fn has_outgoing_interface(self: &BridgeSession) -> bool;
        fn torrent_is_i2p(self: &BridgeSession, handle_id: i64) -> Result<bool>;
        fn pop_i2p_errors(self: &BridgeSession) -> Result<Vec<String>>;

        fn add_torrent_bytes(
            self: &BridgeSession,
            torrent_bytes: &[u8],
            opts: &AddTorrentOptions,
        ) -> Result<i64>;

        fn add_magnet_uri(
            self: &BridgeSession,
            magnet_uri: &str,
            opts: &AddTorrentOptions,
        ) -> Result<i64>;

        fn remove_torrent(
            self: &BridgeSession,
            handle_id: i64,
            delete_files: bool,
        ) -> Result<()>;

        fn pause_torrent(self: &BridgeSession, handle_id: i64) -> Result<()>;

        fn resume_torrent(self: &BridgeSession, handle_id: i64) -> Result<()>;

        fn set_all_piece_priorities(
            self: &BridgeSession,
            handle_id: i64,
            priority: u8,
        ) -> Result<()>;

        fn prioritize_piece_range(
            self: &BridgeSession,
            handle_id: i64,
            start_piece: u32,
            end_piece: u32,
            priority: u8,
        ) -> Result<()>;

        fn have_piece(self: &BridgeSession, handle_id: i64, piece_index: u32) -> Result<bool>;

        fn have_piece_range(
            self: &BridgeSession,
            handle_id: i64,
            start_piece: u32,
            end_piece: u32,
        ) -> Result<bool>;

        fn read_piece_blocking(
            self: &BridgeSession,
            handle_id: i64,
            piece_index: u32,
            timeout_ms: u32,
        ) -> Result<Vec<u8>>;

        fn connect_peer(
            self: &BridgeSession,
            handle_id: i64,
            ip: &str,
            port: u16,
        ) -> Result<()>;

        fn add_url_seed(self: &BridgeSession, handle_id: i64, url: &str) -> Result<()>;

        fn torrent_status(self: &BridgeSession, handle_id: i64) -> Result<TorrentStatusInfo>;

        fn export_torrent_bytes(self: &BridgeSession, handle_id: i64) -> Result<Vec<u8>>;

        fn dht_get_peers_blocking(
            self: &BridgeSession,
            infohash_hex: &str,
            timeout_ms: u32,
        ) -> Result<Vec<String>>;

        fn add_dht_node(self: &BridgeSession, host: &str, port: u16) -> Result<()>;

        fn dht_announce(
            self: &BridgeSession,
            infohash_hex: &str,
            port: u16,
            is_seed: bool,
        ) -> Result<()>;

        fn dht_scrape_bep33_blocking(
            self: &BridgeSession,
            infohash_hex: &str,
            extra_nodes: &[String],
            timeout_ms: u32,
        ) -> Result<DhtScrapeResult>;

        fn dht_put_mutable_bep44(
            self: &BridgeSession,
            public_key: &[u8],
            salt: &str,
            seq: i64,
            bencoded_value: &[u8],
            signature: &[u8],
            timeout_ms: u32,
        ) -> Result<u32>;

        fn dht_get_mutable_bep44(
            self: &BridgeSession,
            public_key: &[u8],
            salt: &str,
            timeout_ms: u32,
        ) -> Result<DhtMutableItem>;

        fn create_torrent_from_path(opts: &CreateTorrentOptions) -> Result<CreatedTorrent>;

        fn libtorrent_version() -> Result<String>;
    }
}

// `BridgeSession` guards all mutable internal maps behind `std::mutex` and `lt::session`
// is thread-safe for all handle and alert operations.
unsafe impl Send for ffi::BridgeSession {}
unsafe impl Sync for ffi::BridgeSession {}
