//! 100% Bit-Exact Integer-Only Fixed-Point Math for Stage B (`NeuralAns`).
//!
//! **Zero floating-point instructions** (`f32`/`f64`) exist anywhere in the inference or
//! probability-table path, guaranteeing bit-identical CDFs across x86_64, ARM64, Apple Silicon,
//! RISC-V, Android, iOS, and WebAssembly for 50-year archival decodability.

/// Fixed-point fractional bits (`Q10`: `1.0 == 1024`).
pub const Q_BITS: u32 = 10;
pub const Q_SCALE: i32 = 1 << Q_BITS;

/// rANS cumulative probability precision (`12 bits`: `M == 4096`).
pub const PROB_BITS: u32 = 12;
pub const PROB_SCALE: u32 = 1 << PROB_BITS;
/// Remaining probability mass after reserving floor `1` for every one of the 256 byte symbols.
const FREE_PROB_MASS: u64 = (PROB_SCALE as u64) - 256;

/// Frozen 65-entry exact integer LUT for `round(1024 * sigmoid(x))` over `x in [-8.0, +8.0]` (step `0.25`).
const SIGMOID_LUT_Q10: [u16; 65] = [
    0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 5, 7, 9, 11, 14, 18, 24, 30, 38, 49, 62, 78, 98, 122, 152,
    187, 228, 275, 329, 387, 448, 512, 576, 637, 695, 749, 796, 837, 872, 902, 926, 946, 962, 975,
    986, 994, 1000, 1006, 1010, 1013, 1015, 1017, 1019, 1020, 1021, 1021, 1022, 1022, 1023, 1023,
    1023, 1023, 1024, 1024,
];

/// Frozen 65-entry exact integer LUT for `round(4096 * 2^(-f))` over `f in [0.0, 1.0]` (step `1/64`).
const EXP2_NEG_FRAC_LUT_Q12: [u16; 65] = [
    4096, 4052, 4008, 3965, 3922, 3880, 3838, 3797, 3756, 3716, 3676, 3636, 3597, 3558, 3520, 3482,
    3444, 3407, 3371, 3334, 3298, 3263, 3228, 3193, 3158, 3124, 3091, 3057, 3025, 2992, 2960, 2928,
    2896, 2865, 2834, 2804, 2774, 2744, 2714, 2685, 2656, 2627, 2599, 2571, 2543, 2516, 2489, 2462,
    2435, 2409, 2383, 2358, 2332, 2307, 2282, 2258, 2233, 2209, 2186, 2162, 2139, 2116, 2093, 2070,
    2048,
];

/// Exact integer floor square root `floor(sqrt(n))`, 100% deterministic across all architectures.
#[inline]
pub fn isqrt_u64(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut bit: u64 = 1u64 << ((63 - n.leading_zeros()) & !1);
    let mut rem = n;
    let mut res = 0u64;
    while bit != 0 {
        let trial = res + bit;
        if rem >= trial {
            rem -= trial;
            res = (res >> 1) + bit;
        } else {
            res >>= 1;
        }
        bit >>= 2;
    }
    res
}

/// Bit-exact integer sigmoid `round(1024 * sigmoid(x_q10 / 1024))` in `[0..=1024]`.
#[inline]
pub fn int_sigmoid_q10(x_q10: i32) -> i32 {
    let clamped = x_q10.clamp(-8_192, 8_192);
    let u = (clamped + 8_192) as u32;
    let idx = (u >> 8) as usize;
    if idx >= 64 {
        return Q_SCALE;
    }
    let frac = u & 255;
    let a = SIGMOID_LUT_Q10[idx] as u32;
    let b = SIGMOID_LUT_Q10[idx + 1] as u32;
    ((a * (256 - frac) + b * frac + 128) >> 8) as i32
}

