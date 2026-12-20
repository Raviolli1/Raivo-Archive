//! BEP 52 (BitTorrent v2) per-file SHA-256 Merkle tree root computation.
//!
//! Per BEP 52 and `libtorrent-rasterbar` 2.0:
//! - Files are split into 16 KiB (`16384` byte) blocks (final block may be shorter).
//! - Each block is hashed with SHA-256 to form leaf nodes.
//! - Empty files have no pieces root (`None`).
//! - Single-block files (`len <= 16384`) have `pieces_root == SHA-256(file)`.
//! - Multi-block files pad the leaf layer to the next power of two using
//!   all-zero 32-byte hashes (`[0u8; 32]`), then hash adjacent pairs up to the root.
//!
//! This streaming implementation uses `O(log N)` memory instead of buffering all
//! leaf hashes, making it safe for multi-gigabyte containers and textbooks.

use sha2::{Digest, Sha256};
use std::io::{self, Read};

/// Standard BitTorrent v2 block size: 16 KiB.
pub const BEP52_BLOCK_SIZE: usize = 16 * 1024;

/// Streaming BEP 52 Merkle tree builder using `O(log N)` memory.
#[derive(Debug, Clone)]
pub struct Bep52Hasher {
    block_hasher: Sha256,
    block_bytes: usize,
    total_bytes: u64,
    /// Binary carry-chain of completed power-of-two subtrees at each height.
    /// `peaks[h]` holds a completed subtree root of `2^h` leaves, if present.
    peaks: Vec<Option<[u8; 32]>>,
}

impl Default for Bep52Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Bep52Hasher {
    /// Creates a new streaming BEP 52 hasher.
    pub fn new() -> Self {
        Self {
            block_hasher: Sha256::new(),
            block_bytes: 0,
            total_bytes: 0,
            peaks: Vec::new(),
        }
    }

    /// Feeds bytes into the hasher.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        while !data.is_empty() {
            let remaining = BEP52_BLOCK_SIZE - self.block_bytes;
            let take = remaining.min(data.len());
            self.block_hasher.update(&data[..take]);
            self.block_bytes += take;
            data = &data[take..];

            if self.block_bytes == BEP52_BLOCK_SIZE {
                let leaf: [u8; 32] = self.block_hasher.finalize_reset().into();
                self.block_bytes = 0;
                self.push_leaf(leaf);
            }
        }
    }

    /// Returns total bytes fed so far.
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    fn push_leaf(&mut self, mut node: [u8; 32]) {
        let mut level = 0;
        loop {
            if level >= self.peaks.len() {
                self.peaks.push(Some(node));
                return;
            }
            match self.peaks[level].take() {
                None => {
                    self.peaks[level] = Some(node);
                    return;
                }
                Some(left) => {
                    node = hash_pair(&left, &node);
                    level += 1;
                }
            }
        }
    }

    /// Finalizes the Merkle tree and returns the 32-byte BEP 52 `pieces root`,
    /// or `None` if zero bytes were hashed.
    pub fn finalize(mut self) -> Option<[u8; 32]> {
        if self.total_bytes == 0 {
            return None;
        }
        if self.block_bytes > 0 {
            let leaf: [u8; 32] = self.block_hasher.finalize_reset().into();
            self.block_bytes = 0;
            self.push_leaf(leaf);
        }

        // Collapse peaks upward by padding missing right subtrees with the
        // zero-leaf subtree root at each level.
        let mut zero_subtree = [0u8; 32];
        let mut acc: Option<[u8; 32]> = None;

        let last_level = self.peaks.len().saturating_sub(1);
        for (level, peak) in self.peaks.into_iter().enumerate() {
            if level > 0 {
                zero_subtree = hash_pair(&zero_subtree, &zero_subtree);
            }
            match (peak, acc) {
                (None, None) => {}
                (Some(p), None) => {
                    if level == last_level {
                        acc = Some(p);
                    } else {
                        acc = Some(hash_pair(&p, &zero_subtree));
                    }
                }
                (None, Some(a)) => {
                    acc = Some(hash_pair(&a, &zero_subtree));
                }
                (Some(p), Some(a)) => {
                    acc = Some(hash_pair(&p, &a));
                }
            }
        }

        acc
    }
}

/// Computes `SHA-256(left || right)`.
#[inline]
pub fn hash_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// Computes the BEP 52 Merkle root from any `Read` stream.
pub fn compute_merkle_root<R: Read>(mut reader: R) -> io::Result<Option<[u8; 32]>> {
    let mut hasher = Bep52Hasher::new();
    let mut buf = vec![0u8; BEP52_BLOCK_SIZE * 4];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Naive reference BEP 52 implementation for equivalence testing.
    fn naive_bep52_root(data: &[u8]) -> Option<[u8; 32]> {
        if data.is_empty() {
            return None;
        }
        let mut layer: Vec<[u8; 32]> = data
            .chunks(BEP52_BLOCK_SIZE)
            .map(|chunk| Sha256::digest(chunk).into())
            .collect();
        if layer.len() == 1 {
            return Some(layer[0]);
        }
        let target = layer.len().next_power_of_two();
        layer.resize(target, [0u8; 32]);
        while layer.len() > 1 {
            let mut next = Vec::with_capacity(layer.len() / 2);
            for pair in layer.as_chunks::<2>().0 {
                next.push(hash_pair(&pair[0], &pair[1]));
            }
            layer = next;
        }
        Some(layer[0])
    }

    #[test]
    fn empty_file_has_no_root() {
        let h = Bep52Hasher::new();
        assert_eq!(h.finalize(), None);
    }

    #[test]
    fn single_block_equals_sha256() {
        let data = b"hello decentralized library";
        let mut h = Bep52Hasher::new();
        h.update(data);
        let root = h.finalize().unwrap();
        let direct: [u8; 32] = Sha256::digest(data).into();
        assert_eq!(root, direct);
    }

    #[test]
    fn streaming_matches_naive_across_block_counts() {
        // Test 1, 2, 3, 4, 5, 7, 8, 9, 13 blocks with unaligned chunking
        for num_blocks in [1usize, 2, 3, 4, 5, 7, 8, 9, 13] {
            let total_len = num_blocks * BEP52_BLOCK_SIZE - 137;
            let data: Vec<u8> = (0..total_len).map(|i| ((i * 31 + 7) % 251) as u8).collect();

            let mut h = Bep52Hasher::new();
            // Feed in awkward prime-sized chunks
            for chunk in data.chunks(1009) {
                h.update(chunk);
            }
            let streaming_root = h.finalize();
            let reference_root = naive_bep52_root(&data);
            assert_eq!(
                streaming_root, reference_root,
                "mismatch for {num_blocks} blocks (len={total_len})"
            );
        }
    }

    #[test]
    fn exact_16kib_plus_1_byte_matches_bep52() {
        // Classic boundary case: 16385 bytes -> 2 blocks
        let data = vec![b'x'; BEP52_BLOCK_SIZE + 1];
        let mut h = Bep52Hasher::new();
        h.update(&data);
        assert_eq!(h.finalize(), naive_bep52_root(&data));
    }
}
