//! Self-Contained RWKV World 65k Byte-Trie Tokenizer (`rwkv_vocab_v20230424` compatible).
//!
//! Embedded directly inside `.rnlm` (`RNLM2`) artifacts (zstd-compressed, verified under the
//! model's canonical SHA-256) so decoding requires zero external vocab files for 50-year archival
//! permanence.
//!
//! Guarantees:
//! - Token `0` is reserved for BOS/special (`b""`), never emitted by [`RwkvWorldTokenizer::encode_bytes`].
//! - Every single byte `0x00..=0xFF` has an explicit single-byte fallback token (`id > 0`),
//!   guaranteeing exact bijection `decode_tokens(encode_bytes(x)) == x` on **arbitrary binary buffers
//!   including invalid UTF-8 and NUL bytes** (e.g. `.rbk` binary CBOR).
//! - Linear-time greedy longest-match byte trie matching BlinkDL's `TRIE_TOKENIZER.encodeBytes`.
//! - Compact flat CSR arena (~2.4 MiB RAM for a full 65,536-entry vocabulary).

use crate::error::NeuralCodecError;
use crate::math::MAX_RNLM2_VOCAB_SIZE;

/// Reserved BOS / sequence-start token ID (`0`).
pub const RWKV7_BOS_TOKEN: u16 = 0;

/// Maximum uncompressed vocab table payload allowed when decoding from an `.rnlm` binary (16 MiB).
pub const MAX_VOCAB_RAW_BYTES: usize = 16 * 1024 * 1024;

/// Maximum byte length of any single token string.
pub const MAX_TOKEN_BYTE_LEN: usize = 512;

#[derive(Debug, Clone, Copy)]
struct TrieNode {
    edge_start: u32,
    edge_len: u16,
    /// Non-zero token ID if this trie node terminates a valid token, else `0`.
    token_id: u16,
}

/// Pure-Rust linear-time greedy longest-match byte trie tokenizer embedded inside `RNLM2` models.
#[derive(Debug, Clone)]
pub struct RwkvWorldTokenizer {
    vocab_size: usize,
    token_bytes: Vec<u8>,
    token_offsets: Vec<u32>,
    root_edges: [u32; 256],
    nodes: Vec<TrieNode>,
    edge_bytes: Vec<u8>,
    edge_targets: Vec<u32>,
}

impl PartialEq for RwkvWorldTokenizer {
    fn eq(&self, other: &Self) -> bool {
        self.vocab_size == other.vocab_size
            && self.token_offsets == other.token_offsets
            && self.token_bytes == other.token_bytes
    }
}

impl Eq for RwkvWorldTokenizer {}

struct BuildNode {
    children: Vec<(u8, usize)>,
    token_id: u16,
}

