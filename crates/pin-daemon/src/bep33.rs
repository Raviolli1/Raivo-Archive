//! `BEP 33` DHT scrape 256-byte (`2048`-bit, `k = 2`) Bloom filter cardinality estimator
//! and live `libtorrent-rasterbar` 2.0 swarm scraper.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use libtorrent_bridge::{DhtScrapeResult, LibtorrentSession};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::error::PinDaemonError;

pub const BEP33_FILTER_BYTES: usize = 256;
pub const BEP33_FILTER_BITS: u32 = (BEP33_FILTER_BYTES * 8) as u32;

/// 256-byte (`m = 2048` bits, `k = 2`) `BEP 33` DHT scrape Bloom filter (`BFsd` / `BFpe`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bep33BloomFilter {
    bits: [u8; BEP33_FILTER_BYTES],
}

impl Default for Bep33BloomFilter {
    fn default() -> Self {
        Self::empty()
    }
}

impl Bep33BloomFilter {
    pub const fn empty() -> Self {
        Self {
            bits: [0u8; BEP33_FILTER_BYTES],
        }
    }

    pub fn from_slice(raw: &[u8]) -> Result<Self, PinDaemonError> {
        let bits: [u8; BEP33_FILTER_BYTES] = raw.try_into().map_err(|_| {
            PinDaemonError::InvalidConfig(format!(
                "BEP 33 Bloom filter must be exactly {BEP33_FILTER_BYTES} bytes, got {}",
                raw.len()
            ))
        })?;
        Ok(Self { bits })
    }

    pub fn as_bytes(&self) -> &[u8; BEP33_FILTER_BYTES] {
        &self.bits
    }

    /// Inserts an IPv4 or IPv6 address into the `BEP 33` Bloom filter (`k = 2` SHA-1 indices).
    pub fn insert_ip(&mut self, ip: IpAddr) {
        let mut hasher = Sha1::new();
        match ip {
            IpAddr::V4(v4) => hasher.update(v4.octets()),
            IpAddr::V6(v6) => hasher.update(v6.octets()),
        }
        let digest = hasher.finalize();
        let idx1 = (usize::from(digest[0]) | (usize::from(digest[1]) << 8)) & 2047;
        let idx2 = (usize::from(digest[2]) | (usize::from(digest[3]) << 8)) & 2047;
        self.set_bit(idx1);
        self.set_bit(idx2);
    }

    #[inline]
    fn set_bit(&mut self, bit_index: usize) {
        self.bits[bit_index / 8] |= 1u8 << (bit_index % 8);
    }

    /// Bitwise-OR union combining scrape responses from multiple close DHT nodes
    /// while automatically deduplicating seeders reported by more than one node.
    pub fn union_with(&mut self, other: &Self) {
        for (dst, &src) in self.bits.iter_mut().zip(other.bits.iter()) {
            *dst |= src;
        }
    }

    pub fn set_bits(&self) -> u32 {
        self.bits.iter().map(|b| b.count_ones()).sum()
    }

    pub fn zero_bits(&self) -> u32 {
        BEP33_FILTER_BITS - self.set_bits()
    }

    /// Estimates distinct peer/seeder cardinality using the official `BEP 33` formula
    /// (matching `libtorrent-rasterbar`'s `bloom_filter<256>::size()`):
    ///
    /// `N = ln(c / m) / (2 * ln(1 - 1 / m))` where `m = 2048` and `c = zero_bits`.
    pub fn estimated_count(&self) -> f64 {
        let zeros = self.zero_bits();
        if zeros == BEP33_FILTER_BITS {
            return 0.0;
        }
        let c = zeros.max(1) as f64;
        let m = BEP33_FILTER_BITS as f64;
        (c / m).ln() / (2.0 * (1.0 - 1.0 / m).ln())
    }

    pub fn estimated_count_rounded(&self) -> u32 {
        self.estimated_count().round().max(0.0) as u32
    }
}

/// Estimated swarm health for a single shard/collection infohash obtained via `BEP 33` DHT scrape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmScrapeEstimate {
    pub infohash: String,
    /// Estimated distinct seeder count (`BFsd` Bloom filter cardinality).
    pub estimated_seeds: f64,
    /// Estimated distinct leecher/peer count (`BFpe` Bloom filter cardinality).
    pub estimated_peers: f64,
    /// Compact peers returned directly (fallback when remote nodes omit `BFsd`/`BFpe`).
    pub compact_peers_count: u32,
    pub nodes_queried: u32,
    pub nodes_responded: u32,
    pub used_bep33_bloom: bool,
}

