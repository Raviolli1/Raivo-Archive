//! Error types for the Stage B bit-exact integer `NeuralAns` codec (`neural-codec`).

use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum NeuralCodecError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid .rnlm model binary: {0}")]
    InvalidModel(String),
    #[error("invalid RNS1/RNS2 neural bitstream: {0}")]
    InvalidBitstream(String),
    #[error("invalid neural codec configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid tokenizer vocabulary or token ID: {0}")]
    InvalidTokenizer(String),
    #[error("model SHA-256 integrity mismatch: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("rANS bitstream verification failed: {0}")]
    RansIntegrity(String),
    #[error("chunk index {chunk_index} out of bounds for RNS stream with {chunk_count} chunks")]
    ChunkOutOfBounds { chunk_index: usize, chunk_count: usize },
}
