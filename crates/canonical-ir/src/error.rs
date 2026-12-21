//! Error types for the Raivo Canonical Book IR (`.rbook`) crate.

use std::io;

use container_index::ZipScanError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CanonicalError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("container/ZIP parse error: {0}")]
    Container(#[from] ZipScanError),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("canonical CBOR error: {0}")]
    Cbor(String),
    #[error("invalid .rbook framing: {0}")]
    InvalidFrame(String),
    #[error("SHA-256 integrity mismatch: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("book ingestion error: {0}")]
    Ingest(String),
    #[error("unsupported format '{0}'")]
    UnsupportedFormat(String),
    #[error("edition delta reconstruction error: {0}")]
    Delta(String),
}
