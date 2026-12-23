//! Zero-backend static sharded search VFS for Tantivy (over local, HTTP, or
//! live `libtorrent-rasterbar` 2.0 P2P swarms) plus offline SQLite FTS5 search.

pub mod fetcher;
pub mod manifest;
pub mod schema;
pub mod searcher;
pub mod sqlite_search;
pub mod tokenizer;
pub mod vfs;

pub use fetcher::{ChunkFetcher, FetchError, HttpChunkFetcher, LibtorrentChunkFetcher, LocalChunkFetcher};
pub use manifest::{
    chunk_disk_path, chunk_rel_path, is_safe_shard_id, is_valid_sha256_hex, try_chunk_disk_path,
    try_chunk_rel_path, ChunkedFileEntry, ManifestError, ShardIndexManifest, DEFAULT_CHUNK_SIZE,
    MAX_CHUNK_SIZE, SHARD_MANIFEST_VERSION,
};
pub use schema::{
    compare_catalog_docs, CatalogDocument, CatalogSchema, FacetBucket, SearchHit, SearchQuery,
    SearchResponse, SearchSort, TelemetrySnapshot,
};
pub use searcher::{MultiShardSearcher, SearchError};
pub use sqlite_search::{OfflineSqliteSearcher, SqliteSearchError};
pub use tokenizer::{
    build_multilingual_analyzer, contains_cjk, is_cjk_char, language_code_variants,
    normalize_language_code, register_multilingual_tokenizer, tokenize_multilingual,
    MULTILINGUAL_TOKENIZER_NAME,
};
pub use vfs::{ChunkedVfsDirectory, VfsTelemetry};
