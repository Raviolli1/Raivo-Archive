//! Anti-stampede randomized weighted swarm balancer and human-readable byte-budget parser.
//!
//! Prioritizes under-replicated shards (`estimated_seeds < target_redundancy`) using
//! quadratic rarity-weighted sampling WITHOUT replacement so thousands of uncoordinated
//! `Library@Home` volunteers smoothly cover every endangered shard instead of stampeding
//! the exact same single rarest shard.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::bep33::SwarmScrapeEstimate;
use crate::error::PinDaemonError;

/// Parses human-readable storage budgets such as `"500GB"`, `"2TB"`, `"1.5TiB"`, `"256MiB"`,
/// `"50G"`, or raw integer bytes into exact `u64` bytes.
pub fn parse_byte_budget(input: &str) -> Result<u64, PinDaemonError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(PinDaemonError::InvalidBudget {
            input: input.to_owned(),
            reason: "empty budget string".into(),
        });
    }

    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());
    let (num_part, unit_part) = trimmed.split_at(split_idx);
    let value: f64 = num_part.parse().map_err(|_| PinDaemonError::InvalidBudget {
        input: input.to_owned(),
        reason: format!("invalid numeric value '{num_part}'"),
    })?;
    if !value.is_finite() || value <= 0.0 {
        return Err(PinDaemonError::InvalidBudget {
            input: input.to_owned(),
            reason: "budget must be strictly positive".into(),
        });
    }

    let multiplier: f64 = match unit_part.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1_000.0,
        "kib" => 1_024.0,
        "m" | "mb" => 1_000_000.0,
        "mib" => 1_048_576.0,
        "g" | "gb" => 1_000_000_000.0,
        "gib" => 1_073_741_824.0,
        "t" | "tb" => 1_000_000_000_000.0,
        "tib" => 1_099_511_627_776.0,
        "p" | "pb" => 1_000_000_000_000_000.0,
        "pib" => 1_125_899_906_842_624.0,
        other => {
            return Err(PinDaemonError::InvalidBudget {
                input: input.to_owned(),
                reason: format!("unknown unit '{other}' (expected B, KB/KiB, MB/MiB, GB/GiB, TB/TiB)"),
            });
        }
    };

    let bytes = value * multiplier;
    if !bytes.is_finite() || bytes < 1.0 || bytes > (u64::MAX as f64) {
        return Err(PinDaemonError::InvalidBudget {
            input: input.to_owned(),
            reason: "computed byte budget overflows u64".into(),
        });
    }
    Ok(bytes.round() as u64)
}

/// Priority tier of a swarm shard/collection in the decentralized library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShardTier {
    /// Static Tantivy base/delta search shards & offline SQLite catalog (highest criticality).
    SearchIndex,
    /// Curated ~50 GB BitTorrent v2 Core Library thematic collections.
    CoreLibrary,
    /// Community long-tail shards & third-party curator collections.
    CommunityShard,
}

impl ShardTier {
    pub fn weight_multiplier(self) -> f64 {
        match self {
            Self::SearchIndex => 3.0,
            Self::CoreLibrary => 1.5,
            Self::CommunityShard => 1.0,
        }
    }
}

/// A catalog shard or Core Library v2 collection eligible for automatic pinning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmCandidate {
    pub shard_id: String,
    /// BitTorrent v2 (64-hex) or v1 (40-hex) infohash.
    pub infohash: String,
    /// Exact or expected byte size on disk.
    pub size_bytes: u64,
    pub tier: ShardTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnet_uri: Option<String>,
    #[serde(default)]
    pub web_seeds: Vec<String>,
    #[serde(default)]
    pub direct_peers: Vec<String>,
    /// Optional tracker-reported seeder count used by external backends (`--watch-dir` /
    /// `--qbittorrent-url`) when no embedded DHT session is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracker_seeders: Option<u32>,
}

/// Lightweight view of a shard already pinned by this volunteer node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedShardSnapshot {
    pub shard_id: String,
    pub infohash: String,
    pub size_bytes: u64,
    pub tier: ShardTier,
}