/// Bit-exact integer `round(4096 * 2^(neg_x_q10 / 1024))` for `neg_x_q10 <= 0`.
#[inline]
pub fn int_exp2_neg_q12(neg_x_q10: i32) -> u32 {
    let mag = (-neg_x_q10.min(0)) as u32;
    let int_part = mag >> Q_BITS;
    if int_part >= 13 {
        return 0;
    }
    let frac_q10 = mag & 1023;
    let idx = (frac_q10 >> 4) as usize;
    let sub = frac_q10 & 15;
    let a = EXP2_NEG_FRAC_LUT_Q12[idx] as u32;
    let b = EXP2_NEG_FRAC_LUT_Q12[idx + 1] as u32;
    let val = (a * (16 - sub) + b * sub + 8) >> 4;
    val >> int_part
}

/// Bit-exact integer `round(4096 * exp(neg_x_q10 / 1024))` for natural-log logits `neg_x_q10 <= 0`.
/// Uses exact fixed-point factor `1477 / 1024 ≈ 1 / ln(2)`.
#[inline]
pub fn int_exp_neg_q12(neg_x_q10: i32) -> u32 {
    let clamped = neg_x_q10.clamp(-16_384, 0);
    let log2_scaled = ((clamped as i64 * 1_477) >> Q_BITS) as i32;
    int_exp2_neg_q12(log2_scaled)
}

/// Converts 256 signed Q10 logits into a bit-exact 12-bit rANS cumulative distribution table (`cdf[0..=256]`).
///
/// Invariants strictly guaranteed for every input:
/// - `cdf[0] == 0` and `cdf[256] == 4096` (`PROB_SCALE`)
/// - `cdf[s + 1] - cdf[s] >= 1` for every byte `s in 0..256` (zero uncodable symbols!)
/// - 100% pure integer math, strictly bit-identical across all CPUs.
pub fn logits_to_cdf_12bit(logits_q10: &[i32; 256]) -> [u16; 257] {
    let mut max_logit = i32::MIN;
    let mut argmax = 0usize;
    for (i, &l) in logits_q10.iter().enumerate() {
        if l > max_logit {
            max_logit = l;
            argmax = i;
        }
    }

    let mut weights = [0u32; 256];
    let mut sum_w = 0u64;
    for (i, &l) in logits_q10.iter().enumerate() {
        let diff = l.saturating_sub(max_logit);
        let w = int_exp_neg_q12(diff);
        weights[i] = w;
        sum_w += w as u64;
    }

    let mut freqs = [1u16; 256];
    let mut used = 256u32;
    let mut any_nonzero = false;
    for i in 0..256 {
        if let Some(extra) = (weights[i] as u64 * FREE_PROB_MASS).checked_div(sum_w) {
            any_nonzero = true;
            let e = extra as u16;
            freqs[i] += e;
            used += e as u32;
        }
    }
    if !any_nonzero {
        // Uniform fallback (`16` per symbol == `4096`)
        freqs.fill(16);
    } else {
        // Deterministically assign exact integer rounding remainder to the top-logit symbol
        let rem = (PROB_SCALE - used) as u16;
        freqs[argmax] += rem;
    }

    let mut cdf = [0u16; 257];
    let mut acc = 0u16;
    for i in 0..256 {
        cdf[i] = acc;
        acc += freqs[i];
    }
    cdf[256] = acc;
    debug_assert_eq!(cdf[256], PROB_SCALE as u16);
    cdf
}

/// Bit-exact integer RMSNorm in Q10 (`out[i] = x[i] / rms(x) * gain_q10[i]`).
pub fn rms_norm_q10(x: &[i32], gain_q10: &[i16], out: &mut [i32]) {
    let d = x.len();
    debug_assert_eq!(d, gain_q10.len());
    debug_assert_eq!(d, out.len());
    if d == 0 {
        return;
    }
    let mut sum_sq: u64 = 0;
    for &v in x {
        let vi = v as i64;
        sum_sq = sum_sq.saturating_add((vi * vi) as u64);
    }
    // `eps = 16` in Q20 prevents divide-by-zero on zero vectors
    let mean_sq = (sum_sq / (d as u64)).saturating_add(16);
    let rms = isqrt_u64(mean_sq).max(1) as i64;
    for i in 0..d {
        // `(x[i] * gain[i]) / rms`: both x and gain are Q10, rms is Q10 -> result is Q10!
        let num = (x[i] as i64) * (gain_q10[i] as i64);
        out[i] = (num / rms).clamp(-32_768, 32_767) as i32;
    }
}

