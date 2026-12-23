//! Phase 5: `Library@Home` Auto-Pinning Daemon & Privacy Layer.
//!
//! Keeps the decentralized digital library's long tail alive automatically across
//! uncoordinated volunteers without exposing archival seeders' home IPs:
//! - [`privacy`]: Native I2P SAM v3.1 client, SOCKS5 probe, Linux WireGuard/VPN interface
//!   probe, and fail-closed [`KillSwitchSupervisor`].
//! - [`bep33`]: `BEP 33` 256-byte Bloom-filter cardinality estimator (`BFsd` / `BFpe`)
//!   and live `libtorrent-rasterbar` 2.0 [`LibtorrentBep33Scraper`].
//! - [`balancer`]: Anti-stampede randomized [`WeightedRarityBalancer`] and human byte-budget parser.
//! - [`daemon`]: Headless [`PinDaemon`] orchestrating `BEP 33` scraping, budget-enforced
//!   rebalancing, atomic `pin_state.json` persistence, and live seeding.

pub mod balancer;
pub mod bep33;
pub mod curator_source;
pub mod daemon;
pub mod error;
pub mod external;
pub mod http_auth;
pub mod privacy;
pub mod tracker_source;

pub use balancer::{
    parse_byte_budget, BalancerConfig, EvictionDecision, PinDecision, PinnedShardSnapshot,
    RebalancePlan, ShardTier, SwarmCandidate, WeightedRarityBalancer,
};
pub use bep33::{
    Bep33BloomFilter, LibtorrentBep33Scraper, SwarmScrapeEstimate, SwarmScraper,
    BEP33_FILTER_BITS, BEP33_FILTER_BYTES,
};
pub use curator_source::{
    parse_curator_specs, parse_curator_specs_with_policy, CuratorCatalogResolver,
    CuratorResolutionSummary, CuratorSeedSpec, ResolvedCuratorStatus,
};
pub use daemon::{
    candidates_from_signed_manifest, load_candidates_from_path, LiveShardStatus, PinCatalogFile,
    PinDaemon, PinDaemonConfig, PinStateStore, PinnedShardRecord, RebalanceCycleReport,
};
pub use error::PinDaemonError;
pub use external::{
    ExternalHintScraper, PinBackendConfig, QbitLiveTorrent, QbittorrentBackendConfig,
    QbittorrentDriver, WatchDirDriver, DEFAULT_QBIT_TAG,
};
pub use privacy::{
    probe_network_interface, probe_socks5, I2pSamClient, KillSwitchDecision, KillSwitchSupervisor,
    PrivacyHealthStatus, PrivacyTransport, SamDestination, SamHelloReply,
};
pub use tracker_source::{
    candidate_from_tracker_entry, candidates_from_swarm_tracker_entries,
    infer_tier_from_tracker_entry, pin_catalog_from_swarm_tracker_entries,
    SwarmTrackerCatalogResolver, SwarmTrackerResolutionSummary, DEFAULT_UNKNOWN_SHARD_SIZE_BYTES,
};
