//! Error types for the Phase 6 pure native `reader-core` desktop/mobile engine.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ReaderCoreError {
    #[error("book not found in local cache: {0}")]
    BookNotFound(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("EPUB parsing error: {0}")]
    EpubParse(String),
    #[error("Wi-Fi sync server error: {0}")]
    WifiSync(String),
    #[error("download failed: {0}")]
    DownloadFailed(String),
    #[error("manifest / governance error: {0}")]
    Manifest(#[from] manifest::ManifestError),
    #[error("search error: {0}")]
    Search(#[from] tantivy_p2p_vfs::SearchError),
    #[error("offline SQLite search error: {0}")]
    OfflineSearch(#[from] tantivy_p2p_vfs::SqliteSearchError),
    #[error("shard manifest error: {0}")]
    ShardManifest(#[from] tantivy_p2p_vfs::ManifestError),
    #[error("libtorrent error: {0}")]
    Libtorrent(#[from] libtorrent_bridge::BridgeError),
    #[error("hybrid slicer error: {0}")]
    Slicer(#[from] bt_slicer::ClientError),
    #[error("privacy / pin-daemon error: {0}")]
    Privacy(#[from] pin_daemon::PinDaemonError),
    #[error("container index error: {0}")]
    Container(#[from] container_index::zip::ZipScanError),
    #[error("RPK pack error: {0}")]
    Rpk(#[from] container_index::RpkError),
    #[error("canonical book (.rbk) error: {0}")]
    Canonical(#[from] canonical_ir::CanonicalError),
    #[error("corpus pack (.rpk) error: {0}")]
    CorpusPack(#[from] corpus_pack::CorpusPackError),
    #[error("neural codec (.rnlm) error: {0}")]
    NeuralCodec(#[from] neural_codec::NeuralCodecError),
    #[error("CAS storage error: {0}")]
    Cas(#[from] bt_slicer::CasError),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