/// Symmetric per-tensor int8 quantized weight matrix (`rows x cols`) with fixed-point `scale_q12`.
///
/// Represents real matrix `W_ij ≈ (weights[i * cols + j] / 128.0) * (scale_q12 / 4096.0)`.
/// Integer matvec `y = W @ x` executes purely in `i64` with arithmetic shift `>> 19` (`12 + 7`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuantizedMatrix {
    pub rows: u32,
    pub cols: u32,
    pub scale_q12: i32,
    pub weights: Vec<i8>,
}

impl QuantizedMatrix {
    /// Creates a zero-initialized quantized matrix.
    pub fn zeros(rows: usize, cols: usize, scale_q12: i32) -> Self {
        Self {
            rows: rows as u32,
            cols: cols as u32,
            scale_q12,
            weights: vec![0i8; rows * cols],
        }
    }

    /// Quantizes an offline `f32` row-major weight slice into a bit-exact frozen `i8` matrix.
    /// (Called ONLY offline during training/export; never called during compression/decompression!)
    pub fn quantize_from_f32(rows: usize, cols: usize, data: &[f32]) -> Self {
        assert_eq!(rows * cols, data.len());
        let max_abs = data
            .iter()
            .fold(0.0f32, |acc, &v| acc.max(v.abs()));
        if max_abs < 1e-8 {
            return Self::zeros(rows, cols, 0);
        }
        // Choose `scale_q12` so `max_abs ≈ (127 / 128) * (scale_q12 / 4096)`
        let scale_q12 = ((max_abs * 4096.0 * (128.0 / 127.0)).round() as i64)
            .clamp(1, i32::MAX as i64) as i32;
        let denom = (scale_q12 as f32) / (4096.0 * 128.0);
        let weights: Vec<i8> = data
            .iter()
            .map(|&v| (v / denom).round().clamp(-127.0, 127.0) as i8)
            .collect();
        Self {
            rows: rows as u32,
            cols: cols as u32,
            scale_q12,
            weights,
        }
    }

    /// Bit-exact integer matrix-vector product `out_q10 = W @ x_q10` (all `i32`/`i64`, zero float).
    pub fn matvec_q10(&self, x_q10: &[i32], out_q10: &mut [i32]) {
        let rows = self.rows as usize;
        let cols = self.cols as usize;
        debug_assert_eq!(x_q10.len(), cols);
        debug_assert_eq!(out_q10.len(), rows);
        let scale = self.scale_q12 as i64;
        if scale == 0 {
            out_q10.fill(0);
            return;
        }
        for r in 0..rows {
            let row = &self.weights[r * cols..(r + 1) * cols];
            let mut acc: i64 = 0;
            for (&w, &xi) in row.iter().zip(x_q10.iter()) {
                acc += (w as i64) * (xi as i64);
            }
            out_q10[r] = ((acc * scale) >> 19).clamp(-32_768, 32_767) as i32;
        }
    }

    /// Bit-exact integer embedding row lookup in Q10 (`out[j] = W[row, j] * 1024`).
    pub fn row_q10(&self, row_idx: usize, out_q10: &mut [i32]) {
        let cols = self.cols as usize;
        debug_assert_eq!(out_q10.len(), cols);
        let scale = self.scale_q12 as i64;
        if scale == 0 {
            out_q10.fill(0);
            return;
        }
        let row = &self.weights[row_idx * cols..(row_idx + 1) * cols];
        // `w / 128 * scale / 4096 * 1024 = (w * scale) >> 9`
        for (o, &w) in out_q10.iter_mut().zip(row.iter()) {
            *o = (((w as i64) * scale) >> 9).clamp(-32_768, 32_767) as i32;
        }
    }

