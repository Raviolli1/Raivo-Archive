//! Error types for Phase 4 serverless naming, signing, verification, and federation.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("invalid public key: {0}")]
    InvalidPublicKey(String),
    #[error("invalid secret key: {0}")]
    InvalidSecretKey(String),
    #[error("invalid signature encoding: {0}")]
    InvalidSignatureEncoding(String),
    #[error("cryptographic signature verification failed for signer {signer}: {reason}")]
    InvalidSignature { signer: String, reason: String },
    #[error("duplicate signature from signer {0} rejected")]
    DuplicateSigner(String),
    #[error("insufficient quorum: got {valid} authorized valid signature(s), need {required}")]
    InsufficientQuorum { valid: usize, required: usize },
    #[error("unauthorized signer {0} is not permitted by governance policy")]
    UnauthorizedSigner(String),
    #[error("invalid governance policy: {0}")]
    InvalidGovernancePolicy(String),
    #[error("curator alias '{alias}' is already pinned to {existing_curator_id} and cannot be overwritten by {incoming_curator_id}")]
    AliasCollision {
        alias: String,
        existing_curator_id: String,
        incoming_curator_id: String,
    },
    #[error("unsupported manifest schema version {0}")]
    UnsupportedSchemaVersion(u32),
    #[error("invalid manifest field '{field}': {reason}")]
    InvalidManifestField { field: &'static str, reason: String },
    #[error("anti-rollback violation: received sequence {received} < minimum allowed {min_expected}")]
    RollbackDetected { received: u64, min_expected: u64 },
    #[error("BEP 44 payload exceeds 1000-byte DHT limit ({size} bytes)")]
    Bep44PayloadTooLarge { size: usize },
    #[error("BEP 44 salt exceeds 64-byte DHT limit ({size} bytes)")]
    Bep44SaltTooLong { size: usize },
    #[error("BEP 44 decode error: {0}")]
    Bep44Decode(String),
    #[error("z-base-32 decode error: {0}")]
    ZBase32(String),
    #[error("CSPRNG failure: {0}")]
    Rng(String),
    #[error("transport '{transport}' failed: {message}")]
    Transport { transport: String, message: String },
    #[error("no verified manifest could be resolved from any configured transport")]
    Unresolvable,
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("libtorrent error: {0}")]
    Libtorrent(#[from] libtorrent_bridge::BridgeError),
    #[error("search error: {0}")]
    Search(#[from] tantivy_p2p_vfs::SearchError),
}
