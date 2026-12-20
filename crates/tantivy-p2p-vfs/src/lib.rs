//! Zero-backend static sharded search VFS for Tantivy (over local, HTTP, or
//! live `libtorrent-rasterbar` 2.0 P2P swarms) plus offline SQLite FTS5 search.

pub mod fetcher;
pub mod manifest;
pub mod schema;
pub mod searcher;
pub mod sqlite_search;
pub mod vfs;

pub use fetcher::{ChunkFetcher, FetchError, HttpChunkFetcher, LibtorrentChunkFetcher, LocalChunkFetcher};
pub use manifest::{
    chunk_disk_path, chunk_rel_path, ChunkedFileEntry, ManifestError, ShardIndexManifest,
    DEFAULT_CHUNK_SIZE, SHARD_MANIFEST_VERSION,
};
pub use schema::{
    CatalogDocument, CatalogSchema, SearchHit, SearchQuery, SearchResponse, TelemetrySnapshot,
};
pub use searcher::{MultiShardSearcher, SearchError};
pub use sqlite_search::{OfflineSqliteSearcher, SqliteSearchError};
pub use vfs::{ChunkedVfsDirectory, VfsTelemetry};
