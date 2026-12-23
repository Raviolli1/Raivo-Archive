//! Universal Swarm Tracker & Magnet Feed source for `library-pin` and `PinCatalogFile` export.
//!
//! Converts filtered [`SwarmTrackerEntry`] items (JSON, NDJSON, CSV/TSV, magnets, infohashes)
//! into [`SwarmCandidate`] records while strictly enforcing `library-pin`'s fail-closed
//! [`PrivacyTransport`] isolation policy.

use std::collections::HashSet;
use std::time::Duration;

use manifest::{
    filter_swarm_tracker_entries, load_swarm_tracker_entries, SwarmTrackerEntry, SwarmTrackerFilter,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::balancer::{ShardTier, SwarmCandidate};
use crate::daemon::PinCatalogFile;
use crate::privacy::PrivacyTransport;

/// Conservative byte-size estimate (50 MiB) assigned when a raw magnet/infohash list
/// does not declare torrent payload sizes, ensuring disk-budget accounting never treats
/// unknown-size swarms as zero-byte infinite pins.
pub const DEFAULT_UNKNOWN_SHARD_SIZE_BYTES: u64 = 50 * 1024 * 1024;

/// Summary of one swarm tracker refresh pass across all configured tracker sources.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmTrackerResolutionSummary {
    pub sources_loaded: usize,
    pub total_parsed: usize,
    pub matched_count: usize,
    pub failures: Vec<String>,
    pub candidates: Vec<SwarmCandidate>,
}

/// Infers a [`ShardTier`] priority multiplier from a swarm tracker entry's group and name.
pub fn infer_tier_from_tracker_entry(entry: &SwarmTrackerEntry) -> ShardTier {
    let combined = format!(
        "{} {}",
        entry.group.as_deref().unwrap_or_default(),
        entry.name
    )
    .to_ascii_lowercase();

    if combined.contains("index")
        || combined.contains("metadata")
        || combined.contains("sqlite")
        || combined.contains("tantivy")
        || combined.contains("catalog")
        || combined.contains("delta")
    {
        ShardTier::SearchIndex
    } else if combined.contains("core")
        || combined.contains("libgen")
        || combined.contains("scimag")
        || combined.contains("gutenberg")
        || combined.contains("arxiv")
        || combined.contains("zlib")
        || combined.contains("z-lib")
        || combined.contains("openlib")
        || combined.contains("ia_")
    {
        ShardTier::CoreLibrary
    } else {
        ShardTier::CommunityShard
    }
}

/// Converts a single [`SwarmTrackerEntry`] into a [`SwarmCandidate`].
pub fn candidate_from_tracker_entry(entry: &SwarmTrackerEntry) -> Option<SwarmCandidate> {
    let infohash = entry.primary_infohash()?.to_ascii_lowercase();
    let raw_id = entry.name.trim();
    let shard_id = if raw_id.is_empty() {
        let short_ih: String = infohash.chars().take(12).collect();
        format!("swarm_{short_ih}")
    } else {
        raw_id.to_owned()
    };
    let size_bytes = if entry.size_bytes > 0 {
        entry.size_bytes
    } else {
        DEFAULT_UNKNOWN_SHARD_SIZE_BYTES
    };
    Some(SwarmCandidate {
        shard_id,
        infohash,
        size_bytes,
        tier: infer_tier_from_tracker_entry(entry),
        torrent_path: None,
        magnet_uri: entry.build_magnet_uri(),
        web_seeds: entry.web_seeds.clone(),
        direct_peers: Vec::new(),
        tracker_seeders: entry.seeders,
    })
}

/// Converts a slice of [`SwarmTrackerEntry`] items into deduplicated [`SwarmCandidate`]s.
pub fn candidates_from_swarm_tracker_entries(entries: &[SwarmTrackerEntry]) -> Vec<SwarmCandidate> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(cand) = candidate_from_tracker_entry(entry) {
            if seen.insert(cand.infohash.clone()) {
                out.push(cand);
            }
        }
    }
    out
}

/// Builds a schema v1 [`PinCatalogFile`] directly from [`SwarmTrackerEntry`] items,
/// ready for `library-pin --catalog <file.json>`.
pub fn pin_catalog_from_swarm_tracker_entries(entries: &[SwarmTrackerEntry]) -> PinCatalogFile {
    PinCatalogFile {
        schema_version: 1,
        candidates: candidates_from_swarm_tracker_entries(entries),
    }
}

/// Fail-closed multi-source swarm tracker resolver for `library-pin --swarm-tracker`.
pub struct SwarmTrackerCatalogResolver {
    sources: Vec<String>,
    filter: SwarmTrackerFilter,
    transport: PrivacyTransport,
    manifest_proxy: Option<String>,
    timeout: Duration,
}