impl RwkvWorldTokenizer {
    /// Builds a verified byte-trie tokenizer from a full `0..vocab_size` token byte table.
    ///
    /// Rules enforced strictly:
    /// - `257 <= tokens.len() <= 65_536`
    /// - `tokens[0]` MUST be empty (BOS/special slot)
    /// - No two active tokens (`id > 0`) may map to the exact same non-empty byte sequence
    /// - Every single byte `0x00..=0xFF` MUST exist as an active length-1 token (`id > 0`)
    pub fn from_token_table(tokens: Vec<Vec<u8>>) -> Result<Self, NeuralCodecError> {
        let vocab_size = tokens.len();
        if !(257..=MAX_RNLM2_VOCAB_SIZE).contains(&vocab_size) {
            return Err(NeuralCodecError::InvalidTokenizer(format!(
                "vocab_size must be in 257..={MAX_RNLM2_VOCAB_SIZE}, got {vocab_size}"
            )));
        }
        if !tokens[0].is_empty() {
            return Err(NeuralCodecError::InvalidTokenizer(
                "token 0 (BOS) must have empty byte representation".into(),
            ));
        }

        let mut build_nodes: Vec<BuildNode> = vec![BuildNode {
            children: Vec::new(),
            token_id: 0,
        }];
        let mut seen_single_byte = [false; 256];
        let mut total_bytes = 0usize;

        for (id, bytes) in tokens.iter().enumerate() {
            if bytes.len() > MAX_TOKEN_BYTE_LEN {
                return Err(NeuralCodecError::InvalidTokenizer(format!(
                    "token {id} length {} exceeds max {MAX_TOKEN_BYTE_LEN}",
                    bytes.len()
                )));
            }
            total_bytes += bytes.len();
            if id == 0 || bytes.is_empty() {
                continue;
            }
            if bytes.len() == 1 {
                seen_single_byte[bytes[0] as usize] = true;
            }
            let mut cur = 0usize;
            for &b in bytes {
                let next = match build_nodes[cur].children.binary_search_by_key(&b, |&(k, _)| k) {
                    Ok(pos) => build_nodes[cur].children[pos].1,
                    Err(pos) => {
                        let new_idx = build_nodes.len();
                        build_nodes.push(BuildNode {
                            children: Vec::new(),
                            token_id: 0,
                        });
                        build_nodes[cur].children.insert(pos, (b, new_idx));
                        new_idx
                    }
                };
                cur = next;
            }
            if build_nodes[cur].token_id != 0 {
                return Err(NeuralCodecError::InvalidTokenizer(format!(
                    "duplicate byte sequence for tokens {} and {}",
                    build_nodes[cur].token_id, id
                )));
            }
            build_nodes[cur].token_id = id as u16;
        }

        if let Some(missing) = seen_single_byte.iter().position(|&present| !present) {
            return Err(NeuralCodecError::InvalidTokenizer(format!(
                "vocabulary missing single-byte fallback token for byte 0x{missing:02x}"
            )));
        }

        // Flatten token byte storage
        let mut token_bytes = Vec::with_capacity(total_bytes);
        let mut token_offsets = Vec::with_capacity(vocab_size + 1);
        token_offsets.push(0u32);
        for bytes in &tokens {
            token_bytes.extend_from_slice(bytes);
            token_offsets.push(token_bytes.len() as u32);
        }

        // Flatten trie into compact CSR arrays
        let mut root_edges = [0u32; 256];
        for &(b, child) in &build_nodes[0].children {
            root_edges[b as usize] = child as u32;
        }
        let total_edges: usize = build_nodes.iter().skip(1).map(|n| n.children.len()).sum();
        let mut nodes = Vec::with_capacity(build_nodes.len());
        let mut edge_bytes = Vec::with_capacity(total_edges);
        let mut edge_targets = Vec::with_capacity(total_edges);

        // Node 0 is root (edges accessed directly via `root_edges`)
        nodes.push(TrieNode {
            edge_start: 0,
            edge_len: 0,
            token_id: 0,
        });
        for bn in build_nodes.iter().skip(1) {
            let start = edge_bytes.len() as u32;
            let len = bn.children.len() as u16;
            for &(b, target) in &bn.children {
                edge_bytes.push(b);
                edge_targets.push(target as u32);
            }
            nodes.push(TrieNode {
                edge_start: start,
                edge_len: len,
                token_id: bn.token_id,
            });
        }

        Ok(Self {
            vocab_size,
            token_bytes,
            token_offsets,
            root_edges,
            nodes,
            edge_bytes,
            edge_targets,
        })
    }

    /// Convenience deterministic constructor for tests & small synthetic models:
    /// - token `0`: BOS (`b""`)
    /// - tokens `1..=255`: single bytes `0x01..=0xFF` (matching `rwkv_vocab_v20230424`)
    /// - token `256`: single byte `0x00`
    /// - tokens `257..`: multi-byte `extra_tokens` (deduplicated)
    pub fn byte_level_with_extras(extra_tokens: &[&[u8]]) -> Result<Self, NeuralCodecError> {
        let mut table: Vec<Vec<u8>> = Vec::with_capacity(257 + extra_tokens.len());
        table.push(Vec::new()); // 0 = BOS
        for b in 1u8..=255u8 {
            table.push(vec![b]);
        }
        table.push(vec![0u8]); // 256 = NUL byte fallback
        for &tok in extra_tokens {
            if tok.len() >= 2 && !table.iter().any(|existing| existing.as_slice() == tok) {
                table.push(tok.to_vec());
            }
        }
        Self::from_token_table(table)
    }

    #[inline]
    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    /// Returns the raw byte slice for `token_id` (empty for BOS `0` or unused reserved slots).
    #[inline]
    pub fn token_bytes(&self, token_id: u16) -> Option<&[u8]> {
        let idx = token_id as usize;
        if idx >= self.vocab_size {
            return None;
        }
        let lo = self.token_offsets[idx] as usize;
        let hi = self.token_offsets[idx + 1] as usize;
        Some(&self.token_bytes[lo..hi])
    }

