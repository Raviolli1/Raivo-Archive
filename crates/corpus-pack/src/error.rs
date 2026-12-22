//! Error types for the Raivo Corpus Pack (`.rpk`) & Tier 2 Asset Pool crate.

use std::io;

use canonical_ir::CanonicalError;
use container_index::RpkError;
use neural_codec::NeuralCodecError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CorpusPackError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("canonical IR error: {0}")]
    Canonical(#[from] CanonicalError),
    #[error("RPK wire format error: {0}")]
    Rpk(#[from] RpkError),
    #[error("Stage B neural codec error: {0}")]
    Neural(#[from] NeuralCodecError),
    #[error("SQLite asset index error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid pack build parameter: {0}")]
    InvalidConfig(String),
    #[error("book not found in .rpk pack: '{0}'")]
    BookNotFound(String),
    #[error("integrity mismatch: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("pluggable codec '{codec}' (artifact {artifact_sha256}) is not installed locally")]
    CodecNotInstalled {
        codec: String,
        artifact_sha256: String,
    },
}
