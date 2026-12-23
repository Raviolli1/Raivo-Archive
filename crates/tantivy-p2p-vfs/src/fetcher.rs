//! Pluggable content-addressed chunk fetchers backing [`crate::vfs::ChunkedVfsDirectory`]:
//! - [`LocalChunkFetcher`]: Direct read from an on-disk `chunks/` tree.
//! - [`HttpChunkFetcher`]: Lightweight HTTP/1.1 `GET` fetcher for dumb static mirrors/IPFS gateways.
//! - [`LibtorrentChunkFetcher`]: Live P2P range-fetching over `libtorrent-rasterbar` 2.0
//!   that prioritizes **strictly** the 1–2 torrent pieces overlapping the requested `128 KiB`
//!   Tantivy chunk, enabling zero-backend search directly over a BitTorrent swarm!

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archive_schema::compute_piece_span;
use container_index::TorrentMeta;
use libtorrent_bridge::{priority, BridgeError, LibtorrentSession};
use thiserror::Error;
use tracing::{debug, warn};

use crate::manifest::{is_valid_sha256_hex, try_chunk_disk_path, try_chunk_rel_path};

/// Hard safety cap on a single downloaded search index chunk (`16 MiB`) to prevent OOM DoS
/// from untrusted mirrors. Normal Tantivy VFS chunks are `128 KiB`.
pub const MAX_CHUNK_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("I/O error fetching chunk '{chunk}': {source}")]
    Io {
        chunk: String,
        #[source]
        source: io::Error,
    },
    #[error("invalid chunk SHA-256 digest '{0}' (expected 64 ASCII hex chars)")]
    InvalidChunkDigest(String),
    #[error("chunk '{0}' not found in backing store")]
    NotFound(String),
    #[error("HTTP status {status} fetching chunk '{chunk}' from '{url}'")]
    HttpStatus {
        chunk: String,
        url: String,
        status: u16,
    },
    #[error("invalid HTTP URL '{0}': {1}")]
    InvalidUrl(String, &'static str),
    #[error("libtorrent error fetching chunk '{chunk}': {source}")]
    Libtorrent {
        chunk: String,
        #[source]
        source: BridgeError,
    },
    #[error("torrent metadata error: {0}")]
    TorrentMeta(#[from] container_index::TorrentError),
}

/// Source abstraction fetching raw bytes for a single content-addressed `128 KiB` chunk.
pub trait ChunkFetcher: fmt::Debug + Send + Sync + 'static {
    fn fetch_chunk(&self, chunk_sha256: &str) -> Result<Vec<u8>, FetchError>;
}

/// Reads chunks directly from `<root>/chunks/<ab>/<cd>/<sha256>`.
#[derive(Debug, Clone)]
pub struct LocalChunkFetcher {
    root: PathBuf,
}

impl LocalChunkFetcher {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
        }
    }
}

impl ChunkFetcher for LocalChunkFetcher {
    fn fetch_chunk(&self, chunk_sha256: &str) -> Result<Vec<u8>, FetchError> {
        let path = try_chunk_disk_path(&self.root, chunk_sha256)
            .map_err(|_| FetchError::InvalidChunkDigest(chunk_sha256.to_owned()))?;
        let meta = fs::symlink_metadata(&path)
            .map_err(|_| FetchError::NotFound(chunk_sha256.to_string()))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(FetchError::NotFound(chunk_sha256.to_string()));
        }
        let canon_root = fs::canonicalize(&self.root).map_err(|source| FetchError::Io {
            chunk: chunk_sha256.to_string(),
            source,
        })?;
        let canon_path = fs::canonicalize(&path).map_err(|source| FetchError::Io {
            chunk: chunk_sha256.to_string(),
            source,
        })?;
        if !canon_path.starts_with(&canon_root) {
            return Err(FetchError::InvalidChunkDigest(chunk_sha256.to_owned()));
        }
        fs::read(&canon_path).map_err(|source| FetchError::Io {
            chunk: chunk_sha256.to_string(),
            source,
        })
    }
}

