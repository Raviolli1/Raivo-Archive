//! Exact 32-Bit Streaming rANS (Range Asymmetric Numeral Systems) Entropy Coder.
//!
//! Parameters:
//! - State `x: u32`, renormalization lower bound `RANS_L = 1 << 23` (`8,388,608`)
//! - Byte renormalization (`b = 256`, 8 bits per emit/consume)
//! - 12-bit cumulative probability precision (`PROB_BITS = 12`, `PROB_SCALE = 4096`)
//! - Zero floating-point operations; mathematically 100% lossless bijection for all byte sequences.

use crate::error::NeuralCodecError;
use crate::math::{PROB_BITS, PROB_SCALE};

/// Lower bound of the normalized 32-bit rANS state (`2^23`).
pub const RANS_L: u32 = 1 << 23;
const PROB_MASK: u32 = PROB_SCALE - 1;

/// Recorded `(cdf_start, freq)` pair for a single symbol during the forward predictor pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RansSymbol {
    pub start: u16,
    pub freq: u16,
}

/// Encodes a sequence of `(start, freq)` symbols in reverse order into a compact rANS byte stream.
pub fn encode_rans_symbols(symbols: &[RansSymbol]) -> Result<Vec<u8>, NeuralCodecError> {
    if symbols.is_empty() {
        return Ok(Vec::new());
    }
    let mut state: u32 = RANS_L;
    let mut rev_bytes: Vec<u8> = Vec::with_capacity(symbols.len() / 2 + 8);

    for sym in symbols.iter().rev() {
        let freq = sym.freq as u32;
        let start = sym.start as u32;
        if freq == 0 || start + freq > PROB_SCALE {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "invalid rANS symbol range start={start}, freq={freq}"
            )));
        }
        // `((RANS_L >> 12) << 8) * freq <= 2^31 < u32::MAX` (strictly overflow-free!)
        let x_max = ((RANS_L >> PROB_BITS) << 8) * freq;
        while state >= x_max {
            rev_bytes.push((state & 0xff) as u8);
            state >>= 8;
        }
        state = ((state / freq) << PROB_BITS) + (state % freq) + start;
    }

    // Emit final 32-bit state in little-endian, then reverse so decoder reads big-endian MSB first
    rev_bytes.extend_from_slice(&state.to_le_bytes());
    rev_bytes.reverse();
    Ok(rev_bytes)
}

/// Streaming forward-order 32-bit rANS decoder.
pub struct RansDecoder<'a> {
    data: &'a [u8],
    cursor: usize,
    state: u32,
}

impl<'a> RansDecoder<'a> {
    /// Initializes a decoder over an encoded rANS stream (non-empty).
    pub fn new(data: &'a [u8]) -> Result<Self, NeuralCodecError> {
        if data.len() < 4 {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "rANS bitstream too short ({} < 4 bytes)",
                data.len()
            )));
        }
        let state = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        if state < RANS_L {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "invalid initial rANS state {state:#010x} (< RANS_L)"
            )));
        }
        Ok(Self {
            data,
            cursor: 4,
            state,
        })
    }

    /// Decodes the next byte given the predictor's exact 12-bit cumulative distribution `cdf[0..=256]`.
    #[inline]
    pub fn decode_symbol(&mut self, cdf: &[u16; 257]) -> Result<u8, NeuralCodecError> {
        let slot = (self.state & PROB_MASK) as u16;
        // Binary search for unique `s in 0..256` such that `cdf[s] <= slot < cdf[s + 1]`
        let mut lo = 0usize;
        let mut hi = 256usize;
        while lo + 1 < hi {
            let mid = (lo + hi) >> 1;
            if cdf[mid] <= slot {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let sym = lo;
        let start = cdf[sym] as u32;
        let freq = (cdf[sym + 1] - cdf[sym]) as u32;
        if freq == 0 {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "zero-frequency symbol {sym} in CDF"
            )));
        }

        self.state = freq * (self.state >> PROB_BITS) + (slot as u32) - start;
        while self.state < RANS_L {
            if self.cursor >= self.data.len() {
                return Err(NeuralCodecError::RansIntegrity(
                    "unexpected EOF during rANS renormalization".into(),
                ));
            }
            self.state = (self.state << 8) | (self.data[self.cursor] as u32);
            self.cursor += 1;
        }
        Ok(sym as u8)
    }

    /// Verifies exact termination (`state == RANS_L` and every stream byte consumed).
    pub fn finish(self) -> Result<(), NeuralCodecError> {
        if self.state != RANS_L || self.cursor != self.data.len() {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "corrupted rANS stream end: state={:#010x} (expected {RANS_L:#010x}), cursor={}/{}",
                self.state,
                self.cursor,
                self.data.len()
            )));
        }
        Ok(())
    }
}

