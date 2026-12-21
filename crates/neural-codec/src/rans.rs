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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::logits_to_cdf_12bit;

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
}