/// Pooled HTTP/HTTPS/Tor-`.onion` fetcher pulling static content-addressed chunks from one or
/// more dumb static mirrors, GitHub Pages, object storage buckets, or IPFS HTTP gateways
/// (`GET <base_url>/chunks/<ab>/<cd>/<sha256>`).
///
/// Safety invariant: `.onion` hosts are strictly rejected unless a `SOCKS5h` proxy is configured,
/// preventing any accidental clearnet DNS resolution.
#[derive(Clone)]
pub struct HttpChunkFetcher {
    base_urls: Vec<String>,
    socks5_proxy: Option<String>,
    client: reqwest::blocking::Client,
    max_chunk_bytes: usize,
}

fn redact_proxy_url(raw: &str) -> String {
    if let Some((scheme, rest)) = raw.split_once("://") {
        if let Some((_userinfo, host_part)) = rest.rsplit_once('@') {
            return format!("{scheme}://***@{host_part}");
        }
    }
    raw.to_owned()
}

impl fmt::Debug for HttpChunkFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_proxy = self.socks5_proxy.as_deref().map(redact_proxy_url);
        f.debug_struct("HttpChunkFetcher")
            .field("base_urls", &self.base_urls)
            .field("socks5_proxy", &redacted_proxy)
            .field("max_chunk_bytes", &self.max_chunk_bytes)
            .finish()
    }
}

impl HttpChunkFetcher {
    /// Creates a pooled HTTP/HTTPS chunk fetcher for `http://...` or `https://...`.
    pub fn new(base_url: &str, timeout: Duration) -> Result<Self, FetchError> {
        Self::with_proxy(base_url, None, timeout)
    }

    /// Creates a pooled HTTP/HTTPS chunk fetcher with an optional `SOCKS5h` proxy (`host:port`
    /// or `socks5h://host:port`) required for Tor `.onion` mirrors.
    pub fn with_proxy(
        base_url: &str,
        socks5_proxy: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, FetchError> {
        Self::with_mirrors(vec![base_url.to_owned()], socks5_proxy, timeout)
    }

    /// Creates a pooled HTTP/HTTPS chunk fetcher that tries multiple mirrors in order on failure.
    pub fn with_mirrors(
        base_urls: Vec<String>,
        socks5_proxy: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, FetchError> {
        if base_urls.is_empty() {
            return Err(FetchError::InvalidUrl(
                String::new(),
                "at least one mirror base URL is required",
            ));
        }

        let normalized_proxy = socks5_proxy
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| {
                if p.contains("://") {
                    p.to_owned()
                } else {
                    format!("socks5h://{p}")
                }
            });

        let mut normalized_urls = Vec::with_capacity(base_urls.len());
        for raw in base_urls {
            let trimmed = raw.trim();
            let rest = if let Some(r) = trimmed.strip_prefix("https://") {
                r
            } else if let Some(r) = trimmed.strip_prefix("http://") {
                r
            } else {
                return Err(FetchError::InvalidUrl(
                    trimmed.to_owned(),
                    "expected http:// or https:// scheme",
                ));
            };

            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            let host = extract_authority_host(authority, trimmed)?;
            if host.is_empty() {
                return Err(FetchError::InvalidUrl(trimmed.to_owned(), "empty host"));
            }
            if host.to_ascii_lowercase().ends_with(".onion") && normalized_proxy.is_none() {
                return Err(FetchError::InvalidUrl(
                    trimmed.to_owned(),
                    "refusing .onion mirror without a SOCKS5h proxy (DNS leak protection)",
                ));
            }
            normalized_urls.push(trimmed.trim_end_matches('/').to_owned());
        }

        let mut builder = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .user_agent("raivo-archive-vfs/0.3");
        if let Some(ref proxy_url) = normalized_proxy {
            let proxy = reqwest::Proxy::all(proxy_url).map_err(|_| {
                FetchError::InvalidUrl(
                    redact_proxy_url(proxy_url),
                    "invalid SOCKS5h proxy address",
                )
            })?;
            builder = builder.proxy(proxy);
        }
        let client = builder.build().map_err(|e| FetchError::Io {
            chunk: "<init>".into(),
            source: io::Error::other(format!("failed building HTTP chunk client: {e}")),
        })?;

        Ok(Self {
            base_urls: normalized_urls,
            socks5_proxy: normalized_proxy,
            client,
            max_chunk_bytes: MAX_CHUNK_DOWNLOAD_BYTES,
        })
    }

    pub fn base_urls(&self) -> &[String] {
        &self.base_urls
    }
}

fn extract_authority_host<'a>(authority: &'a str, full_url: &str) -> Result<&'a str, FetchError> {
    if authority.starts_with('[') {
        let end = authority
            .find(']')
            .ok_or_else(|| FetchError::InvalidUrl(full_url.to_owned(), "unclosed IPv6 host"))?;
        if let Some(port_part) = authority[end + 1..].strip_prefix(':') {
            port_part
                .parse::<u16>()
                .map_err(|_| FetchError::InvalidUrl(full_url.to_owned(), "invalid port"))?;
        }
        Ok(&authority[1..end])
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        p.parse::<u16>()
            .map_err(|_| FetchError::InvalidUrl(full_url.to_owned(), "invalid port"))?;
        Ok(h)
    } else {
        Ok(authority)
    }
}