    /// Encodes arbitrary raw bytes (including UTF-8, `.rbk` binary CBOR, NULs, invalid UTF-8)
    /// into a token sequence via linear-time greedy longest-match trie traversal.
    pub fn encode_bytes(&self, data: &[u8]) -> Vec<u16> {
        if data.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(data.len() / 2 + 4);
        let mut i = 0usize;
        let n = data.len();

        while i < n {
            let mut node_idx = self.root_edges[data[i] as usize] as usize;
            debug_assert!(node_idx != 0, "every byte 0..=255 must exist in trie root");
            let mut best_tok = self.nodes[node_idx].token_id;
            debug_assert!(best_tok != 0, "every single byte must terminate a fallback token");
            let mut best_end = i + 1;

            let mut j = i + 1;
            while j < n {
                let node = self.nodes[node_idx];
                let edge_len = node.edge_len as usize;
                if edge_len == 0 {
                    break;
                }
                let start = node.edge_start as usize;
                let edges = &self.edge_bytes[start..start + edge_len];
                let needle = data[j];
                let found_pos = if edge_len <= 8 {
                    edges.iter().position(|&b| b == needle)
                } else {
                    edges.binary_search(&needle).ok()
                };
                let Some(pos) = found_pos else {
                    break;
                };
                node_idx = self.edge_targets[start + pos] as usize;
                j += 1;
                let tid = self.nodes[node_idx].token_id;
                if tid != 0 {
                    best_tok = tid;
                    best_end = j;
                }
            }

            out.push(best_tok);
            i = best_end;
        }
        out
    }

    /// Decodes a sequence of emitted token IDs back into the exact original raw byte buffer.
    /// Rejects out-of-range, BOS (`0`), or unused empty token slots.
    pub fn decode_tokens(&self, tokens: &[u16]) -> Result<Vec<u8>, NeuralCodecError> {
        let mut out = Vec::with_capacity(tokens.len() * 3);
        for &tok in tokens {
            let Some(bytes) = self.token_bytes(tok) else {
                return Err(NeuralCodecError::InvalidTokenizer(format!(
                    "token ID {tok} out of range for vocab_size {}",
                    self.vocab_size
                )));
            };
            if bytes.is_empty() {
                return Err(NeuralCodecError::InvalidTokenizer(format!(
                    "unexpected BOS or empty reserved token ID {tok} in decoded stream"
                )));
            }
            out.extend_from_slice(bytes);
        }
        Ok(out)
    }

    /// Encodes the canonical uncompressed vocab table:
    /// `[vocab_size: u32 LE] ([byte_len: u16 LE][bytes: byte_len]) * vocab_size`.
    pub fn encode_vocab_table_raw(&self) -> Vec<u8> {
        let mut raw = Vec::with_capacity(4 + self.vocab_size * 2 + self.token_bytes.len());
        raw.extend_from_slice(&(self.vocab_size as u32).to_le_bytes());
        for idx in 0..self.vocab_size {
            let lo = self.token_offsets[idx] as usize;
            let hi = self.token_offsets[idx + 1] as usize;
            let slice = &self.token_bytes[lo..hi];
            raw.extend_from_slice(&(slice.len() as u16).to_le_bytes());
            raw.extend_from_slice(slice);
        }
        raw
    }

    /// Decodes a canonical uncompressed vocab table and constructs the verified byte trie.
    pub fn decode_vocab_table_raw(raw: &[u8]) -> Result<Self, NeuralCodecError> {
        if raw.len() < 4 {
            return Err(NeuralCodecError::InvalidTokenizer(
                "truncated vocab table header".into(),
            ));
        }
        let vocab_size = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
        if !(257..=MAX_RNLM2_VOCAB_SIZE).contains(&vocab_size) {
            return Err(NeuralCodecError::InvalidTokenizer(format!(
                "vocab_size {vocab_size} outside valid range 257..={MAX_RNLM2_VOCAB_SIZE}"
            )));
        }
        let mut cursor = 4usize;
        let mut tokens = Vec::with_capacity(vocab_size);
        for id in 0..vocab_size {
            if cursor + 2 > raw.len() {
                return Err(NeuralCodecError::InvalidTokenizer(format!(
                    "truncated token length for id {id}"
                )));
            }
            let len = u16::from_le_bytes([raw[cursor], raw[cursor + 1]]) as usize;
            cursor += 2;
            if len > MAX_TOKEN_BYTE_LEN || cursor + len > raw.len() {
                return Err(NeuralCodecError::InvalidTokenizer(format!(
                    "truncated or oversized token payload for id {id} (len={len})"
                )));
            }
            tokens.push(raw[cursor..cursor + len].to_vec());
            cursor += len;
        }
        if cursor != raw.len() {
            return Err(NeuralCodecError::InvalidTokenizer(format!(
                "trailing {} unexpected bytes in vocab table",
                raw.len() - cursor
            )));
        }
        Self::from_token_table(tokens)
    }