impl SwarmScrapeEstimate {
    /// Converts a raw [`DhtScrapeResult`] from `libtorrent-rasterbar` into a cardinality estimate.
    pub fn from_dht_scrape(infohash: impl Into<String>, raw: &DhtScrapeResult) -> Self {
        let estimated_seeds = if raw.has_bfsd && raw.bfsd.len() == BEP33_FILTER_BYTES {
            Bep33BloomFilter::from_slice(&raw.bfsd)
                .map(|f| f.estimated_count())
                .unwrap_or(0.0)
        } else {
            0.0
        };
        let estimated_peers = if raw.has_bfpe && raw.bfpe.len() == BEP33_FILTER_BYTES {
            Bep33BloomFilter::from_slice(&raw.bfpe)
                .map(|f| f.estimated_count())
                .unwrap_or(0.0)
        } else {
            f64::from(raw.compact_peers_count)
        };
        Self {
            infohash: infohash.into(),
            estimated_seeds,
            estimated_peers,
            compact_peers_count: raw.compact_peers_count,
            nodes_queried: raw.nodes_queried,
            nodes_responded: raw.nodes_responded,
            used_bep33_bloom: raw.has_bfsd || raw.has_bfpe,
        }
    }
}

/// Pluggable swarm scrape abstraction enabling both live `BEP 33` DHT scrapes and
/// deterministic test harnesses.
pub trait SwarmScraper: Send + Sync {
    fn scrape(&self, infohash: &str) -> Result<SwarmScrapeEstimate, PinDaemonError>;
}

/// Live `BEP 33` DHT scraper backed by `libtorrent-rasterbar` 2.0's iterative
/// `get_peers(scrape=1)` direct KRPC queries.
pub struct LibtorrentBep33Scraper {
    session: Arc<LibtorrentSession>,
    extra_nodes: Vec<String>,
    timeout: Duration,
}

impl LibtorrentBep33Scraper {
    pub fn new(
        session: Arc<LibtorrentSession>,
        extra_nodes: Vec<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            session,
            extra_nodes,
            timeout,
        }
    }
}

impl SwarmScraper for LibtorrentBep33Scraper {
    fn scrape(&self, infohash: &str) -> Result<SwarmScrapeEstimate, PinDaemonError> {
        let raw = self
            .session
            .dht_scrape_bep33_blocking(infohash, &self.extra_nodes, self.timeout)?;
        Ok(SwarmScrapeEstimate::from_dht_scrape(infohash, &raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libtorrent_bridge::loopback_dht_session_config;
    use std::net::Ipv4Addr;

    #[test]
    fn bep33_bloom_filter_cardinality_and_union_deduplication() {
        let empty = Bep33BloomFilter::empty();
        assert_eq!(empty.estimated_count(), 0.0);
        assert_eq!(empty.estimated_count_rounded(), 0);

        let mut f1 = Bep33BloomFilter::empty();
        for i in 1..=20u8 {
            f1.insert_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 1, i)));
        }
        let est1 = f1.estimated_count();
        assert!(
            (18.0..=22.0).contains(&est1),
            "expected ~20 seeders, got {est1:.2}"
        );

        // Node 2 saw 10 overlapping seeders (11..=20) plus 10 new seeders (21..=30)
        let mut f2 = Bep33BloomFilter::empty();
        for i in 11..=30u8 {
            f2.insert_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 1, i)));
        }

        // Union MUST estimate ~30 distinct seeders (NOT 40!)
        let mut combined = f1.clone();
        combined.union_with(&f2);
        let est_combined = combined.estimated_count();
        assert!(
            (27.0..=33.0).contains(&est_combined),
            "expected ~30 deduplicated seeders after OR union, got {est_combined:.2}"
        );
    }

    #[test]
    fn live_libtorrent_bep33_scraper_estimates_announced_vs_unannounced_swarms() {
        let cfg = loopback_dht_session_config();
        let nodes: Vec<Arc<LibtorrentSession>> = (0..4)
            .map(|_| Arc::new(LibtorrentSession::new(&cfg).unwrap()))
            .collect();
        let ports: Vec<u16> = nodes.iter().map(|n| n.listen_port()).collect();
        for (i, n) in nodes.iter().enumerate() {
            for (j, &p) in ports.iter().enumerate() {
                if i != j {
                    n.add_dht_node("127.0.0.1", p).unwrap();
                }
            }
        }
        std::thread::sleep(Duration::from_millis(800));

        let live_ih = "11223344556677889900aabbccddeeff00112233445566778899aabbccddeeff";
        let dead_ih = "0000111122223333444455556666777788889999aaaabbbbccccddddeeeeffff";

        nodes[0].dht_announce(live_ih, ports[0], true).unwrap();
        std::thread::sleep(Duration::from_millis(700));

        let extra: Vec<String> = ports
            .iter()
            .take(3)
            .map(|p| format!("127.0.0.1:{p}"))
            .collect();
        let scraper =
            LibtorrentBep33Scraper::new(Arc::clone(&nodes[3]), extra, Duration::from_secs(5));

        let live_est = scraper.scrape(live_ih).unwrap();
        assert!(live_est.used_bep33_bloom);
        assert!(
            live_est.estimated_seeds >= 0.9,
            "expected >= 0.9 estimated seeds for announced swarm, got {live_est:?}"
        );

        let dead_est = scraper.scrape(dead_ih).unwrap();
        assert_eq!(dead_est.estimated_seeds, 0.0);
    }
}