/// Tunable parameters governing rarity prioritization and disk-budget enforcement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BalancerConfig {
    pub disk_budget_bytes: u64,
    /// Target minimum distinct seeders per shard (default: `10`).
    pub target_redundancy: u32,
    /// Over-replicated surplus threshold enabling safe eviction when rescuing endangered shards (default: `25`).
    pub eviction_surplus_threshold: u32,
    /// Endangered seeder floor below which surplus eviction may trigger (default: `3`).
    pub endangered_seed_threshold: u32,
    /// Exponent applied to `(target - seeds) / target` (default: `2.0` quadratic rarity weighting).
    pub rarity_exponent: f64,
    pub max_new_pins_per_cycle: usize,
    pub max_evictions_per_cycle: usize,
}

impl BalancerConfig {
    pub fn with_budget(disk_budget_bytes: u64) -> Self {
        Self {
            disk_budget_bytes,
            target_redundancy: 10,
            eviction_surplus_threshold: 25,
            endangered_seed_threshold: 3,
            rarity_exponent: 2.0,
            max_new_pins_per_cycle: 8,
            max_evictions_per_cycle: 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinDecision {
    pub shard_id: String,
    pub infohash: String,
    pub size_bytes: u64,
    pub tier: ShardTier,
    pub estimated_seeds: f64,
    pub selection_weight: f64,
    pub rescued_via_eviction: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvictionDecision {
    pub shard_id: String,
    pub infohash: String,
    pub size_bytes: u64,
    pub estimated_seeds: f64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RebalancePlan {
    pub evict: Vec<EvictionDecision>,
    pub pin: Vec<PinDecision>,
    pub used_bytes_before: u64,
    pub used_bytes_after: u64,
    pub disk_budget_bytes: u64,
}

/// Randomized weighted swarm balancer preventing stampedes across uncoordinated volunteer nodes.
#[derive(Debug, Clone)]
pub struct WeightedRarityBalancer {
    cfg: BalancerConfig,
}

impl WeightedRarityBalancer {
    pub fn new(cfg: BalancerConfig) -> Result<Self, PinDaemonError> {
        if cfg.disk_budget_bytes == 0 {
            return Err(PinDaemonError::InvalidConfig(
                "disk_budget_bytes must be > 0".into(),
            ));
        }
        if cfg.target_redundancy == 0 {
            return Err(PinDaemonError::InvalidConfig(
                "target_redundancy must be >= 1".into(),
            ));
        }
        if !cfg.rarity_exponent.is_finite() || cfg.rarity_exponent <= 0.0 {
            return Err(PinDaemonError::InvalidConfig(
                "rarity_exponent must be finite and > 0".into(),
            ));
        }
        Ok(Self { cfg })
    }

    pub fn config(&self) -> &BalancerConfig {
        &self.cfg
    }

    /// Computes a rebalance plan using fresh OS cryptographic entropy (`getrandom`).
    pub fn plan(
        &self,
        candidates: &[SwarmCandidate],
        currently_pinned: &[PinnedShardSnapshot],
        estimates: &HashMap<String, SwarmScrapeEstimate>,
    ) -> Result<RebalancePlan, PinDaemonError> {
        let mut seed_bytes = [0u8; 8];
        getrandom::fill(&mut seed_bytes).map_err(|e| PinDaemonError::Rng(e.to_string()))?;
        let seed = u64::from_le_bytes(seed_bytes);
        Ok(self.plan_with_seed(candidates, currently_pinned, estimates, seed))
    }

    /// Deterministic seeded planner for reproducible simulations & unit tests.
    pub fn plan_with_seed(
        &self,
        candidates: &[SwarmCandidate],
        currently_pinned: &[PinnedShardSnapshot],
        estimates: &HashMap<String, SwarmScrapeEstimate>,
        seed: u64,
    ) -> RebalancePlan {
        let mut rng = SplitMix64::new(seed);
        let used_before: u64 = currently_pinned
            .iter()
            .fold(0u64, |acc, p| acc.saturating_add(p.size_bytes));
        let mut used_bytes = used_before;

        let mut pinned_hashes: HashSet<String> = currently_pinned
            .iter()
            .map(|p| p.infohash.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        let mut seen_hashes = pinned_hashes.clone();

        let target = f64::from(self.cfg.target_redundancy);
        let endangered_floor = f64::from(self.cfg.endangered_seed_threshold);
        let surplus_floor = f64::from(self.cfg.eviction_surplus_threshold);

        let mut evict = Vec::new();
        let mut pin = Vec::new();

        // Build mutable deduplicated pool of unpinned under-replicated candidates
        let mut pool: Vec<(&SwarmCandidate, f64, f64)> = candidates
            .iter()
            .filter_map(|c| {
                let norm = c.infohash.trim().to_ascii_lowercase();
                if norm.is_empty() || !seen_hashes.insert(norm.clone()) {
                    return None;
                }
                if c.size_bytes > self.cfg.disk_budget_bytes {
                    return None;
                }
                let est = estimates
                    .get(&c.infohash)
                    .or_else(|| estimates.get(&norm))
                    .map(|e| e.estimated_seeds)
                    .unwrap_or(0.0);
                if est >= target {
                    return None;
                }
                let weight = self.candidate_weight(c.tier, est);
                Some((c, est, weight))
            })
            .collect();

        // Phase A: Weighted random selection WITHOUT replacement within existing disk headroom
        while pin.len() < self.cfg.max_new_pins_per_cycle && used_bytes <= self.cfg.disk_budget_bytes
        {
            let remaining = self.cfg.disk_budget_bytes.saturating_sub(used_bytes);
            let eligible_indices: Vec<usize> = pool
                .iter()
                .enumerate()
                .filter(|(_, (c, _, _))| c.size_bytes <= remaining)
                .map(|(idx, _)| idx)
                .collect();
            if eligible_indices.is_empty() {
                break;
            }
            let picked_pool_idx = weighted_pick_index(&eligible_indices, &pool, &mut rng);
            let (cand, est, weight) = pool.swap_remove(picked_pool_idx);
            let norm = cand.infohash.trim().to_ascii_lowercase();
            used_bytes = used_bytes.saturating_add(cand.size_bytes);
            pinned_hashes.insert(norm);
            pin.push(PinDecision {
                shard_id: cand.shard_id.clone(),
                infohash: cand.infohash.clone(),
                size_bytes: cand.size_bytes,
                tier: cand.tier,
                estimated_seeds: est,
                selection_weight: weight,
                rescued_via_eviction: false,
            });
        }

        // Phase B: Evict over-replicated pinned shards (>= eviction_surplus_threshold) if needed
        // to rescue endangered unpinned shards (< endangered_seed_threshold)
        if pin.len() < self.cfg.max_new_pins_per_cycle && self.cfg.max_evictions_per_cycle > 0 {
            let mut evictable: Vec<(&PinnedShardSnapshot, f64)> = currently_pinned
                .iter()
                .filter_map(|p| {
                    let norm = p.infohash.trim().to_ascii_lowercase();
                    let est = estimates
                        .get(&p.infohash)
                        .or_else(|| estimates.get(&norm))
                        .map(|e| e.estimated_seeds)
                        .unwrap_or(0.0);
                    if est >= surplus_floor {
                        Some((p, est))
                    } else {
                        None
                    }
                })
                .collect();
            // Highest surplus first; keep SearchIndex shards last to evict
            evictable.sort_by(|a, b| {
                let a_idx = matches!(a.0.tier, ShardTier::SearchIndex);
                let b_idx = matches!(b.0.tier, ShardTier::SearchIndex);
                a_idx
                    .cmp(&b_idx)
                    .then_with(|| {
                        b.1.partial_cmp(&a.1)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| b.0.size_bytes.cmp(&a.0.size_bytes))
            });

            while pin.len() < self.cfg.max_new_pins_per_cycle
                && evict.len() < self.cfg.max_evictions_per_cycle
            {
                let max_freeable: u64 = evictable
                    .iter()
                    .take(self.cfg.max_evictions_per_cycle - evict.len())
                    .fold(0u64, |acc, (p, _)| acc.saturating_add(p.size_bytes));
                let current_headroom = self.cfg.disk_budget_bytes.saturating_sub(used_bytes);
                let projected_used = used_bytes.saturating_sub(max_freeable);
                if projected_used > self.cfg.disk_budget_bytes {
                    break;
                }
                let potential_headroom = self.cfg.disk_budget_bytes.saturating_sub(projected_used);

                let endangered_indices: Vec<usize> = pool
                    .iter()
                    .enumerate()
                    .filter(|(_, (c, est, _))| {
                        *est < endangered_floor
                            && c.size_bytes > current_headroom
                            && c.size_bytes <= potential_headroom
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if endangered_indices.is_empty() {
                    break;
                }

                let picked_pool_idx = weighted_pick_index(&endangered_indices, &pool, &mut rng);
                let (cand, est, weight) = pool.swap_remove(picked_pool_idx);
                let norm = cand.infohash.trim().to_ascii_lowercase();
                if pinned_hashes.contains(&norm) {
                    continue;
                }

                // Evict just enough highest-surplus shards to fit `cand`
                while used_bytes.saturating_add(cand.size_bytes) > self.cfg.disk_budget_bytes
                    && !evictable.is_empty()
                    && evict.len() < self.cfg.max_evictions_per_cycle
                {
                    let (victim, victim_seeds) = evictable.remove(0);
                    used_bytes = used_bytes.saturating_sub(victim.size_bytes);
                    evict.push(EvictionDecision {
                        shard_id: victim.shard_id.clone(),
                        infohash: victim.infohash.clone(),
                        size_bytes: victim.size_bytes,
                        estimated_seeds: victim_seeds,
                        reason: format!(
                            "over-replicated ({victim_seeds:.1} >= {} seeds); freeing space to rescue endangered shard '{}' ({est:.1} seeds)",
                            self.cfg.eviction_surplus_threshold, cand.shard_id
                        ),
                    });
                }

                if used_bytes.saturating_add(cand.size_bytes) <= self.cfg.disk_budget_bytes {
                    used_bytes = used_bytes.saturating_add(cand.size_bytes);
                    pinned_hashes.insert(norm);
                    pin.push(PinDecision {
                        shard_id: cand.shard_id.clone(),
                        infohash: cand.infohash.clone(),
                        size_bytes: cand.size_bytes,
                        tier: cand.tier,
                        estimated_seeds: est,
                        selection_weight: weight,
                        rescued_via_eviction: true,
                    });
                }
            }
        }

        debug_assert!(used_bytes <= self.cfg.disk_budget_bytes.max(used_before));
        debug_assert!(pin.is_empty() || used_bytes <= self.cfg.disk_budget_bytes);

        RebalancePlan {
            evict,
            pin,
            used_bytes_before: used_before,
            used_bytes_after: used_bytes,
            disk_budget_bytes: self.cfg.disk_budget_bytes,
        }
    }

    pub fn candidate_weight(&self, tier: ShardTier, estimated_seeds: f64) -> f64 {
        let target = f64::from(self.cfg.target_redundancy);
        let deficit = ((target - estimated_seeds).max(0.0) / target).clamp(0.0, 1.0);
        tier.weight_multiplier() * (deficit.powf(self.cfg.rarity_exponent) + 0.01)
    }
}

fn weighted_pick_index(
    eligible: &[usize],
    pool: &[(&SwarmCandidate, f64, f64)],
    rng: &mut SplitMix64,
) -> usize {
    let total_weight: f64 = eligible.iter().map(|&idx| pool[idx].2).sum();
    if total_weight <= 0.0 || !total_weight.is_finite() {
        return eligible[0];
    }
    let mut draw = rng.next_f64() * total_weight;
    for &idx in eligible {
        draw -= pool[idx].2;
        if draw <= 0.0 {
            return idx;
        }
    }
    *eligible.last().unwrap()
}

/// Fast, self-contained 64-bit SplitMix64 PRNG (zero extra crate dependencies).
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform float in `[0.0, 1.0)`.
    fn next_f64(&mut self) -> f64 {
        // Use top 53 bits for exact IEEE-754 mantissa precision
        let bits = self.next_u64() >> 11;
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_est(ih: &str, seeds: f64) -> (String, SwarmScrapeEstimate) {
        (
            ih.to_owned(),
            SwarmScrapeEstimate {
                infohash: ih.to_owned(),
                estimated_seeds: seeds,
                estimated_peers: 0.0,
                compact_peers_count: 0,
                nodes_queried: 8,
                nodes_responded: 8,
                used_bep33_bloom: true,
            },
        )
    }

    fn mk_cand(id: &str, size_bytes: u64, tier: ShardTier) -> SwarmCandidate {
        SwarmCandidate {
            shard_id: id.to_owned(),
            infohash: format!("ih-{id}"),
            size_bytes,
            tier,
            torrent_path: None,
            magnet_uri: None,
            web_seeds: vec![],
            direct_peers: vec![],
            tracker_seeders: None,
        }
    }

    #[test]
    fn byte_budget_parser_handles_si_and_iec_units() {
        assert_eq!(parse_byte_budget("500GB").unwrap(), 500_000_000_000);
        assert_eq!(parse_byte_budget("2TB").unwrap(), 2_000_000_000_000);
        assert_eq!(parse_byte_budget("1.5GB").unwrap(), 1_500_000_000);
        assert_eq!(parse_byte_budget("100MiB").unwrap(), 104_857_600);
        assert_eq!(parse_byte_budget("65536").unwrap(), 65_536);
        assert!(parse_byte_budget("0GB").is_err());
        assert!(parse_byte_budget("abc").is_err());
        assert!(parse_byte_budget("10ZB").is_err());
    }

    /// Simulates 600 uncoordinated Library@Home volunteer nodes each able to pin 1 shard:
    /// - 4 endangered shards (1 seed each)
    /// - 4 moderate shards (8 seeds each)
    /// - 4 healthy shards (15 seeds each, >= target 10)
    ///
    /// Proves:
    /// 1. ZERO volunteers waste disk space on healthy (>=10 seed) shards.
    /// 2. Endangered 1-seed shards get heavily favored over 8-seed shards.
    /// 3. Anti-stampede spread: ALL 4 endangered shards receive substantial coverage rather
    ///    than 600 nodes piling onto a single shard!
    #[test]
    fn anti_stampede_weighted_selection_favors_rare_shards_without_herding() {
        let mut candidates = Vec::new();
        let mut estimates = HashMap::new();
        for i in 0..4 {
            let c = mk_cand(&format!("rare-{i}"), 50_000_000_000, ShardTier::CoreLibrary);
            estimates.insert(c.infohash.clone(), mk_est(&c.infohash, 1.0).1);
            candidates.push(c);
        }
        for i in 0..4 {
            let c = mk_cand(&format!("mid-{i}"), 50_000_000_000, ShardTier::CoreLibrary);
            estimates.insert(c.infohash.clone(), mk_est(&c.infohash, 8.0).1);
            candidates.push(c);
        }
        for i in 0..4 {
            let c = mk_cand(&format!("healthy-{i}"), 50_000_000_000, ShardTier::CoreLibrary);
            estimates.insert(c.infohash.clone(), mk_est(&c.infohash, 15.0).1);
            candidates.push(c);
        }

        let cfg = BalancerConfig::with_budget(50_000_000_000); // Fits strictly 1 shard per volunteer
        let balancer = WeightedRarityBalancer::new(cfg).unwrap();

        let mut counts: HashMap<String, usize> = HashMap::new();
        for volunteer_id in 0..600u64 {
            let plan = balancer.plan_with_seed(&candidates, &[], &estimates, volunteer_id + 1000);
            assert_eq!(plan.pin.len(), 1);
            assert!(plan.used_bytes_after <= 50_000_000_000);
            *counts.entry(plan.pin[0].shard_id.clone()).or_default() += 1;
        }

        // Healthy shards MUST receive 0 pins
        for i in 0..4 {
            assert_eq!(counts.get(&format!("healthy-{i}")).copied().unwrap_or(0), 0);
        }

        let rare_total: usize = (0..4)
            .map(|i| counts.get(&format!("rare-{i}")).copied().unwrap_or(0))
            .sum();
        let mid_total: usize = (0..4)
            .map(|i| counts.get(&format!("mid-{i}")).copied().unwrap_or(0))
            .sum();
        assert!(
            rare_total > mid_total * 5,
            "rare 1-seed shards ({rare_total}) should strongly outweigh 8-seed shards ({mid_total})"
        );

        // Anti-stampede check: every single rare shard must receive >= 80 pins (not 600 on rare-0!)
        for i in 0..4 {
            let c = counts.get(&format!("rare-{i}")).copied().unwrap_or(0);
            assert!(
                c >= 80,
                "anti-stampede violation: rare-{i} only got {c} of {rare_total} pins"
            );
        }
    }

    #[test]
    fn surplus_eviction_rescues_endangered_shard_strictly_within_disk_budget() {
        let budget = 100_000_000_000u64; // 100 GB
        let pinned = vec![
            PinnedShardSnapshot {
                shard_id: "well-seeded-a".into(),
                infohash: "ih-a".into(),
                size_bytes: 50_000_000_000,
                tier: ShardTier::CommunityShard,
            },
            PinnedShardSnapshot {
                shard_id: "well-seeded-b".into(),
                infohash: "ih-b".into(),
                size_bytes: 50_000_000_000,
                tier: ShardTier::CommunityShard,
            },
        ];
        let candidates = vec![mk_cand(
            "endangered-math",
            50_000_000_000,
            ShardTier::CoreLibrary,
        )];

        let mut estimates = HashMap::new();
        estimates.insert("ih-a".into(), mk_est("ih-a", 40.0).1); // Highest surplus -> evict this one!
        estimates.insert("ih-b".into(), mk_est("ih-b", 28.0).1);
        estimates.insert(
            "ih-endangered-math".into(),
            mk_est("ih-endangered-math", 1.0).1,
        );

        let balancer = WeightedRarityBalancer::new(BalancerConfig::with_budget(budget)).unwrap();
        let plan = balancer.plan_with_seed(&candidates, &pinned, &estimates, 42);

        assert_eq!(plan.evict.len(), 1);
        assert_eq!(plan.evict[0].shard_id, "well-seeded-a");
        assert_eq!(plan.pin.len(), 1);
        assert_eq!(plan.pin[0].shard_id, "endangered-math");
        assert!(plan.pin[0].rescued_via_eviction);
        assert_eq!(plan.used_bytes_after, budget);
    }

    #[test]
    fn over_budget_pinned_never_panics_pins_zero_byte_or_evicts_needlessly() {
        let budget = 100_000u64;
        let pinned = vec![
            PinnedShardSnapshot {
                shard_id: "existing-large".into(),
                infohash: "aaaa".into(),
                size_bytes: 150_000,
                tier: ShardTier::CoreLibrary,
            },
            PinnedShardSnapshot {
                shard_id: "surplus-small".into(),
                infohash: "bbbb".into(),
                size_bytes: 10_000,
                tier: ShardTier::CommunityShard,
            },
        ];
        let candidates = vec![
            mk_cand("zero-byte", 0, ShardTier::CoreLibrary),
            mk_cand("big-rare", 20_000, ShardTier::CoreLibrary),
        ];
        let mut estimates = HashMap::new();
        estimates.insert("aaaa".into(), mk_est("aaaa", 1.0).1);
        estimates.insert("bbbb".into(), mk_est("bbbb", 50.0).1);
        estimates.insert("ih-zero-byte".into(), mk_est("ih-zero-byte", 0.0).1);
        estimates.insert("ih-big-rare".into(), mk_est("ih-big-rare", 0.0).1);

        let balancer = WeightedRarityBalancer::new(BalancerConfig::with_budget(budget)).unwrap();
        let plan = balancer.plan_with_seed(&candidates, &pinned, &estimates, 7);
        assert!(plan.pin.is_empty(), "must not pin while over budget");
        assert!(
            plan.evict.is_empty(),
            "must not evict surplus shard when even after eviction budget is still exceeded"
        );
        assert_eq!(plan.used_bytes_after, 160_000);
    }

    #[test]
    fn duplicate_candidate_infohashes_are_picked_at_most_once() {
        let budget = 500_000u64;
        let dup_a = SwarmCandidate {
            shard_id: "dup-lower".into(),
            infohash: "deadbeef".into(),
            size_bytes: 10_000,
            tier: ShardTier::CoreLibrary,
            torrent_path: None,
            magnet_uri: None,
            web_seeds: vec![],
            direct_peers: vec![],
            tracker_seeders: None,
        };
        let dup_b = SwarmCandidate {
            shard_id: "dup-upper".into(),
            infohash: "DEADBEEF".into(),
            size_bytes: 10_000,
            tier: ShardTier::CoreLibrary,
            torrent_path: None,
            magnet_uri: None,
            web_seeds: vec![],
            direct_peers: vec![],
            tracker_seeders: None,
        };
        let mut cfg = BalancerConfig::with_budget(budget);
        cfg.max_new_pins_per_cycle = 5;
        let balancer = WeightedRarityBalancer::new(cfg).unwrap();
        let plan = balancer.plan_with_seed(&[dup_a, dup_b], &[], &HashMap::new(), 123);
        assert_eq!(plan.pin.len(), 1);
    }
}