    /// Compresses the canonical vocab table with zstd for embedding inside `RNLM2`.
    pub fn encode_vocab_zstd(&self, level: i32) -> Result<Vec<u8>, NeuralCodecError> {
        let raw = self.encode_vocab_table_raw();
        zstd::bulk::compress(&raw, level).map_err(|e| {
            NeuralCodecError::InvalidTokenizer(format!("zstd compress vocab table failed: {e}"))
        })
    }

    /// Decompresses and verifies an embedded zstd vocab table from `RNLM2`.
    pub fn decode_vocab_zstd(
        compressed: &[u8],
        expected_vocab_size: usize,
    ) -> Result<Self, NeuralCodecError> {
        let raw = zstd::bulk::decompress(compressed, MAX_VOCAB_RAW_BYTES).map_err(|e| {
            NeuralCodecError::InvalidTokenizer(format!("zstd decompress vocab table failed: {e}"))
        })?;
        let tok = Self::decode_vocab_table_raw(&raw)?;
        if tok.vocab_size() != expected_vocab_size {
            return Err(NeuralCodecError::InvalidTokenizer(format!(
                "vocab_size mismatch: header declares {expected_vocab_size}, table has {}",
                tok.vocab_size()
            )));
        }
        Ok(tok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trie_tokenizer_greedy_longest_match_and_bijection_on_arbitrary_bytes() {
        let extras: &[&[u8]] = &[
            b"th",
            b"the",
            b"the ",
            b"The ",
            b"in ",
            b"ing",
            b"tion",
            b"[lang=",
            b"][year=",
            b"observatory",
            "日本語".as_bytes(),
            "Привет".as_bytes(),
            "العربية".as_bytes(),
            &[0x00, 0xFF, 0xFE, 0x80],
        ];
        let tok = RwkvWorldTokenizer::byte_level_with_extras(extras).unwrap();
        assert_eq!(tok.vocab_size(), 257 + extras.len());

        // Verify greedy longest match prefers "the " over "the" -> " "
        let tokens = tok.encode_bytes(b"the observatory");
        assert_eq!(tok.token_bytes(tokens[0]).unwrap(), b"the ");
        assert_eq!(tok.token_bytes(tokens[1]).unwrap(), b"observatory");
        assert_eq!(tokens.len(), 2);
        assert_eq!(tok.decode_tokens(&tokens).unwrap(), b"the observatory");

        // Verify exact bijection on multilingual UTF-8, NULs, invalid UTF-8, binary CBOR-like payloads
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            vec![0x00],
            vec![0xFF],
            (0u8..=255u8).collect(),
            b"[lang=ja][year=2025] \xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e + \xd0\x9f\xd1\x80\xd0\xb8\xd0\xb2\xd0\xb5\xd1\x82 + \xd8\xa7\xd9\x84\xd8\xb9\xd8\xb1\xd8\xa8\xd9\x8a\xd8\xa9 + \xf0\x9f\x93\x9a".to_vec(),
            vec![0xFF, 0xFE, 0x00, 0x00, 0x80, 0xC0, 0xAF, 0x00, 0xFF, 0xFE, 0x80, 0x01, 0x02],
        ];
        for case in cases {
            let ids = tok.encode_bytes(&case);
            assert!(!ids.contains(&RWKV7_BOS_TOKEN), "BOS token 0 must never be emitted");
            let back = tok.decode_tokens(&ids).unwrap();
            assert_eq!(back, case);
        }

        // Verify zstd serialization round-trip
        let z = tok.encode_vocab_zstd(6).unwrap();
        let reloaded = RwkvWorldTokenizer::decode_vocab_zstd(&z, tok.vocab_size()).unwrap();
        assert_eq!(reloaded, tok);
        assert_eq!(reloaded.encode_bytes(b"the observatory"), tokens);

        // Reject BOS or out-of-range tokens on decode
        assert!(tok.decode_tokens(&[0]).is_err());
        assert!(tok.decode_tokens(&[tok.vocab_size() as u16]).is_err());
    }

    #[test]
    fn rejects_incomplete_or_duplicate_vocab_tables() {
        // Missing byte 0x00
        let mut missing_nul: Vec<Vec<u8>> = vec![Vec::new()];
        for b in 1u8..=255u8 {
            missing_nul.push(vec![b]);
        }
        missing_nul.push(b"extra".to_vec());
        assert!(RwkvWorldTokenizer::from_token_table(missing_nul).is_err());

        // Duplicate token byte string
        let mut dup: Vec<Vec<u8>> = vec![Vec::new()];
        for b in 0u8..=255u8 {
            dup.push(vec![b]);
        }
        dup.push(b"ab".to_vec());
        dup.push(b"ab".to_vec());
        assert!(RwkvWorldTokenizer::from_token_table(dup).is_err());
    }
}
