//! Deterministic text fingerprinting (`64-bit SimHash` + `128-permutation MinHash` + LSH bands)
//! for corpus-scale **"Git for Books"** work-family clustering.
//!
//! Zero floating-point arithmetic and fixed deterministic hashing guarantees identical
//! fingerprints across all CPU architectures for 50-year archival stability.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::model::CanonicalBook;

/// Number of deterministic MinHash permutations (divisible into 16 LSH bands of 8 hashes).
pub const MINHASH_LEN: usize = 128;
/// Number of LSH bands used for $O(1)$ near-duplicate candidate bucketing across 50M+ works.
pub const LSH_BANDS: usize = 16;
const LSH_ROWS_PER_BAND: usize = MINHASH_LEN / LSH_BANDS;

/// Default Jaccard similarity threshold (`45.00%` = `4500 bps`) for work-family clustering.
pub const DEFAULT_MINHASH_JACCARD_BPS: u16 = 4_500;
/// Default 64-bit SimHash Hamming distance threshold (`<= 10` bits out of 64) for near-duplicates.
pub const DEFAULT_SIMHASH_MAX_HAMMING: u32 = 10;

/// Deterministic content fingerprint of a [`CanonicalBook`] for cross-edition deduplication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFingerprint {
    /// 64-bit Charikar SimHash over normalized 5-gram token shingles.
    pub simhash: u64,
    /// 128-element MinHash signature over normalized 5-gram token shingles.
    pub minhash: Vec<u64>,
    pub shingle_count: u32,
    pub word_count: u32,
}

impl WorkFingerprint {
    /// Computes a deterministic [`WorkFingerprint`] from a [`CanonicalBook`]'s canonical text.
    pub fn from_book(book: &CanonicalBook) -> Self {
        Self::from_text(&book.extract_plain_text())
    }

    /// Computes a deterministic [`WorkFingerprint`] from raw prose text.
    pub fn from_text(text: &str) -> Self {
        let tokens = normalize_tokens(text);
        let word_count = tokens.len().min(u32::MAX as usize) as u32;
        let shingle_hashes = extract_shingle_hashes(&tokens);
        let shingle_count = shingle_hashes.len().min(u32::MAX as usize) as u32;

        // 1. 64-bit SimHash (integer bit-weight accumulation)
        let mut bit_weights = [0i64; 64];
        for &h in &shingle_hashes {
            for (bit, weight) in bit_weights.iter_mut().enumerate() {
                if ((h >> bit) & 1) == 1 {
                    *weight += 1;
                } else {
                    *weight -= 1;
                }
            }
        }
        let mut simhash = 0u64;
        for (bit, &weight) in bit_weights.iter().enumerate() {
            if weight > 0 {
                simhash |= 1u64 << bit;
            }
        }

        // 2. 128-permutation MinHash using deterministic universal affine hashes mod 2^64
        let mut minhash = vec![u64::MAX; MINHASH_LEN];
        if !shingle_hashes.is_empty() {
            for (perm_idx, slot) in minhash.iter_mut().enumerate() {
                let (a, b) = minhash_coeffs(perm_idx);
                let mut best = u64::MAX;
                for &h in &shingle_hashes {
                    let permuted = splitmix64(h.wrapping_mul(a).wrapping_add(b));
                    if permuted < best {
                        best = permuted;
                    }
                }
                *slot = best;
            }
        }

        Self {
            simhash,
            minhash,
            shingle_count,
            word_count,
        }
    }

    /// Hamming distance (`0..=64`) between two 64-bit SimHash signatures.
    pub fn simhash_hamming_distance(&self, other: &Self) -> u32 {
        (self.simhash ^ other.simhash).count_ones()
    }

    /// Estimated Jaccard similarity in integer basis points (`0..=10_000`, where `10_000` = `100.00%`).
    pub fn minhash_jaccard_bps(&self, other: &Self) -> u16 {
        if self.shingle_count == 0 || other.shingle_count == 0 {
            return 0;
        }
        let len = self.minhash.len().min(other.minhash.len());
        if len == 0 {
            return 0;
        }
        let matches = self
            .minhash
            .iter()
            .zip(other.minhash.iter())
            .filter(|(a, b)| a == b)
            .count();
        ((matches * 10_000) / len) as u16
    }

    /// Returns `true` when two books share enough structural text to belong to the same
    /// work family (e.g. 3rd edition vs 4th edition, EPUB vs PDF vs FB2, or reprint).
    pub fn is_same_work_family(&self, other: &Self) -> bool {
        if self.shingle_count == 0 || other.shingle_count == 0 {
            return false;
        }
        let jaccard = self.minhash_jaccard_bps(other);
        if jaccard >= DEFAULT_MINHASH_JACCARD_BPS {
            return true;
        }
        self.simhash_hamming_distance(other) <= DEFAULT_SIMHASH_MAX_HAMMING && jaccard >= 2_500
    }