impl ChunkFetcher for HttpChunkFetcher {
    fn fetch_chunk(&self, chunk_sha256: &str) -> Result<Vec<u8>, FetchError> {
        let rel = try_chunk_rel_path(chunk_sha256)
            .map_err(|_| FetchError::InvalidChunkDigest(chunk_sha256.to_owned()))?;
        let mut last_err: Option<FetchError> = None;

        for base in &self.base_urls {
            let url = format!("{base}/{rel}");
            match self.client.get(&url).send() {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if status == 404 {
                        last_err = Some(FetchError::NotFound(chunk_sha256.to_string()));
                        continue;
                    }
                    if !resp.status().is_success() {
                        last_err = Some(FetchError::HttpStatus {
                            chunk: chunk_sha256.to_string(),
                            url,
                            status,
                        });
                        continue;
                    }
                    let mut buf = Vec::new();
                    let mut limited = resp.take((self.max_chunk_bytes + 1) as u64);
                    match limited.read_to_end(&mut buf) {
                        Ok(_) if buf.len() > self.max_chunk_bytes => {
                            last_err = Some(FetchError::Io {
                                chunk: chunk_sha256.to_string(),
                                source: io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!(
                                        "chunk exceeded maximum allowed size of {} bytes",
                                        self.max_chunk_bytes
                                    ),
                                ),
                            });
                        }
                        Ok(_) => return Ok(buf),
                        Err(source) => {
                            last_err = Some(FetchError::Io {
                                chunk: chunk_sha256.to_string(),
                                source,
                            });
                        }
                    }
                }
                Err(err) => {
                    warn!(chunk = %chunk_sha256, url = %url, %err, "mirror chunk fetch failed");
                    last_err = Some(FetchError::Io {
                        chunk: chunk_sha256.to_string(),
                        source: io::Error::other(err.to_string()),
                    });
                }
            }
        }

        Err(last_err.unwrap_or_else(|| FetchError::NotFound(chunk_sha256.to_string())))
    }
}

#[derive(Debug, Clone)]
struct ChunkTorrentLocation {
    start_piece: u32,
    end_piece: u32,
    intra_piece_offset: u32,
    byte_length: u64,
}

/// Live P2P chunk fetcher backed by `libtorrent-rasterbar` 2.0!
///
/// Opens the `.torrent` packaging `chunks/` in `default_dont_download = true` mode
/// (fetching **0 bytes** on startup). Whenever Tantivy requests a byte range,
/// `fetch_chunk()` prioritizes **strictly** the 1–2 torrent pieces overlapping that
/// exact `128 KiB` chunk, downloads only those pieces from swarm peers, reads them
/// via `read_piece_blocking`, and slices out the exact chunk bytes.
pub struct LibtorrentChunkFetcher {
    session: Arc<LibtorrentSession>,
    handle_id: i64,
    chunk_map: HashMap<String, ChunkTorrentLocation>,
    peers: Vec<SocketAddr>,
    timeout: Duration,
    fetch_lock: Mutex<()>,
}

impl fmt::Debug for LibtorrentChunkFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LibtorrentChunkFetcher")
            .field("handle_id", &self.handle_id)
            .field("indexed_chunks", &self.chunk_map.len())
            .field("peers", &self.peers)
            .finish()
    }
}