// ============================================================================
// 64-Bit 24-Bit-Precision Streaming rANS for RNS2 (up to 65,536-token vocabularies)
// ============================================================================

use crate::math::{PROB_BITS_24, PROB_SCALE_24};

/// Lower bound of the normalized 64-bit rANS state (`2^31`).
/// With 16-bit renormalization (`b = 65_536`) and 24-bit CDF (`M = 2^24`),
/// `((RANS64_L >> 24) << 16) * freq <= 2^47 << u64::MAX` (strictly overflow-free!).
pub const RANS64_L: u64 = 1u64 << 31;
const RANS64_UPPER: u64 = RANS64_L << 16;
const PROB_MASK_24: u64 = PROB_SCALE_24 - 1;

/// Recorded 24-bit `(cdf_start, freq)` pair for a single `RNS2` token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rans64Symbol {
    pub start: u32,
    pub freq: u32,
}

/// 24-bit CDF paired with a 12-bit coarse bucket index (`[u16; 4096]`) cutting symbol search to ~3-4 steps.
#[derive(Debug, Clone)]
pub struct Cdf24Index {
    pub cdf: Vec<u32>,
    buckets: [u16; 4096],
}

impl Cdf24Index {
    pub fn new(cdf: Vec<u32>) -> Result<Self, NeuralCodecError> {
        if cdf.len() < 2 || cdf.len() > 65_537 {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "invalid 24-bit CDF length {}",
                cdf.len()
            )));
        }
        let v = cdf.len() - 1;
        if cdf[0] != 0 || cdf[v] != PROB_SCALE_24 as u32 {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "invalid 24-bit CDF endpoints [{}, {}]",
                cdf[0], cdf[v]
            )));
        }
        let mut buckets = [0u16; 4096];
        let mut s = 0usize;
        for (b, bucket_slot) in buckets.iter_mut().enumerate() {
            let threshold = (b as u32) << 12;
            while s + 1 < v && cdf[s + 1] <= threshold {
                s += 1;
            }
            *bucket_slot = s as u16;
        }
        Ok(Self { cdf, buckets })
    }

    #[inline]
    pub fn lookup(&self, slot: u32) -> usize {
        let v = self.cdf.len() - 1;
        let b = (slot >> 12) as usize;
        let mut lo = self.buckets[b] as usize;
        let mut hi = if b + 1 < 4096 {
            (self.buckets[b + 1] as usize + 1).min(v)
        } else {
            v
        };
        while lo + 1 < hi {
            let mid = (lo + hi) >> 1;
            if self.cdf[mid] <= slot {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    }
}

/// Encodes a sequence of 24-bit `(start, freq)` token symbols in reverse order into a 64-bit rANS stream.
///
/// Layout: `[initial_state: u64 BE][u16 BE renorm words...]`. Empty input encodes to `Vec::new()`.
pub fn encode_rans64_24bit(symbols: &[Rans64Symbol]) -> Result<Vec<u8>, NeuralCodecError> {
    if symbols.is_empty() {
        return Ok(Vec::new());
    }
    let mut state: u64 = RANS64_L;
    let mut rev_words: Vec<u16> = Vec::with_capacity(symbols.len() + 8);

    for sym in symbols.iter().rev() {
        let freq = sym.freq as u64;
        let start = sym.start as u64;
        if freq == 0 || start + freq > PROB_SCALE_24 {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "invalid 24-bit rANS symbol range start={start}, freq={freq}"
            )));
        }
        // `((RANS64_L >> 24) << 16) * freq = (1 << 23) * freq <= 2^47 << u64::MAX`
        let x_max = ((RANS64_L >> PROB_BITS_24) << 16) * freq;
        while state >= x_max {
            rev_words.push((state & 0xFFFF) as u16);
            state >>= 16;
        }
        state = ((state / freq) << PROB_BITS_24) + (state % freq) + start;
    }

    let mut out = Vec::with_capacity(8 + rev_words.len() * 2);
    out.extend_from_slice(&state.to_be_bytes());
    for &w in rev_words.iter().rev() {
        out.extend_from_slice(&w.to_be_bytes());
    }
    Ok(out)
}

/// Streaming forward-order 64-bit 24-bit-precision rANS decoder for `RNS2`.
pub struct Rans64Decoder<'a> {
    data: &'a [u8],
    cursor: usize,
    state: u64,
}