    /// Computes 16 Locality-Sensitive Hashing (LSH) band keys (`(band_idx, 64-bit signature)`)
    /// so millions of books can be clustered in linear time without $O(N^2)$ pairwise checks.
    pub fn lsh_bands(&self) -> [(u8, u64); LSH_BANDS] {
        let mut bands = [(0u8, 0u64); LSH_BANDS];
        for (band_idx, slot) in bands.iter_mut().enumerate() {
            let start = band_idx * LSH_ROWS_PER_BAND;
            let mut acc = 0xcbf2_9ce4_8422_2325u64 ^ (band_idx as u64);
            for offset in 0..LSH_ROWS_PER_BAND {
                let v = self.minhash.get(start + offset).copied().unwrap_or(0);
                acc ^= v;
                acc = acc.wrapping_mul(0x0000_0100_0000_01b3);
            }
            *slot = (band_idx as u8, splitmix64(acc));
        }
        bands
    }
}

/// Clustered work family assigning one canonical base edition + zero or more delta editions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkFamilyCluster {
    pub base_index: usize,
    pub delta_indices: Vec<usize>,
}

/// Clusters a slice of [`CanonicalBook`]s into deduplicated work families using LSH candidate
/// generation + exact MinHash/SimHash verification.
///
/// Within each cluster, the highest-confidence / richest-word-count edition is elected as
/// `base_index` so subsequent editions can be stored as tiny [`crate::diff::EditionDelta`] diffs.
pub fn cluster_work_families(books: &[CanonicalBook]) -> Vec<WorkFamilyCluster> {
    if books.is_empty() {
        return vec![];
    }
    let fps: Vec<WorkFingerprint> = books.iter().map(WorkFingerprint::from_book).collect();
    cluster_work_families_with_fingerprints(books, &fps)
}

/// Clusters [`CanonicalBook`]s into deduplicated work families reusing precomputed
/// [`WorkFingerprint`]s so callers like `corpus-pack` avoid double fingerprinting.
pub fn cluster_work_families_with_fingerprints(
    books: &[CanonicalBook],
    fps: &[WorkFingerprint],
) -> Vec<WorkFamilyCluster> {
    if books.is_empty() || fps.len() != books.len() {
        return vec![];
    }

    // LSH bucket map: (band_idx, sig) -> book indices
    let mut buckets: BTreeMap<(u8, u64), Vec<usize>> = BTreeMap::new();
    for (idx, fp) in fps.iter().enumerate() {
        for band in fp.lsh_bands() {
            buckets.entry(band).or_default().push(idx);
        }
    }

    // Union-Find over verified same-family pairs
    let mut parent: Vec<usize> = (0..books.len()).collect();
    let mut checked_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();

    for indices in buckets.values() {
        if indices.len() < 2 {
            continue;
        }
        for i in 0..indices.len() {
            for j in (i + 1)..indices.len() {
                let a = indices[i].min(indices[j]);
                let b = indices[i].max(indices[j]);
                if !checked_pairs.insert((a, b)) {
                    continue;
                }
                if fps[a].is_same_work_family(&fps[b]) {
                    uf_union(&mut parent, a, b);
                }
            }
        }
    }

    // Also link small batches (< 64 books) via direct check in case low-overlap reprints miss LSH band
    if books.len() <= 64 {
        for a in 0..books.len() {
            for b in (a + 1)..books.len() {
                if checked_pairs.insert((a, b)) && fps[a].is_same_work_family(&fps[b]) {
                    uf_union(&mut parent, a, b);
                }
            }
        }
    }

    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in 0..books.len() {
        let root = uf_find(&mut parent, idx);
        groups.entry(root).or_default().push(idx);
    }

    let mut clusters = Vec::with_capacity(groups.len());
    for mut members in groups.into_values() {
        // Elect best base edition: highest overall_confidence, then highest word_count, then lowest index
        members.sort_by(|&a, &b| {
            books[b]
                .provenance
                .overall_confidence
                .cmp(&books[a].provenance.overall_confidence)
                .then_with(|| fps[b].word_count.cmp(&fps[a].word_count))
                .then_with(|| a.cmp(&b))
        });
        let base_index = members[0];
        let mut delta_indices = members[1..].to_vec();
        delta_indices.sort_unstable();
        clusters.push(WorkFamilyCluster {
            base_index,
            delta_indices,
        });
    }
    clusters.sort_by_key(|c| c.base_index);
    clusters
}

fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn uf_union(parent: &mut [usize], a: usize, b: usize) {
    let ra = uf_find(parent, a);
    let rb = uf_find(parent, b);
    if ra != rb {
        if ra < rb {
            parent[rb] = ra;
        } else {
            parent[ra] = rb;
        }
    }
}

fn normalize_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn extract_shingle_hashes(tokens: &[String]) -> Vec<u64> {
    if tokens.is_empty() {
        return vec![];
    }
    let window = if tokens.len() >= 5 {
        5
    } else if tokens.len() >= 3 {
        3
    } else {
        1
    };
    let mut set = BTreeSet::new();
    for slice in tokens.windows(window) {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for (i, tok) in slice.iter().enumerate() {
            if i > 0 {
                h ^= 0x1f;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            for &b in tok.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        set.insert(splitmix64(h));
    }
    set.into_iter().collect()
}

fn minhash_coeffs(perm_idx: usize) -> (u64, u64) {
    let a = splitmix64((perm_idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1)) | 1;
    let b = splitmix64((perm_idx as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9).wrapping_add(0x517c_c1b7_2722_0a95));
    (a, b)
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}