impl LibtorrentChunkFetcher {
    /// Initializes a live P2P chunk fetcher for a shard `.torrent` file.
    pub fn open(
        session: Arc<LibtorrentSession>,
        shard_torrent_bytes: &[u8],
        stage_dir: &Path,
        peers: Vec<SocketAddr>,
        timeout: Duration,
    ) -> Result<Self, FetchError> {
        let meta = TorrentMeta::from_bytes(shard_torrent_bytes)?;
        if meta.piece_length == 0 {
            return Err(FetchError::InvalidUrl(
                "<torrent>".into(),
                "torrent piece_length must be > 0",
            ));
        }
        let mut chunk_map = HashMap::new();

        for file in meta.real_files() {
            // Match paths ending in `<64-hex-sha256>` (e.g. `ab/cd/<sha256>` or `chunks/ab/cd/<sha256>`).
            let fname = file.path.rsplit('/').next().unwrap_or(&file.path);
            if fname.len() == 64 && fname.bytes().all(|b| b.is_ascii_hexdigit()) {
                let (start_piece, end_piece, intra_piece_offset) =
                    compute_piece_span(file.v1_offset, file.length, meta.piece_length);
                chunk_map.insert(
                    fname.to_ascii_lowercase(),
                    ChunkTorrentLocation {
                        start_piece,
                        end_piece,
                        intra_piece_offset,
                        byte_length: file.length,
                    },
                );
            }
        }

        let handle_id = session
            .add_torrent_bytes(shard_torrent_bytes, stage_dir, false, true, false)
            .map_err(|source| FetchError::Libtorrent {
                chunk: "<init>".into(),
                source,
            })?;

        Ok(Self {
            session,
            handle_id,
            chunk_map,
            peers,
            timeout,
            fetch_lock: Mutex::new(()),
        })
    }

    pub fn handle_id(&self) -> i64 {
        self.handle_id
    }

    /// Returns how many torrent pieces have actually been downloaded by `libtorrent` so far.
    pub fn downloaded_pieces_count(&self) -> Result<u32, FetchError> {
        let st = self
            .session
            .status(self.handle_id)
            .map_err(|source| FetchError::Libtorrent {
                chunk: "<status>".into(),
                source,
            })?;
        Ok(st.have_pieces)
    }
}

impl Drop for LibtorrentChunkFetcher {
    fn drop(&mut self) {
        // Release the libtorrent handle cleanly without deleting caller-managed staging files.
        let _ = self.session.remove_torrent(self.handle_id, false);
    }
}

