//! Error types for the Phase 5 `Library@Home` auto-pinning daemon and privacy layer.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PinDaemonError {
    #[error("privacy transport pre-flight check failed (refusing clearnet fallback): {0}")]
    PrivacyPreflightFailed(String),
    #[error("privacy kill-switch tripped; session paused to prevent IP leakage: {0}")]
    KillSwitchTripped(String),
    #[error("I2P SAM v3 protocol error: {0}")]
    I2pSam(String),
    #[error("invalid disk budget '{input}': {reason}")]
    InvalidBudget { input: String, reason: String },
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid torrent or catalog entry: {0}")]
    InvalidCatalog(String),
    #[error("libtorrent error: {0}")]
    Libtorrent(#[from] libtorrent_bridge::BridgeError),
    #[error("torrent metadata error: {0}")]
    Torrent(#[from] container_index::TorrentError),
    #[error("manifest error: {0}")]
    Manifest(#[from] manifest::ManifestError),
    #[error("external seedbox backend error: {0}")]
    ExternalBackend(String),
    #[error("CSPRNG failure: {0}")]
    Rng(String),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