impl<'a> Rans64Decoder<'a> {
    /// Initializes a 64-bit rANS decoder over a non-empty `RNS2` chunk payload.
    pub fn new(data: &'a [u8]) -> Result<Self, NeuralCodecError> {
        if data.len() < 8 {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "64-bit rANS bitstream too short ({} < 8 bytes)",
                data.len()
            )));
        }
        if !(data.len() - 8).is_multiple_of(2) {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "64-bit rANS bitstream has odd trailing byte (len={})",
                data.len()
            )));
        }
        let state = u64::from_be_bytes(data[0..8].try_into().unwrap());
        if !(RANS64_L..RANS64_UPPER).contains(&state) {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "invalid initial 64-bit rANS state {state:#018x}"
            )));
        }
        Ok(Self {
            data,
            cursor: 8,
            state,
        })
    }

    /// Decodes the next token ID (`0..V`) given the predictor's exact 24-bit CDF (`cdf[0..=V]`).
    #[inline]
    pub fn decode_symbol(&mut self, cdf: &[u32]) -> Result<u16, NeuralCodecError> {
        if cdf.len() < 2 || cdf.len() > 65_537 {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "invalid 24-bit CDF length {}",
                cdf.len()
            )));
        }
        let v = cdf.len() - 1;
        let slot = (self.state & PROB_MASK_24) as u32;
        let mut lo = 0usize;
        let mut hi = v;
        while lo + 1 < hi {
            let mid = (lo + hi) >> 1;
            if cdf[mid] <= slot {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        self.advance_state(cdf, lo, slot)
    }

    /// Decodes the next token ID using a pre-indexed [`Cdf24Index`] (~3-4 comparisons per token).
    #[inline]
    pub fn decode_symbol_indexed(&mut self, indexed: &Cdf24Index) -> Result<u16, NeuralCodecError> {
        let slot = (self.state & PROB_MASK_24) as u32;
        let sym = indexed.lookup(slot);
        self.advance_state(&indexed.cdf, sym, slot)
    }

    #[inline]
    fn advance_state(
        &mut self,
        cdf: &[u32],
        sym: usize,
        slot: u32,
    ) -> Result<u16, NeuralCodecError> {
        let start = cdf[sym] as u64;
        let end = cdf[sym + 1] as u64;
        if end <= start {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "zero-frequency token {sym} in 24-bit CDF"
            )));
        }
        let freq = end - start;
        self.state = freq * (self.state >> PROB_BITS_24) + (slot as u64) - start;
        while self.state < RANS64_L {
            if self.cursor + 2 > self.data.len() {
                return Err(NeuralCodecError::RansIntegrity(
                    "unexpected EOF during 64-bit rANS renormalization".into(),
                ));
            }
            let word = u16::from_be_bytes([self.data[self.cursor], self.data[self.cursor + 1]]) as u64;
            self.state = (self.state << 16) | word;
            self.cursor += 2;
        }
        Ok(sym as u16)
    }

    /// Verifies exact termination (`state == RANS64_L` and every stream byte consumed).
    pub fn finish(self) -> Result<(), NeuralCodecError> {
        if self.state != RANS64_L || self.cursor != self.data.len() {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "corrupted 64-bit rANS stream end: state={:#018x} (expected {RANS64_L:#018x}), cursor={}/{}",
                self.state,
                self.cursor,
                self.data.len()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::{logits_to_cdf_12bit, logits_to_cdf_24bit};

    #[test]
    fn rans_roundtrip_all_256_bytes_skewed_and_pseudo_random() {
        // Skewed distribution heavily favoring ASCII lowercase
        let mut logits = [-4_000i32; 256];
        for b in b'a'..=b'z' {
            logits[b as usize] = 2_000;
        }
        logits[b' ' as usize] = 3_000;
        let cdf = logits_to_cdf_12bit(&logits);

        // Include every byte 0..=255 plus long skewed prose
        let mut msg: Vec<u8> = (0u8..=255u8).collect();
        for _ in 0..40 {
            msg.extend_from_slice(b"the quick brown fox jumps over the lazy archival dog ");
        }

        let symbols: Vec<RansSymbol> = msg
            .iter()
            .map(|&b| {
                let s = b as usize;
                RansSymbol {
                    start: cdf[s],
                    freq: cdf[s + 1] - cdf[s],
                }
            })
            .collect();
        let encoded = encode_rans_symbols(&symbols).unwrap();
        assert!(
            encoded.len() < msg.len(),
            "skewed prose must compress cleanly ({} -> {})",
            msg.len(),
            encoded.len()
        );

        let mut dec = RansDecoder::new(&encoded).unwrap();
        let mut decoded = Vec::with_capacity(msg.len());
        for _ in 0..msg.len() {
            decoded.push(dec.decode_symbol(&cdf).unwrap());
        }
        dec.finish().unwrap();
        assert_eq!(decoded, msg);

        // Single-byte edge case
        let single_sym = [RansSymbol {
            start: cdf[0xff],
            freq: cdf[0x100] - cdf[0xff],
        }];
        let enc1 = encode_rans_symbols(&single_sym).unwrap();
        let mut dec1 = RansDecoder::new(&enc1).unwrap();
        assert_eq!(dec1.decode_symbol(&cdf).unwrap(), 0xff);
        dec1.finish().unwrap();

        // Tampered bit must fail exact finish check or diverge cleanly
        let mut corrupted = encoded.clone();
        corrupted[encoded.len() / 2] ^= 0x80;
        let mut dec_bad = RansDecoder::new(&corrupted).unwrap();
        let mut bad_out = Vec::with_capacity(msg.len());
        let mut failed = false;
        for _ in 0..msg.len() {
            match dec_bad.decode_symbol(&cdf) {
                Ok(b) => bad_out.push(b),
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        if !failed {
            assert!(dec_bad.finish().is_err() || bad_out != msg);
        }
    }

    #[test]
    fn rans64_24bit_roundtrip_65536_vocab_indexed_and_tamper_rejected() {
        // Highly skewed 65,536-token distribution + explicit floor-freq=1 rare token
        let mut logits = vec![-16_384i32; 65_536];
        logits[1..256].fill(4_096);
        logits[300] = 28_000;
        logits[1024] = 24_000;
        logits[65_535] = 16_000;
        let rare_tok = 40_000usize;
        logits[rare_tok] = -80_000;
        let cdf = logits_to_cdf_24bit(&logits);
        let indexed = Cdf24Index::new(cdf.clone()).unwrap();

        // Build diverse token sequence covering min/max/rare/frequent tokens
        let mut tokens: Vec<u16> = Vec::with_capacity(2_048);
        tokens.push(0);
        tokens.push(1);
        tokens.push(65_535);
        for i in 0..512 {
            tokens.push(match i % 7 {
                0..=2 => 300,
                3 | 4 => 1024,
                5 => ((i * 97) % 256) as u16,
                _ => ((i * 131) % 65_536) as u16,
            });
        }

        let symbols: Vec<Rans64Symbol> = tokens
            .iter()
            .map(|&t| {
                let s = t as usize;
                Rans64Symbol {
                    start: cdf[s],
                    freq: cdf[s + 1] - cdf[s],
                }
            })
            .collect();

        let encoded = encode_rans64_24bit(&symbols).unwrap();
        // Verify direct binary-search decode
        let mut dec = Rans64Decoder::new(&encoded).unwrap();
        let mut decoded = Vec::with_capacity(tokens.len());
        for _ in 0..tokens.len() {
            decoded.push(dec.decode_symbol(&cdf).unwrap());
        }
        dec.finish().unwrap();
        assert_eq!(decoded, tokens);

        // Verify coarse-bucket indexed decode produces exact same sequence
        let mut dec_idx = Rans64Decoder::new(&encoded).unwrap();
        let mut decoded_idx = Vec::with_capacity(tokens.len());
        for _ in 0..tokens.len() {
            decoded_idx.push(dec_idx.decode_symbol_indexed(&indexed).unwrap());
        }
        dec_idx.finish().unwrap();
        assert_eq!(decoded_idx, tokens);

        // Empty & single-token edge cases (including minimum freq=1 rare token!)
        assert!(encode_rans64_24bit(&[]).unwrap().is_empty());
        assert_eq!(cdf[rare_tok + 1] - cdf[rare_tok], 1);
        let enc_rare = encode_rans64_24bit(&[Rans64Symbol {
            start: cdf[rare_tok],
            freq: 1,
        }])
        .unwrap();
        let mut dec_rare = Rans64Decoder::new(&enc_rare).unwrap();
        assert_eq!(dec_rare.decode_symbol(&cdf).unwrap(), rare_tok as u16);
        dec_rare.finish().unwrap();

        // Single bit-flip in encoded stream must fail termination or diverge
        let mut tampered = encoded.clone();
        tampered[encoded.len() / 2] ^= 0x01;
        let mut dec_bad = Rans64Decoder::new(&tampered).unwrap();
        let mut bad_out = Vec::with_capacity(tokens.len());
        let mut err_hit = false;
        for _ in 0..tokens.len() {
            match dec_bad.decode_symbol(&cdf) {
                Ok(t) => bad_out.push(t),
                Err(_) => {
                    err_hit = true;
                    break;
                }
            }
        }
        if !err_hit {
            assert!(dec_bad.finish().is_err() || bad_out != tokens);
        }
    }
}
