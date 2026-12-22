//! Raivo Corpus Pack (`.rpk`) & Tier 2 Global Content-Addressed Asset Pool.
//!
//! Turns canonical `.rbk` books into **piece-aligned seekable solid packs (`.rpk`)**:
//! - **Locality sorting**: orders every shard by `(language, domain, author, work_cluster_id, simhash)`
//!   so sibling editions, series, and same-author works sit strictly adjacent.
//! - **Intra-frame edition-delta coding**: stores each canonical base `.rbk` once and subsequent
//!   sibling editions as tiny structural [`canonical_ir::EditionDelta`] patches inside the same
//!   piece-aligned frame (zero extra network round-trips!).
//! - **Per-shard `ZstdDictV1` dictionary training**: trains a compact domain dictionary embedded
//!   in Piece 0 (`dict_sha256` verified).
//! - **BitTorrent piece-aligned seekable frames**: aligns every `RPF1` solid frame to exact
//!   piece boundaries (`intra_piece_offset == 0`) with an $O(1)$ tail-seekable compressed footer index.
//! - **Global Tier 2 Asset Pool**: SHA-256 content-addressed deduplication for covers, figures, and SVGs.

pub mod asset_pool;
pub mod codec;
pub mod dict;
pub mod error;
pub mod pack;

pub use asset_pool::{AssetPoolStats, GlobalAssetPool};
pub use codec::{
    canonical_dict_codec_id, CodecRegistry, CorpusCodec, NeuralAnsCodec, ZstdDictCodec,
    ZstdSolidCodec,
};
pub use dict::{
    train_domain_dictionary, train_immutable_domain_dictionary, TrainedDictionary,
    DEFAULT_IMMUTABLE_DICT_BYTES, MAX_IMMUTABLE_DICT_BYTES,
};
pub use error::CorpusPackError;
pub use pack::{
    build_rpk_bytes, build_rpk_bytes_with_policy, build_rpk_file, build_rpk_file_with_policy,
    reconstruct_rbk_from_rpk_frame, reconstruct_rbk_from_rpk_frame_with_codecs,
    write_dictionary_file, ExternalCodecDict, ExternalNeuralCodec, NeuralFallbackPolicy,
    RpkBuildOptions, RpkBuildReport, RpkReader, DEFAULT_MAX_BOOKS_PER_FRAME,
    DEFAULT_MAX_DICT_BYTES, DEFAULT_RPK_PIECE_LENGTH,
};