impl ChunkFetcher for LibtorrentChunkFetcher {
    fn fetch_chunk(&self, chunk_sha256: &str) -> Result<Vec<u8>, FetchError> {
        if !is_valid_sha256_hex(chunk_sha256) {
            return Err(FetchError::InvalidChunkDigest(chunk_sha256.to_owned()));
        }
        let key = chunk_sha256.to_ascii_lowercase();
        let loc = self
            .chunk_map
            .get(&key)
            .ok_or_else(|| FetchError::NotFound(chunk_sha256.to_string()))?;

        if loc.byte_length > MAX_CHUNK_DOWNLOAD_BYTES as u64 {
            return Err(FetchError::Io {
                chunk: key,
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "chunk byte_length {} exceeds safety cap {}",
                        loc.byte_length, MAX_CHUNK_DOWNLOAD_BYTES
                    ),
                ),
            });
        }
        let len = usize::try_from(loc.byte_length).map_err(|_| FetchError::Io {
            chunk: key.clone(),
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                format!("chunk byte_length {} overflows usize", loc.byte_length),
            ),
        })?;

        let _guard = self.fetch_lock.lock().unwrap();
        debug!(
            chunk = %key,
            pieces = ?(loc.start_piece..=loc.end_piece),
            "prioritizing P2P shard chunk pieces in libtorrent-rasterbar"
        );

        self.session
            .prioritize_piece_range(self.handle_id, loc.start_piece, loc.end_piece, priority::TOP)
            .map_err(|source| FetchError::Libtorrent {
                chunk: key.clone(),
                source,
            })?;

        let need_connect = self
            .session
            .status(self.handle_id)
            .map(|st| st.num_peers == 0)
            .unwrap_or(true);
        if need_connect {
            for peer in &self.peers {
                let _ = self
                    .session
                    .connect_peer(self.handle_id, &peer.ip().to_string(), peer.port());
            }
        }

        self.session
            .wait_for_piece_range(self.handle_id, loc.start_piece, loc.end_piece, self.timeout)
            .map_err(|source| FetchError::Libtorrent {
                chunk: key.clone(),
                source,
            })?;

        let mut combined = Vec::new();
        for p in loc.start_piece..=loc.end_piece {
            let piece_bytes = self
                .session
                .read_piece_blocking(self.handle_id, p, self.timeout)
                .map_err(|source| FetchError::Libtorrent {
                    chunk: key.clone(),
                    source,
                })?;
            combined.extend_from_slice(&piece_bytes);
        }

        let start = loc.intra_piece_offset as usize;
        let end = start.checked_add(len).ok_or_else(|| FetchError::Io {
            chunk: key.clone(),
            source: io::Error::new(io::ErrorKind::InvalidData, "chunk slice offset overflow"),
        })?;
        if end > combined.len() {
            return Err(FetchError::Io {
                chunk: key,
                source: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("chunk slice {start}..{end} out of range ({})", combined.len()),
                ),
            });
        }
        Ok(combined[start..end].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn http_chunk_fetcher_validates_https_and_guards_onion_dns() {
        let https = HttpChunkFetcher::new(
            "https://raviolli1.github.io/Raivo-Archive/catalog/",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            https.base_urls(),
            &["https://raviolli1.github.io/Raivo-Archive/catalog"]
        );

        let err_onion = HttpChunkFetcher::new(
            "http://examplelibraryonionaddressv3.onion/catalog",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(matches!(err_onion, FetchError::InvalidUrl(_, _)));

        let ok_onion = HttpChunkFetcher::with_proxy(
            "http://examplelibraryonionaddressv3.onion/catalog",
            Some("127.0.0.1:9050"),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            ok_onion.base_urls(),
            &["http://examplelibraryonionaddressv3.onion/catalog"]
        );

        assert!(HttpChunkFetcher::new("ftp://example.org/catalog", Duration::from_secs(5)).is_err());
    }

    #[test]
    fn http_chunk_fetcher_falls_over_across_mirrors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_hash = "a".repeat(64);
        let payload = b"verified-chunk-bytes-over-failover".to_vec();
        let payload_clone = payload.clone();

        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 1024];
                let n = stream.read(&mut req_buf).unwrap();
                let req = String::from_utf8_lossy(&req_buf[..n]);
                if req.starts_with("GET /bad/") {
                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_clone.len()
                    );
                    stream.write_all(header.as_bytes()).unwrap();
                    stream.write_all(&payload_clone).unwrap();
                }
            }
        });

        let fetcher = HttpChunkFetcher::with_mirrors(
            vec![
                format!("http://{addr}/bad"),
                format!("http://{addr}/good"),
            ],
            None,
            Duration::from_secs(5),
        )
        .unwrap();

        let got = fetcher.fetch_chunk(&expected_hash).unwrap();
        assert_eq!(got, payload);
        server.join().unwrap();
    }

    #[test]
    fn libtorrent_chunk_fetcher_drop_removes_torrent_handle() {
        let dir = tempfile::tempdir().unwrap();
        let src_file = dir.path().join(format!("{}.bin", "b".repeat(64)));
        fs::write(&src_file, vec![42u8; 4096]).unwrap();
        let created = libtorrent_bridge::create_torrent(
            &src_file,
            16_384,
            true,
            Vec::new(),
            "test-vfs-drop",
        )
        .unwrap();

        let session = Arc::new(
            LibtorrentSession::new(&libtorrent_bridge::loopback_session_config()).unwrap(),
        );
        let stage_dir = dir.path().join("stage");
        fs::create_dir_all(&stage_dir).unwrap();

        let hid = {
            let fetcher = LibtorrentChunkFetcher::open(
                Arc::clone(&session),
                &created.torrent_bytes,
                &stage_dir,
                Vec::new(),
                Duration::from_secs(2),
            )
            .unwrap();
            let id = fetcher.handle_id();
            assert!(session.status(id).is_ok(), "handle must exist while fetcher is alive");
            id
        };

        assert!(
            session.status(hid).is_err(),
            "handle must be removed from session when LibtorrentChunkFetcher is dropped"
        );
    }
}

