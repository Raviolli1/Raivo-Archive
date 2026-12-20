//! Canonical data schemas and cryptographic primitives shared across all
//! phases of the decentralized digital library stack (Phase 1 curation &
//! container indexing, Phase 2 libtorrent-rasterbar transport, Phase 3 static
//! sharded search, and Phase 4 serverless manifests).

pub mod bep52;
pub mod types;

pub use bep52::{compute_merkle_root, Bep52Hasher, BEP52_BLOCK_SIZE};
pub use types::{
    compute_piece_span, extract_md5_from_path, CompressionFlag, ContainerOffsetRecord,
    ContainerType, FileDigests, MultiHasher, SchemaError, CONTAINER_OFFSET_SCHEMA_VERSION,
};