    /// Serializes `QuantizedMatrix` into exact little-endian bytes (`rows`, `cols`, `scale_q12`, `weights`).
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&self.rows.to_le_bytes());
        buf.extend_from_slice(&self.cols.to_le_bytes());
        buf.extend_from_slice(&self.scale_q12.to_le_bytes());
        buf.reserve(self.weights.len());
        for &w in &self.weights {
            buf.push(w as u8);
        }
    }

    /// Parses a `QuantizedMatrix` from `bytes` at `*cursor`, verifying exact expected dimensions.
    pub fn decode(
        bytes: &[u8],
        cursor: &mut usize,
        expected_rows: usize,
        expected_cols: usize,
    ) -> Result<Self, crate::error::NeuralCodecError> {
        if *cursor + 12 > bytes.len() {
            return Err(crate::error::NeuralCodecError::InvalidModel(
                "truncated QuantizedMatrix header".into(),
            ));
        }
        let rows = u32::from_le_bytes(bytes[*cursor..*cursor + 4].try_into().unwrap());
        let cols = u32::from_le_bytes(bytes[*cursor + 4..*cursor + 8].try_into().unwrap());
        let scale_q12 = i32::from_le_bytes(bytes[*cursor + 8..*cursor + 12].try_into().unwrap());
        *cursor += 12;
        if rows as usize != expected_rows || cols as usize != expected_cols {
            return Err(crate::error::NeuralCodecError::InvalidModel(format!(
                "matrix shape mismatch: expected {expected_rows}x{expected_cols}, got {rows}x{cols}"
            )));
        }
        let count = expected_rows * expected_cols;
        if *cursor + count > bytes.len() {
            return Err(crate::error::NeuralCodecError::InvalidModel(
                "truncated QuantizedMatrix weights".into(),
            ));
        }
        let weights: Vec<i8> = bytes[*cursor..*cursor + count]
            .iter()
            .map(|&b| b as i8)
            .collect();
        *cursor += count;
        Ok(Self {
            rows,
            cols,
            scale_q12,
            weights,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_math_invariants_hold_strictly() {
        assert_eq!(isqrt_u64(0), 0);
        assert_eq!(isqrt_u64(1), 1);
        assert_eq!(isqrt_u64(1024 * 1024), 1024);
        assert_eq!(isqrt_u64(u64::MAX), 4_294_967_295);

        assert_eq!(int_sigmoid_q10(0), 512);
        assert_eq!(int_sigmoid_q10(-10_000), 0);
        assert_eq!(int_sigmoid_q10(10_000), 1024);
        for x in (-8_192..8_192).step_by(37) {
            assert!(int_sigmoid_q10(x) <= int_sigmoid_q10(x + 37));
        }

        assert_eq!(int_exp2_neg_q12(0), 4096);
        assert_eq!(int_exp2_neg_q12(-1024), 2048);
        assert_eq!(int_exp2_neg_q12(-2048), 1024);
        assert_eq!(int_exp2_neg_q12(-20_000), 0);

        // Extreme logits must ALWAYS yield valid CDF summing to 4096 with every symbol >= 1
        let mut extreme = [-30_000i32; 256];
        extreme[b'e' as usize] = 30_000;
        let cdf = logits_to_cdf_12bit(&extreme);
        assert_eq!(cdf[0], 0);
        assert_eq!(cdf[256], PROB_SCALE as u16);
        for i in 0..256 {
            assert!(cdf[i + 1] > cdf[i], "symbol {i} must have freq >= 1");
        }
        assert_eq!(cdf[b'e' as usize + 1] - cdf[b'e' as usize], 3841);
    }
}