impl SwarmTrackerCatalogResolver {
    pub fn new(
        sources: Vec<String>,
        filter: SwarmTrackerFilter,
        transport: PrivacyTransport,
        manifest_proxy: Option<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            sources,
            filter,
            transport,
            manifest_proxy,
            timeout,
        }
    }

    pub fn sources(&self) -> &[String] {
        &self.sources
    }

    /// Loads, merges, filters, and converts all configured swarm tracker feeds while
    /// enforcing strict privacy isolation:
    /// - Local files / inline feeds always load locally without network I/O.
    /// - Remote `http://` / `https://` feeds:
    ///   - `Clearnet` / `WireGuardInterface`: uses optional `manifest_proxy` (or direct).
    ///   - `Socks5`: routes strictly through the configured `SOCKS5h` proxy.
    ///   - `I2pSam`: fails closed for remote URLs unless `--manifest-proxy` is set.
    pub fn resolve_candidates(&self) -> SwarmTrackerResolutionSummary {
        let clean_proxy = self
            .manifest_proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let (allow_direct_http, effective_proxy): (bool, Option<String>) = match &self.transport {
            PrivacyTransport::Clearnet { .. } | PrivacyTransport::WireGuardInterface { .. } => {
                (true, clean_proxy)
            }
            PrivacyTransport::Socks5 { .. } => (false, self.transport.socks5h_proxy_url()),
            PrivacyTransport::I2pSam { .. } => (false, clean_proxy),
        };

        let mut raw_all = Vec::new();
        let mut sources_loaded = 0usize;
        let mut failures = Vec::new();

        for src in &self.sources {
            let trimmed = src.trim();
            if trimmed.is_empty() {
                continue;
            }
            let low = trimmed.to_ascii_lowercase();
            let is_remote = low.starts_with("http://") || low.starts_with("https://");
            if is_remote && !allow_direct_http && effective_proxy.is_none() {
                let mode_name = match &self.transport {
                    PrivacyTransport::I2pSam { .. } => "i2p-sam",
                    PrivacyTransport::Socks5 { .. } => "socks5",
                    PrivacyTransport::WireGuardInterface { .. } => "wireguard",
                    PrivacyTransport::Clearnet { .. } => "clearnet",
                };
                let msg = format!(
                    "refusing clearnet HTTP fetch for swarm tracker '{trimmed}' under {mode_name} transport (configure --manifest-proxy <host:port> or use a local feed file)"
                );
                warn!("{msg}");
                failures.push(msg);
                continue;
            }

            match load_swarm_tracker_entries(trimmed, effective_proxy.as_deref(), self.timeout) {
                Ok(entries) => {
                    info!(
                        source = %trimmed,
                        parsed = entries.len(),
                        "loaded swarm tracker feed"
                    );
                    sources_loaded += 1;
                    raw_all.extend(entries);
                }
                Err(err) => {
                    let msg = format!("failed loading swarm tracker '{trimmed}': {err}");
                    warn!("{msg}");
                    failures.push(msg);
                }
            }
        }

        let total_parsed = raw_all.len();
        let filtered = filter_swarm_tracker_entries(&raw_all, &self.filter);
        let candidates = candidates_from_swarm_tracker_entries(&filtered);
        let matched_count = candidates.len();

        SwarmTrackerResolutionSummary {
            sources_loaded,
            total_parsed,
            matched_count,
            failures,
            candidates,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn loads_local_tracker_feed_filters_endangered_swarms_and_blocks_clearnet_under_i2p() {
        let dir = tempdir().unwrap();
        let feed_path = dir.path().join("ator_export.json");
        fs::write(
            &feed_path,
            r#"{
                "torrents": [
                    {
                        "name": "aa_derived_mirror_metadata.tar",
                        "infohash": "1111111111111111111111111111111111111111",
                        "size": "8 GB",
                        "seeders": 2,
                        "group": "metadata"
                    },
                    {
                        "name": "libgen_rs_0042.zip",
                        "infohash": "2222222222222222222222222222222222222222",
                        "size": "40 GB",
                        "seeders": 1,
                        "group": "libgen_rs"
                    },
                    {
                        "name": "popular_bundle.zip",
                        "infohash": "3333333333333333333333333333333333333333",
                        "size": "2 GB",
                        "seeders": 90,
                        "group": "community"
                    }
                ]
            }"#,
        )
        .unwrap();

        let filter = SwarmTrackerFilter {
            max_seeders: Some(5),
            sort_rarest_first: true,
            ..Default::default()
        };

        // Under I2P SAM without --manifest-proxy: local file succeeds while clearnet URL fails closed!
        let resolver = SwarmTrackerCatalogResolver::new(
            vec![
                feed_path.to_string_lossy().into_owned(),
                "https://example.invalid/ator.json".to_owned(),
            ],
            filter,
            PrivacyTransport::I2pSam {
                sam_host: "127.0.0.1".into(),
                sam_port: 7656,
                inbound_quantity: 3,
                outbound_quantity: 3,
                inbound_length: 3,
                outbound_length: 3,
            },
            None,
            Duration::from_secs(5),
        );

        let summary = resolver.resolve_candidates();
        assert_eq!(summary.sources_loaded, 1);
        assert_eq!(summary.total_parsed, 3);
        assert_eq!(summary.matched_count, 2);
        assert_eq!(summary.failures.len(), 1);
        assert!(summary.failures[0].contains("refusing clearnet HTTP fetch"));

        // Rarest-first ordering puts 1-seeder libgen_rs before 2-seeder metadata
        assert_eq!(summary.candidates[0].shard_id, "libgen_rs_0042.zip");
        assert_eq!(summary.candidates[0].tier, ShardTier::CoreLibrary);
        assert_eq!(summary.candidates[1].shard_id, "aa_derived_mirror_metadata.tar");
        assert_eq!(summary.candidates[1].tier, ShardTier::SearchIndex);
    }
}
