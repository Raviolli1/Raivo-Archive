//! Pluggable content-addressed chunk fetchers backing [`crate::vfs::ChunkedVfsDirectory`]:
//! - [`LocalChunkFetcher`]: Direct read from an on-disk `chunks/` tree.
//! - [`HttpChunkFetcher`]: Lightweight HTTP/1.1 `GET` fetcher for dumb static mirrors/IPFS gateways.
//! - [`LibtorrentChunkFetcher`]: Live P2P range-fetching over `libtorrent-rasterbar` 2.0
//!   that prioritizes **strictly** the 1–2 torrent pieces overlapping the requested `128 KiB`
//!   Tantivy chunk, enabling zero-backend search directly over a BitTorrent swarm!

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archive_schema::compute_piece_span;
use container_index::TorrentMeta;
use libtorrent_bridge::{priority, BridgeError, LibtorrentSession};
use thiserror::Error;
use tracing::debug;

use crate::manifest::{chunk_disk_path, chunk_rel_path};

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("I/O error fetching chunk '{chunk}': {source}")]
    Io {
        chunk: String,
        #[source]
        source: io::Error,
    },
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
        let path = chunk_disk_path(&self.root, chunk_sha256);
        if !path.is_file() {
            return Err(FetchError::NotFound(chunk_sha256.to_string()));
        }
        fs::read(&path).map_err(|source| FetchError::Io {
            chunk: chunk_sha256.to_string(),
            source,
        })
    }
}

/// Lightweight HTTP/1.1 fetcher pulling static content-addressed chunks from any
/// dumb static HTTP server, object storage bucket, or local IPFS HTTP gateway
/// (`GET <base_url>/chunks/<ab>/<cd>/<sha256>`).
#[derive(Debug, Clone)]
pub struct HttpChunkFetcher {
    host: String,
    port: u16,
    base_path: String,
    timeout: Duration,
}

impl HttpChunkFetcher {
    /// Creates a new HTTP/1.1 fetcher for `http://host[:port][/prefix]`.
    pub fn new(base_url: &str, timeout: Duration) -> Result<Self, FetchError> {
        let stripped = base_url
            .strip_prefix("http://")
            .ok_or_else(|| FetchError::InvalidUrl(base_url.into(), "expected http:// scheme"))?;
        let (authority, path_part) = match stripped.find('/') {
            Some(idx) => (&stripped[..idx], &stripped[idx..]),
            None => (stripped, ""),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => {
                let port: u16 = p
                    .parse()
                    .map_err(|_| FetchError::InvalidUrl(base_url.into(), "invalid port"))?;
                (h.to_string(), port)
            }
            None => (authority.to_string(), 80),
        };
        if host.is_empty() {
            return Err(FetchError::InvalidUrl(base_url.into(), "empty host"));
        }
        let base_path = path_part.trim_end_matches('/').to_string();
        Ok(Self {
            host,
            port,
            base_path,
            timeout,
        })
    }
}

impl ChunkFetcher for HttpChunkFetcher {
    fn fetch_chunk(&self, chunk_sha256: &str) -> Result<Vec<u8>, FetchError> {
        let rel = chunk_rel_path(chunk_sha256);
        let req_path = if self.base_path.is_empty() {
            format!("/{rel}")
        } else {
            format!("{}/{rel}", self.base_path)
        };
        let addr_str = format!("{}:{}", self.host, self.port);
        let mut addrs = addr_str.to_socket_addrs().map_err(|source| FetchError::Io {
            chunk: chunk_sha256.to_string(),
            source,
        })?;
        let addr = addrs.next().ok_or_else(|| FetchError::Io {
            chunk: chunk_sha256.to_string(),
            source: io::Error::new(io::ErrorKind::NotFound, "could not resolve HTTP host"),
        })?;

        let mut stream = TcpStream::connect_timeout(&addr, self.timeout).map_err(|source| {
            FetchError::Io {
                chunk: chunk_sha256.to_string(),
                source,
            }
        })?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|source| FetchError::Io {
                chunk: chunk_sha256.to_string(),
                source,
            })?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|source| FetchError::Io {
                chunk: chunk_sha256.to_string(),
                source,
            })?;

        let request = format!(
            "GET {req_path} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nUser-Agent: decentralized-library-vfs/0.1\r\n\r\n",
            self.host, self.port
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|source| FetchError::Io {
                chunk: chunk_sha256.to_string(),
                source,
            })?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|source| FetchError::Io {
                chunk: chunk_sha256.to_string(),
                source,
            })?;

        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| FetchError::Io {
                chunk: chunk_sha256.to_string(),
                source: io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"),
            })?;
        let header_text = String::from_utf8_lossy(&raw[..header_end]);
        let status_line = header_text.lines().next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if status == 404 {
            return Err(FetchError::NotFound(chunk_sha256.to_string()));
        }
        if status != 200 {
            return Err(FetchError::HttpStatus {
                chunk: chunk_sha256.to_string(),
                url: format!("http://{}:{}{}", self.host, self.port, req_path),
                status,
            });
        }
        Ok(raw[header_end + 4..].to_vec())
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

impl ChunkFetcher for LibtorrentChunkFetcher {
    fn fetch_chunk(&self, chunk_sha256: &str) -> Result<Vec<u8>, FetchError> {
        let key = chunk_sha256.to_ascii_lowercase();
        let loc = self
            .chunk_map
            .get(&key)
            .ok_or_else(|| FetchError::NotFound(chunk_sha256.to_string()))?;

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
        let end = start + loc.byte_length as usize;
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
