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

// ============================================================================
// RNLM2 / RWKV-7 x070 Fixed-Point Math (Q12 / Q15, 24-bit Softmax, Int8Row & Int4Group64)
// ============================================================================

/// Fixed-point fractional bits for RNLM2 activations, norms, and linear projections (`Q12`: `1.0 == 4096`).
pub const Q12_BITS: u32 = 12;
pub const Q12_SCALE: i32 = 1 << Q12_BITS;

/// Fixed-point fractional bits for RNLM2 recurrent state, decay, normalized keys, and ICLR (`Q15`: `1.0 == 32768`).
pub const Q15_BITS: u32 = 15;
pub const Q15_SCALE: i32 = 1 << Q15_BITS;

/// Safe symmetric activation clamp in Q12 (`±128.0`), preventing overflow in all downstream i32/i64 ops.
pub const ACT_CLAMP_Q12: i32 = 524_288;

/// Safe symmetric recurrent WKV state clamp in Q15 (`±512.0`).
pub const STATE_CLAMP_Q15: i32 = 1 << 24;

/// LayerNorm epsilon `1e-5` in Q24 (`round(1e-5 * 2^24) = 168`).
pub const EPS_LN_Q24: u64 = 168;

/// RWKV-7 `ln_x` GroupNorm epsilon `64e-5` in Q24 (`round(64e-5 * 2^24) = 10_737`).
pub const EPS_GN_Q24: u64 = 10_737;

/// 24-bit rANS cumulative probability precision for up to 65,536-token vocabularies (`M == 16,777,216`).
pub const PROB_BITS_24: u32 = 24;
pub const PROB_SCALE_24: u64 = 1u64 << PROB_BITS_24;

/// Maximum vocabulary size supported by `RNLM2` / `RNS2`.
pub const MAX_RNLM2_VOCAB_SIZE: usize = 65_536;

/// Frozen 257-entry exact integer LUT for `round(32768 * sigmoid(x))` over `x in [-8.0, +8.0]` (step `1/16`).
pub const SIGMOID_LUT_Q15: [u16; 257] = [
    11, 12, 12, 13, 14, 15, 16, 17, 18, 19, 21, 22, 23, 25, 26, 28,
    30, 32, 34, 36, 38, 41, 43, 46, 49, 52, 56, 59, 63, 67, 72, 76,
    81, 86, 92, 98, 104, 111, 118, 125, 133, 142, 151, 161, 171, 182, 194, 206,
    219, 233, 248, 264, 281, 299, 318, 338, 360, 383, 407, 433, 461, 490, 521, 554,
    589, 627, 666, 708, 753, 800, 851, 904, 961, 1021, 1084, 1152, 1223, 1299, 1379, 1464,
    1554, 1649, 1750, 1856, 1969, 2088, 2213, 2346, 2486, 2633, 2789, 2952, 3124, 3306, 3496, 3696,
    3906, 4126, 4357, 4599, 4851, 5115, 5391, 5678, 5978, 6289, 6613, 6949, 7297, 7658, 8031, 8416,
    8813, 9221, 9641, 10072, 10513, 10964, 11424, 11894, 12371, 12856, 13348, 13845, 14347, 14852, 15361, 15872,
    16384, 16896, 17407, 17916, 18421, 18923, 19420, 19912, 20397, 20874, 21344, 21804, 22255, 22696, 23127, 23547,
    23955, 24352, 24737, 25110, 25471, 25819, 26155, 26479, 26790, 27090, 27377, 27653, 27917, 28169, 28411, 28642,
    28862, 29072, 29272, 29462, 29644, 29816, 29979, 30135, 30282, 30422, 30555, 30680, 30799, 30912, 31018, 31119,
    31214, 31304, 31389, 31469, 31545, 31616, 31684, 31747, 31807, 31864, 31917, 31968, 32015, 32060, 32102, 32141,
    32179, 32214, 32247, 32278, 32307, 32335, 32361, 32385, 32408, 32430, 32450, 32469, 32487, 32504, 32520, 32535,
    32549, 32562, 32574, 32586, 32597, 32607, 32617, 32626, 32635, 32643, 32650, 32657, 32664, 32670, 32676, 32682,
    32687, 32692, 32696, 32701, 32705, 32709, 32712, 32716, 32719, 32722, 32725, 32727, 32730, 32732, 32734, 32736,
    32738, 32740, 32742, 32743, 32745, 32746, 32747, 32749, 32750, 32751, 32752, 32753, 32754, 32755, 32756, 32756,
    32757,
];

/// Frozen 257-entry exact integer LUT for `round(4096 * tanh(x))` over `x in [-6.0, +6.0]` (step `3/64`).
pub const TANH_LUT_Q12: [i16; 257] = [
    -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096,
    -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4096, -4095, -4095, -4095, -4095, -4095, -4095, -4095,
    -4095, -4095, -4095, -4095, -4095, -4094, -4094, -4094, -4094, -4094, -4093, -4093, -4093, -4093, -4092, -4092,
    -4091, -4091, -4091, -4090, -4089, -4089, -4088, -4087, -4086, -4085, -4084, -4083, -4082, -4081, -4079, -4078,
    -4076, -4074, -4072, -4069, -4067, -4064, -4061, -4057, -4053, -4049, -4044, -4039, -4034, -4028, -4021, -4014,
    -4006, -3997, -3988, -3977, -3966, -3953, -3939, -3924, -3908, -3890, -3870, -3848, -3825, -3799, -3771, -3741,
    -3707, -3671, -3632, -3589, -3543, -3492, -3438, -3379, -3315, -3246, -3172, -3092, -3007, -2915, -2817, -2713,
    -2602, -2484, -2359, -2227, -2088, -1943, -1791, -1632, -1468, -1298, -1123, -943, -759, -572, -383, -192,
    0, 192, 383, 572, 759, 943, 1123, 1298, 1468, 1632, 1791, 1943, 2088, 2227, 2359, 2484,
    2602, 2713, 2817, 2915, 3007, 3092, 3172, 3246, 3315, 3379, 3438, 3492, 3543, 3589, 3632, 3671,
    3707, 3741, 3771, 3799, 3825, 3848, 3870, 3890, 3908, 3924, 3939, 3953, 3966, 3977, 3988, 3997,
    4006, 4014, 4021, 4028, 4034, 4039, 4044, 4049, 4053, 4057, 4061, 4064, 4067, 4069, 4072, 4074,
    4076, 4078, 4079, 4081, 4082, 4083, 4084, 4085, 4086, 4087, 4088, 4089, 4089, 4090, 4091, 4091,
    4091, 4092, 4092, 4093, 4093, 4093, 4093, 4094, 4094, 4094, 4094, 4094, 4095, 4095, 4095, 4095,
    4095, 4095, 4095, 4095, 4095, 4095, 4095, 4095, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096,
    4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096, 4096,
    4096,
];

/// Frozen 257-entry exact integer LUT for `round(32768 * exp(-0.606531 * sigmoid(z)))` over `z in [-8.0, +8.0]` (step `1/16`).
pub const RWKV7_DECAY_LUT_Q15: [u16; 257] = [
    32761, 32761, 32760, 32760, 32759, 32759, 32758, 32758, 32757, 32756, 32756, 32755, 32754, 32753, 32752, 32751,
    32750, 32749, 32747, 32746, 32745, 32743, 32742, 32740, 32738, 32736, 32734, 32732, 32730, 32727, 32725, 32722,
    32719, 32716, 32712, 32709, 32705, 32701, 32697, 32692, 32687, 32682, 32677, 32671, 32664, 32658, 32651, 32643,
    32635, 32627, 32618, 32608, 32598, 32587, 32576, 32563, 32550, 32537, 32522, 32506, 32490, 32472, 32453, 32434,
    32412, 32390, 32366, 32341, 32314, 32286, 32256, 32224, 32191, 32155, 32117, 32077, 32034, 31990, 31942, 31892,
    31839, 31783, 31724, 31661, 31595, 31526, 31453, 31376, 31294, 31209, 31120, 31025, 30927, 30823, 30715, 30601,
    30482, 30358, 30229, 30094, 29954, 29808, 29656, 29499, 29336, 29167, 28993, 28813, 28628, 28437, 28242, 28041,
    27836, 27626, 27413, 27195, 26974, 26749, 26522, 26293, 26062, 25829, 25595, 25360, 25126, 24892, 24658, 24426,
    24196, 23968, 23742, 23520, 23301, 23085, 22874, 22666, 22464, 22266, 22074, 21886, 21704, 21528, 21357, 21192,
    21032, 20878, 20730, 20587, 20450, 20319, 20193, 20072, 19957, 19846, 19741, 19641, 19545, 19454, 19367, 19284,
    19206, 19131, 19061, 18994, 18930, 18870, 18813, 18759, 18708, 18659, 18614, 18570, 18530, 18491, 18455, 18420,
    18388, 18357, 18328, 18301, 18275, 18251, 18229, 18207, 18187, 18168, 18150, 18133, 18117, 18102, 18088, 18075,
    18062, 18051, 18040, 18029, 18019, 18010, 18002, 17993, 17986, 17979, 17972, 17966, 17960, 17954, 17949, 17944,
    17939, 17935, 17931, 17927, 17923, 17920, 17916, 17913, 17911, 17908, 17905, 17903, 17901, 17899, 17897, 17895,
    17893, 17892, 17890, 17889, 17887, 17886, 17885, 17884, 17883, 17882, 17881, 17880, 17879, 17878, 17878, 17877,
    17876, 17876, 17875, 17875, 17874, 17874, 17873, 17873, 17872, 17872, 17872, 17871, 17871, 17871, 17871, 17870,
    17870,
];

/// Frozen 257-entry exact integer LUT for `round(2^20 * 2^(-f))` over `f in [0.0, 1.0]` (step `1/256`).
pub const EXP2_NEG_FRAC_LUT_Q20: [u32; 257] = [
    1048576, 1045741, 1042913, 1040093, 1037281, 1034476, 1031679, 1028889, 1026107, 1023333,
    1020566, 1017806, 1015054, 1012309, 1009572, 1006842, 1004120, 1001405, 998697, 995997,
    993303, 990618, 987939, 985268, 982604, 979947, 977297, 974654, 972019, 969391,
    966770, 964155, 961548, 958948, 956356, 953770, 951191, 948619, 946054, 943496,
    940944, 938400, 935863, 933332, 930809, 928292, 925782, 923278, 920782, 918292,
    915809, 913333, 910863, 908400, 905944, 903494, 901051, 898615, 896185, 893762,
    891345, 888935, 886532, 884134, 881744, 879360, 876982, 874611, 872246, 869887,
    867535, 865189, 862850, 860517, 858190, 855869, 853555, 851247, 848946, 846650,
    844361, 842078, 839801, 837530, 835265, 833007, 830754, 828508, 826268, 824034,
    821806, 819583, 817367, 815157, 812953, 810755, 808563, 806376, 804196, 802021,
    799853, 797690, 795533, 793382, 791237, 789097, 786964, 784836, 782714, 780597,
    778487, 776382, 774282, 772189, 770101, 768018, 765942, 763871, 761805, 759745,
    757691, 755642, 753599, 751561, 749529, 747502, 745481, 743465, 741455, 739450,
    737451, 735457, 733468, 731485, 729507, 727535, 725567, 723605, 721649, 719698,
    717752, 715811, 713875, 711945, 710020, 708100, 706185, 704276, 702372, 700472,
    698578, 696689, 694806, 692927, 691053, 689185, 687321, 685463, 683609, 681761,
    679917, 678079, 676245, 674417, 672593, 670775, 668961, 667152, 665348, 663549,
    661755, 659966, 658181, 656401, 654627, 652856, 651091, 649331, 647575, 645824,
    644078, 642336, 640599, 638867, 637140, 635417, 633699, 631985, 630276, 628572,
    626872, 625177, 623487, 621801, 620120, 618443, 616771, 615103, 613440, 611781,
    610127, 608477, 606832, 605191, 603555, 601923, 600295, 598672, 597053, 595439,
    593829, 592223, 590622, 589025, 587432, 585844, 584260, 582680, 581104, 579533,
    577966, 576403, 574845, 573290, 571740, 570194, 568652, 567115, 565581, 564052,
    562527, 561006, 559489, 557976, 556467, 554963, 553462, 551966, 550473, 548985,
    547500, 546020, 544543, 543071, 541603, 540138, 538678, 537221, 535768, 534320,
    532875, 531434, 529997, 528564, 527135, 525709, 524288,
];

/// Bit-exact integer sigmoid `round(32768 * sigmoid(x_q12 / 4096))` over `[-8.0, +8.0]` in Q15.
#[inline]
pub fn int_sigmoid_q15(x_q12: i32) -> i32 {
    let clamped = x_q12.clamp(-32_768, 32_768);
    let u = (clamped + 32_768) as u32;
    let idx = (u >> 8) as usize;
    if idx >= 256 {
        return SIGMOID_LUT_Q15[256] as i32;
    }
    let frac = u & 255;
    let a = SIGMOID_LUT_Q15[idx] as u32;
    let b = SIGMOID_LUT_Q15[idx + 1] as u32;
    ((a * (256 - frac) + b * frac + 128) >> 8) as i32
}

/// Bit-exact odd-symmetric integer tanh `round(4096 * tanh(x_q12 / 4096))` over `[-6.0, +6.0]` in Q12.
#[inline]
pub fn int_tanh_q12(x_q12: i32) -> i32 {
    let clamped = x_q12.clamp(-24_576, 24_576);
    let u = (clamped + 24_576) as u32;
    let idx = (u / 192) as usize;
    if idx >= 256 {
        return TANH_LUT_Q12[256] as i32;
    }
    let frac = (u - (idx as u32) * 192) as i64;
    let a = TANH_LUT_Q12[idx] as i64;
    let b = TANH_LUT_Q12[idx + 1] as i64;
    let num = a * (192 - frac) + b * frac;
    if num >= 0 {
        ((num + 96) / 192) as i32
    } else {
        ((num - 96) / 192) as i32
    }
}

/// Bit-exact fused RWKV-7 decay `round(32768 * exp(-0.606531 * sigmoid(z_q12 / 4096)))` over `[-8.0, +8.0]` in Q15.
#[inline]
pub fn int_rwkv7_decay_q15(z_q12: i32) -> i32 {
    let clamped = z_q12.clamp(-32_768, 32_768);
    let u = (clamped + 32_768) as u32;
    let idx = (u >> 8) as usize;
    if idx >= 256 {
        return RWKV7_DECAY_LUT_Q15[256] as i32;
    }
    let frac = u & 255;
    let a = RWKV7_DECAY_LUT_Q15[idx] as u32;
    let b = RWKV7_DECAY_LUT_Q15[idx + 1] as u32;
    ((a * (256 - frac) + b * frac + 128) >> 8) as i32
}

/// Bit-exact integer `round(2^20 * exp(neg_x_q12 / 4096))` for `neg_x_q12 <= 0`.
/// Uses exact Q16 conversion `94_548 / 65_536 ≈ 1 / ln(2)` and 257-entry `EXP2_NEG_FRAC_LUT_Q20`.
#[inline]
pub fn int_exp_neg_q20(neg_x_q12: i32) -> u32 {
    let clamped = neg_x_q12.clamp(-81_920, 0);
    let mag_log2_q12 = (((-clamped) as u64 * 94_548 + 32_768) >> 16) as u32;
    let int_part = mag_log2_q12 >> Q12_BITS;
    if int_part >= 21 {
        return 0;
    }
    let frac_q12 = mag_log2_q12 & 4_095;
    let idx = (frac_q12 >> 4) as usize;
    let sub = (frac_q12 & 15) as u64;
    let a = EXP2_NEG_FRAC_LUT_Q20[idx] as u64;
    let b = EXP2_NEG_FRAC_LUT_Q20[idx + 1] as u64;
    let val = ((a * (16 - sub) + b * sub + 8) >> 4) as u32;
    val >> int_part
}

/// Exact integer LayerNorm in Q12 (`out[i] = ((x[i] - mean) / sqrt(var + eps)) * weight[i] + bias[i]`).
///
/// Uses `div_euclid` (identical to Python `//` for positive divisors) so cross-language parity is exact.
pub fn layer_norm_q12(
    x: &[i32],
    weight_q12: &[i32],
    bias_q12: &[i32],
    eps_q24: u64,
    out: &mut [i32],
) {
    let d = x.len();
    debug_assert_eq!(d, weight_q12.len());
    debug_assert_eq!(d, bias_q12.len());
    debug_assert_eq!(d, out.len());
    if d == 0 {
        return;
    }
    let d_i64 = d as i64;
    let mut sum: i64 = 0;
    for &v in x {
        sum += v as i64;
    }
    let mean = (sum + (d_i64 >> 1)).div_euclid(d_i64);

    let mut var_sum: u64 = 0;
    for &v in x {
        let diff = (v as i64) - mean;
        var_sum = var_sum.saturating_add((diff * diff) as u64);
    }
    let var_q24 = (var_sum / (d as u64)).saturating_add(eps_q24);
    let std_q12 = isqrt_u64(var_q24).max(1) as i64;
    let half = std_q12 >> 1;

    for i in 0..d {
        let diff = (x[i] as i64) - mean;
        let num = diff * (weight_q12[i] as i64);
        let scaled = (num + half).div_euclid(std_q12);
        out[i] = (scaled + (bias_q12[i] as i64)).clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
            as i32;
    }
}

/// Exact integer GroupNorm in Q12 matching PyTorch `F.group_norm(..., num_groups=groups, eps=64e-5)`.
pub fn group_norm_q12(
    x: &[i32],
    groups: usize,
    weight_q12: &[i32],
    bias_q12: &[i32],
    eps_q24: u64,
    out: &mut [i32],
) {
    let d = x.len();
    debug_assert!(groups > 0 && d.is_multiple_of(groups));
    debug_assert_eq!(d, weight_q12.len());
    debug_assert_eq!(d, bias_q12.len());
    debug_assert_eq!(d, out.len());
    if d == 0 || groups == 0 {
        return;
    }
    let group_size = d / groups;
    for g in 0..groups {
        let lo = g * group_size;
        let hi = lo + group_size;
        layer_norm_q12(
            &x[lo..hi],
            &weight_q12[lo..hi],
            &bias_q12[lo..hi],
            eps_q24,
            &mut out[lo..hi],
        );
    }
}

/// Exact per-head L2 normalization of a Q12 vector into a unit-norm Q15 vector (`1.0 == 32768`).
pub fn l2_norm_per_head_q15(
    k_times_kk_q12: &[i32],
    n_head: usize,
    head_size: usize,
    out_q15: &mut [i32],
) {
    let total = n_head * head_size;
    debug_assert_eq!(k_times_kk_q12.len(), total);
    debug_assert_eq!(out_q15.len(), total);
    for h in 0..n_head {
        let lo = h * head_size;
        let hi = lo + head_size;
        let slice = &k_times_kk_q12[lo..hi];
        let mut sum_sq: u64 = 0;
        for &v in slice {
            let vi = v as i64;
            sum_sq = sum_sq.saturating_add((vi * vi) as u64);
        }
        if sum_sq == 0 {
            out_q15[lo..hi].fill(0);
            continue;
        }
        // Shift sum_sq by 6 bits (Q24 -> Q30) so sqrt yields Q15 precision (`norm_q15`).
        let norm_q15 = isqrt_u64(sum_sq.saturating_mul(64)).max(1) as i64;
        let half = norm_q15 >> 1;
        for i in 0..head_size {
            // `v_q12 * 2^18 / norm_q15 = (v_real * 2^30) / (||v||_real * 2^15) = (v/||v||) * 2^15`
            let num = (slice[i] as i64) << 18;
            let q15 = (num + half)
                .div_euclid(norm_q15)
                .clamp(-(Q15_SCALE as i64), Q15_SCALE as i64) as i32;
            out_q15[lo + i] = q15;
        }
    }
}

/// Converts arbitrary-vocab (`1..=65_536`) signed Q12 logits into a bit-exact 24-bit rANS CDF (`cdf[0..=V]`).
///
/// Invariants strictly guaranteed for every input:
/// - `cdf.len() == logits_q12.len() + 1`
/// - `cdf[0] == 0` and `cdf[V] == PROB_SCALE_24 as u32` (`16,777,216`)
/// - `cdf[s + 1] - cdf[s] >= 1` for every token `s in 0..V` (zero uncodable symbols!)
/// - 100% integer-only arithmetic, strictly bit-identical across all CPUs.
pub fn logits_to_cdf_24bit(logits_q12: &[i32]) -> Vec<u32> {
    let mut cdf = vec![0u32; logits_q12.len() + 1];
    logits_to_cdf_24bit_into(logits_q12, &mut cdf);
    cdf
}

/// Zero-allocation variant of [`logits_to_cdf_24bit`] writing into a pre-allocated `cdf` buffer
/// of length `logits_q12.len() + 1` (reused across tokens inside the hot decoding loop).
pub fn logits_to_cdf_24bit_into(logits_q12: &[i32], cdf: &mut [u32]) {
    let v = logits_q12.len();
    assert!(
        v > 0 && v <= MAX_RNLM2_VOCAB_SIZE,
        "logits_to_cdf_24bit requires 1 <= vocab_size <= {MAX_RNLM2_VOCAB_SIZE}, got {v}"
    );
    assert_eq!(cdf.len(), v + 1);
    if v == 1 {
        cdf[0] = 0;
        cdf[1] = PROB_SCALE_24 as u32;
        return;
    }

    let mut max_logit = i32::MIN;
    let mut argmax = 0usize;
    for (i, &l) in logits_q12.iter().enumerate() {
        if l > max_logit {
            max_logit = l;
            argmax = i;
        }
    }

    // Store raw Q20 weights temporarily in `cdf[1..=v]` to avoid extra heap allocation!
    let mut sum_w = 0u64;
    for (i, &l) in logits_q12.iter().enumerate() {
        let diff = l.saturating_sub(max_logit);
        let w = int_exp_neg_q20(diff);
        cdf[i + 1] = w;
        sum_w += w as u64;
    }

    let free_mass = PROB_SCALE_24 - (v as u64);
    let mut used = v as u64;
    let denom = sum_w.max(1);
    for slot in &mut cdf[1..=v] {
        let extra = ((*slot as u64) * free_mass) / denom;
        let freq = 1 + (extra as u32);
        *slot = freq;
        used += extra;
    }
    let rem = (PROB_SCALE_24 - used) as u32;
    cdf[argmax + 1] += rem;

    // Prefix sum in-place: `cdf[0] = 0`, `cdf[i + 1] = cdf[i] + freq[i]`
    cdf[0] = 0;
    let mut acc = 0u32;
    for slot in &mut cdf[1..=v] {
        acc += *slot;
        *slot = acc;
    }
    debug_assert_eq!(cdf[v], PROB_SCALE_24 as u32);
}

/// Matrix quantization encoding tag stored in `RNLM2` binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MatrixDtype {
    /// Symmetric `i8` weights with one `i32` `scale_q12` per output row.
    Int8Row = 0,
    /// Packed 4-bit signed weights (`[-7..=+7]`, 2 weights/byte) with one `i16` `scale_q12` per 64-element group.
    Int4Group64 = 1,
}

impl MatrixDtype {
    pub fn from_u8(v: u8) -> Result<Self, crate::error::NeuralCodecError> {
        match v {
            0 => Ok(Self::Int8Row),
            1 => Ok(Self::Int4Group64),
            other => Err(crate::error::NeuralCodecError::InvalidModel(format!(
                "unsupported RNLM2 MatrixDtype tag {other}"
            ))),
        }
    }
}

/// Symmetric per-row `i8` quantized matrix (`rows x cols`) with per-row `scales_q12: Vec<i32>`.
///
/// Represents `W[r, c] ≈ (weights[r * cols + c] / 128.0) * (scales_q12[r] / 4096.0)`.
/// Integer matvec uses 16-element `i32` sub-tiles folded into `i64` (strictly overflow-free for all
/// `|x_q12| <= ACT_CLAMP_Q12` and bit-identical between `matvec_q12` and `matmul_batch_q12`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerRowInt8Matrix {
    pub rows: u32,
    pub cols: u32,
    pub scales_q12: Vec<i32>,
    pub weights: Vec<i8>,
}

impl PerRowInt8Matrix {
    pub fn zeros(rows: usize, cols: usize) -> Self {
        Self {
            rows: rows as u32,
            cols: cols as u32,
            scales_q12: vec![0i32; rows],
            weights: vec![0i8; rows * cols],
        }
    }

    /// Offline `f32` per-row symmetric int8 quantizer (used only during export/tests; never at runtime!).
    pub fn quantize_from_f32(rows: usize, cols: usize, data: &[f32]) -> Self {
        assert_eq!(rows * cols, data.len());
        let mut scales_q12 = Vec::with_capacity(rows);
        let mut weights = Vec::with_capacity(rows * cols);
        for r in 0..rows {
            let row = &data[r * cols..(r + 1) * cols];
            let max_abs = row.iter().fold(0.0f32, |acc, &v| acc.max(v.abs()));
            if max_abs < 1e-8 {
                scales_q12.push(0);
                weights.extend(std::iter::repeat_n(0i8, cols));
                continue;
            }
            let scale_q12 = ((max_abs as f64) * 4096.0 * (128.0 / 127.0))
                .round()
                .clamp(1.0, i32::MAX as f64) as i32;
            scales_q12.push(scale_q12);
            let inv_step = (4096.0 * 128.0) / (scale_q12 as f64);
            for &v in row {
                let q = ((v as f64) * inv_step).round().clamp(-127.0, 127.0) as i8;
                weights.push(q);
            }
        }
        Self {
            rows: rows as u32,
            cols: cols as u32,
            scales_q12,
            weights,
        }
    }

    /// Bit-exact Q12 row lookup (`out_q12[c] = round((w[row, c] * scales_q12[row]) / 128)`).
    pub fn row_q12(&self, row_idx: usize, out_q12: &mut [i32]) {
        let cols = self.cols as usize;
        debug_assert_eq!(out_q12.len(), cols);
        let scale = self.scales_q12[row_idx] as i64;
        if scale == 0 {
            out_q12.fill(0);
            return;
        }
        let row = &self.weights[row_idx * cols..(row_idx + 1) * cols];
        for (o, &w) in out_q12.iter_mut().zip(row.iter()) {
            *o = (((w as i64) * scale + 64) >> 7)
                .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        }
    }

    /// Single-vector integer matrix-vector product `out_q12 = W @ x_q12`.
    pub fn matvec_q12(&self, x_q12: &[i32], out_q12: &mut [i32]) {
        let rows = self.rows as usize;
        let cols = self.cols as usize;
        debug_assert_eq!(x_q12.len(), cols);
        debug_assert_eq!(out_q12.len(), rows);
        for (r, out_val) in out_q12.iter_mut().enumerate() {
            let scale = self.scales_q12[r] as i64;
            if scale == 0 {
                *out_val = 0;
                continue;
            }
            let row = &self.weights[r * cols..(r + 1) * cols];
            let acc = dot_i8_i32_tiled(row, x_q12);
            *out_val = ((acc * scale + (1i64 << 18)) >> 19)
                .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        }
    }

    /// Lockstep batched integer matrix-matrix product streaming `self.weights` from DRAM once per batch strip.
    /// Guaranteed 100% bit-identical to invoking [`Self::matvec_q12`] independently for every batch lane.
    pub fn matmul_batch_q12(&self, xs_q12: &[&[i32]], outs_q12: &mut [&mut [i32]]) {
        let batch = xs_q12.len();
        debug_assert_eq!(batch, outs_q12.len());
        if batch == 0 {
            return;
        }
        if batch == 1 {
            self.matvec_q12(xs_q12[0], outs_q12[0]);
            return;
        }
        let rows = self.rows as usize;
        let cols = self.cols as usize;
        const STRIP: usize = 32;
        let mut b0 = 0usize;
        while b0 < batch {
            let b_len = (batch - b0).min(STRIP);
            for r in 0..rows {
                let scale = self.scales_q12[r] as i64;
                if scale == 0 {
                    for b in 0..b_len {
                        outs_q12[b0 + b][r] = 0;
                    }
                    continue;
                }
                let row = &self.weights[r * cols..(r + 1) * cols];
                let mut accs = [0i64; STRIP];
                // Stream 64-weight row tiles once from L1/DRAM across all `b_len` lanes!
                let mut c = 0usize;
                while c + 64 <= cols {
                    let w_tile = &row[c..c + 64];
                    for b in 0..b_len {
                        let x_tile = &xs_q12[b0 + b][c..c + 64];
                        accs[b] += dot_i8_i32_64(w_tile, x_tile);
                    }
                    c += 64;
                }
                if c < cols {
                    let w_rem = &row[c..cols];
                    for b in 0..b_len {
                        accs[b] += dot_i8_i32_tiled(w_rem, &xs_q12[b0 + b][c..cols]);
                    }
                }
                for b in 0..b_len {
                    outs_q12[b0 + b][r] = ((accs[b] * scale + (1i64 << 18)) >> 19)
                        .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
                        as i32;
                }
            }
            b0 += b_len;
        }
    }

    /// Zero-allocation variant of [`Self::matmul_batch_q12`] operating directly on `&[Vec<i32>]`.
    pub fn matmul_batch_vecs_q12(&self, xs_q12: &[Vec<i32>], outs_q12: &mut [Vec<i32>]) {
        let batch = xs_q12.len();
        debug_assert_eq!(batch, outs_q12.len());
        if batch == 0 {
            return;
        }
        if batch == 1 {
            self.matvec_q12(&xs_q12[0], &mut outs_q12[0]);
            return;
        }
        let rows = self.rows as usize;
        let cols = self.cols as usize;
        const STRIP: usize = 32;
        let mut b0 = 0usize;
        while b0 < batch {
            let b_len = (batch - b0).min(STRIP);
            let xs_strip = &xs_q12[b0..b0 + b_len];
            let outs_strip = &mut outs_q12[b0..b0 + b_len];
            for r in 0..rows {
                let scale = self.scales_q12[r] as i64;
                if scale == 0 {
                    for out_lane in outs_strip.iter_mut() {
                        out_lane[r] = 0;
                    }
                    continue;
                }
                let row = &self.weights[r * cols..(r + 1) * cols];
                let mut accs = [0i64; STRIP];
                let mut c = 0usize;
                while c + 64 <= cols {
                    let w_tile = &row[c..c + 64];
                    for (acc, x_lane) in accs[..b_len].iter_mut().zip(xs_strip.iter()) {
                        *acc += dot_i8_i32_64(w_tile, &x_lane[c..c + 64]);
                    }
                    c += 64;
                }
                if c < cols {
                    let w_rem = &row[c..cols];
                    for (acc, x_lane) in accs[..b_len].iter_mut().zip(xs_strip.iter()) {
                        *acc += dot_i8_i32_tiled(w_rem, &x_lane[c..cols]);
                    }
                }
                for (&acc, out_lane) in accs[..b_len].iter().zip(outs_strip.iter_mut()) {
                    out_lane[r] = ((acc * scale + (1i64 << 18)) >> 19)
                        .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
                        as i32;
                }
            }
            b0 += b_len;
        }
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(MatrixDtype::Int8Row as u8);
        buf.extend_from_slice(&self.rows.to_le_bytes());
        buf.extend_from_slice(&self.cols.to_le_bytes());
        buf.reserve(self.scales_q12.len() * 4 + self.weights.len());
        for &s in &self.scales_q12 {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        for &w in &self.weights {
            buf.push(w as u8);
        }
    }

    pub fn decode_body(
        bytes: &[u8],
        cursor: &mut usize,
        rows: usize,
        cols: usize,
    ) -> Result<Self, crate::error::NeuralCodecError> {
        let scale_bytes = rows
            .checked_mul(4)
            .ok_or_else(|| crate::error::NeuralCodecError::InvalidModel("scale size overflow".into()))?;
        let weight_bytes = rows
            .checked_mul(cols)
            .ok_or_else(|| crate::error::NeuralCodecError::InvalidModel("weight size overflow".into()))?;
        let total = scale_bytes
            .checked_add(weight_bytes)
            .ok_or_else(|| crate::error::NeuralCodecError::InvalidModel("matrix size overflow".into()))?;
        if *cursor + total > bytes.len() {
            return Err(crate::error::NeuralCodecError::InvalidModel(
                "truncated PerRowInt8Matrix payload".into(),
            ));
        }
        let mut scales_q12 = Vec::with_capacity(rows);
        for &chunk in bytes[*cursor..*cursor + scale_bytes].as_chunks::<4>().0 {
            scales_q12.push(i32::from_le_bytes(chunk));
        }
        *cursor += scale_bytes;
        let weights: Vec<i8> = bytes[*cursor..*cursor + weight_bytes]
            .iter()
            .map(|&b| b as i8)
            .collect();
        *cursor += weight_bytes;
        Ok(Self {
            rows: rows as u32,
            cols: cols as u32,
            scales_q12,
            weights,
        })
    }
}

/// Overflow-free 16-element `i32` sub-tiled dot product folded into `i64`.
/// Strictly `16 * 127 * 524_288 = 1,065,353,216 < i32::MAX / 2` -> zero wrapping!
#[inline]
fn dot_i8_i32_tiled(w: &[i8], x: &[i32]) -> i64 {
    let mut acc: i64 = 0;
    let (w64, w_tail) = w.as_chunks::<64>();
    let (x64, x_tail) = x.as_chunks::<64>();
    for (wc, xc) in w64.iter().zip(x64.iter()) {
        acc += dot_i8_i32_64(wc, xc);
    }
    if !w_tail.is_empty() {
        let (w16, w_rem) = w_tail.as_chunks::<16>();
        let (x16, x_rem) = x_tail.as_chunks::<16>();
        for (wc, xc) in w16.iter().zip(x16.iter()) {
            let mut sub: i32 = 0;
            for (&wi, &xi) in wc.iter().zip(xc.iter()) {
                sub += (wi as i32) * xi;
            }
            acc += sub as i64;
        }
        if !w_rem.is_empty() {
            let mut tail: i32 = 0;
            for (&wi, &xi) in w_rem.iter().zip(x_rem.iter()) {
                tail += (wi as i32) * xi;
            }
            acc += tail as i64;
        }
    }
    acc
}

#[inline]
fn dot_i8_i32_64_scalar(w: &[i8], x: &[i32]) -> i64 {
    debug_assert_eq!(w.len(), 64);
    debug_assert_eq!(x.len(), 64);
    let mut acc: i64 = 0;
    let (w16, _) = w.as_chunks::<16>();
    let (x16, _) = x.as_chunks::<16>();
    for (wc, xc) in w16.iter().zip(x16.iter()) {
        let mut sub: i32 = 0;
        for (&wi, &xi) in wc.iter().zip(xc.iter()) {
            sub += (wi as i32) * xi;
        }
        acc += sub as i64;
    }
    acc
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn dot_i8_i32_64_avx2(w: &[i8], x: &[i32]) -> i64 {
    dot_i8_i32_64_scalar(w, x)
}

#[inline]
fn has_avx2() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        use std::sync::atomic::{AtomicU8, Ordering};
        static STATE: AtomicU8 = AtomicU8::new(0);
        match STATE.load(Ordering::Relaxed) {
            1 => true,
            2 => false,
            _ => {
                let detected = std::arch::is_x86_feature_detected!("avx2");
                STATE.store(if detected { 1 } else { 2 }, Ordering::Relaxed);
                detected
            }
        }
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        false
    }
}

#[inline]
fn dot_i8_i32_64(w: &[i8], x: &[i32]) -> i64 {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_avx2() {
        // SAFETY: `has_avx2()` verified AVX2 support on the current CPU.
        return unsafe { dot_i8_i32_64_avx2(w, x) };
    }
    dot_i8_i32_64_scalar(w, x)
}

/// Packed 4-bit signed (`[-7..=+7]`) group-64 quantized matrix with one `i16` `scale_q12` per 64-element group.
///
/// Represents `W[r, g*64 + j] ≈ (w_i4 / 8.0) * (scales_q12[r * groups_per_row + g] / 4096.0)`.
/// Two 4-bit two's-complement weights are packed per byte: low nibble = even index, high nibble = odd index.
/// Each 64-element group dot product fits strictly in `i32` (`64 * 7 * 524_288 = 2.35e8 << i32::MAX`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group64Int4Matrix {
    pub rows: u32,
    pub cols: u32,
    pub groups_per_row: u32,
    /// `rows * groups_per_row` non-negative Q12 group scales.
    pub scales_q12: Vec<i16>,
    /// `rows * groups_per_row * 32` packed nibble bytes (32 bytes = 64 4-bit weights per group).
    pub packed_weights: Vec<u8>,
}

impl Group64Int4Matrix {
    pub fn zeros(rows: usize, cols: usize) -> Self {
        let gpr = cols.div_ceil(64);
        Self {
            rows: rows as u32,
            cols: cols as u32,
            groups_per_row: gpr as u32,
            scales_q12: vec![0i16; rows * gpr],
            packed_weights: vec![0u8; rows * gpr * 32],
        }
    }

    /// Offline `f32` group-64 symmetric int4 quantizer (used only during export/tests; never at runtime!).
    pub fn quantize_from_f32(rows: usize, cols: usize, data: &[f32]) -> Self {
        assert_eq!(rows * cols, data.len());
        let gpr = cols.div_ceil(64);
        let mut scales_q12 = Vec::with_capacity(rows * gpr);
        let mut packed_weights = vec![0u8; rows * gpr * 32];

        for r in 0..rows {
            let row = &data[r * cols..(r + 1) * cols];
            for g in 0..gpr {
                let c0 = g * 64;
                let c1 = (c0 + 64).min(cols);
                let slice = &row[c0..c1];
                let max_abs = slice.iter().fold(0.0f32, |acc, &v| acc.max(v.abs()));
                if max_abs < 1e-8 {
                    scales_q12.push(0);
                    continue;
                }
                let scale_q12 = ((max_abs as f64) * 4096.0 * (8.0 / 7.0))
                    .round()
                    .clamp(1.0, i16::MAX as f64) as i16;
                scales_q12.push(scale_q12);
                let inv_step = (4096.0 * 8.0) / (scale_q12 as f64);
                let dst = &mut packed_weights[(r * gpr + g) * 32..(r * gpr + g + 1) * 32];
                for (pair, dst_byte) in dst.iter_mut().enumerate() {
                    let j0 = pair * 2;
                    let j1 = j0 + 1;
                    let q0 = if c0 + j0 < c1 {
                        ((slice[j0] as f64) * inv_step).round().clamp(-7.0, 7.0) as i8
                    } else {
                        0
                    };
                    let q1 = if c0 + j1 < c1 {
                        ((slice[j1] as f64) * inv_step).round().clamp(-7.0, 7.0) as i8
                    } else {
                        0
                    };
                    *dst_byte = ((q0 as u8) & 0x0F) | (((q1 as u8) & 0x0F) << 4);
                }
            }
        }
        Self {
            rows: rows as u32,
            cols: cols as u32,
            groups_per_row: gpr as u32,
            scales_q12,
            packed_weights,
        }
    }

    /// Bit-exact Q12 row lookup (`out_q12[c] = round((w_i4 * scale_q12) / 8)`).
    pub fn row_q12(&self, row_idx: usize, out_q12: &mut [i32]) {
        let cols = self.cols as usize;
        let gpr = self.groups_per_row as usize;
        debug_assert_eq!(out_q12.len(), cols);
        for g in 0..gpr {
            let scale = self.scales_q12[row_idx * gpr + g] as i64;
            let c0 = g * 64;
            let c1 = (c0 + 64).min(cols);
            if scale == 0 {
                out_q12[c0..c1].fill(0);
                continue;
            }
            let packed = &self.packed_weights[(row_idx * gpr + g) * 32..(row_idx * gpr + g + 1) * 32];
            for (pair, &byte) in packed.iter().enumerate() {
                let idx0 = c0 + pair * 2;
                if idx0 >= c1 {
                    break;
                }
                let w0 = (((byte << 4) as i8) >> 4) as i64;
                out_q12[idx0] = ((w0 * scale + 4) >> 3)
                    .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
                    as i32;
                let idx1 = idx0 + 1;
                if idx1 < c1 {
                    let w1 = ((byte as i8) >> 4) as i64;
                    out_q12[idx1] = ((w1 * scale + 4) >> 3)
                        .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
                        as i32;
                }
            }
        }
    }

    /// Single-vector integer matrix-vector product `out_q12 = W @ x_q12`.
    pub fn matvec_q12(&self, x_q12: &[i32], out_q12: &mut [i32]) {
        let rows = self.rows as usize;
        let cols = self.cols as usize;
        let gpr = self.groups_per_row as usize;
        debug_assert_eq!(x_q12.len(), cols);
        debug_assert_eq!(out_q12.len(), rows);

        for (r, out_val) in out_q12.iter_mut().enumerate() {
            let row_scales = &self.scales_q12[r * gpr..(r + 1) * gpr];
            let mut row_acc: i64 = 0;
            for (g, &scale_i16) in row_scales.iter().enumerate() {
                let scale = scale_i16 as i64;
                if scale == 0 {
                    continue;
                }
                let packed =
                    &self.packed_weights[(r * gpr + g) * 32..(r * gpr + g + 1) * 32];
                let c0 = g * 64;
                let c1 = (c0 + 64).min(cols);
                let tile_acc = dot_i4_i32_group(packed, &x_q12[c0..c1]);
                row_acc += (tile_acc as i64) * scale;
            }
            *out_val = ((row_acc + (1i64 << 14)) >> 15)
                .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        }
    }

    /// Lockstep batched integer matrix-matrix product unpacking each 64-weight group ONCE for all `B` lanes!
    /// Guaranteed 100% bit-identical to invoking [`Self::matvec_q12`] independently for every batch lane.
    pub fn matmul_batch_q12(&self, xs_q12: &[&[i32]], outs_q12: &mut [&mut [i32]]) {
        let batch = xs_q12.len();
        debug_assert_eq!(batch, outs_q12.len());
        if batch == 0 {
            return;
        }
        if batch == 1 {
            self.matvec_q12(xs_q12[0], outs_q12[0]);
            return;
        }
        let rows = self.rows as usize;
        let cols = self.cols as usize;
        let gpr = self.groups_per_row as usize;
        const STRIP: usize = 32;
        let mut unpacked = [0i8; 64];

        let mut b0 = 0usize;
        while b0 < batch {
            let b_len = (batch - b0).min(STRIP);
            for r in 0..rows {
                let row_scales = &self.scales_q12[r * gpr..(r + 1) * gpr];
                let mut row_accs = [0i64; STRIP];
                for (g, &scale_i16) in row_scales.iter().enumerate() {
                    let scale = scale_i16 as i64;
                    if scale == 0 {
                        continue;
                    }
                    let packed =
                        &self.packed_weights[(r * gpr + g) * 32..(r * gpr + g + 1) * 32];
                    for (pair, &byte) in packed.iter().enumerate() {
                        unpacked[pair * 2] = ((byte << 4) as i8) >> 4;
                        unpacked[pair * 2 + 1] = (byte as i8) >> 4;
                    }
                    let c0 = g * 64;
                    let c1 = (c0 + 64).min(cols);
                    if c1 - c0 == 64 {
                        for b in 0..b_len {
                            let tile_acc = dot_unpacked_i8_i32_64(&unpacked, &xs_q12[b0 + b][c0..c1]);
                            row_accs[b] += (tile_acc as i64) * scale;
                        }
                    } else {
                        let len = c1 - c0;
                        for b in 0..b_len {
                            let mut tile_acc: i32 = 0;
                            for (&w, &x) in unpacked[..len].iter().zip(xs_q12[b0 + b][c0..c1].iter()) {
                                tile_acc += (w as i32) * x;
                            }
                            row_accs[b] += (tile_acc as i64) * scale;
                        }
                    }
                }
                for b in 0..b_len {
                    outs_q12[b0 + b][r] = ((row_accs[b] + (1i64 << 14)) >> 15)
                        .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
                        as i32;
                }
            }
            b0 += b_len;
        }
    }

    /// Zero-allocation variant of [`Self::matmul_batch_q12`] operating directly on `&[Vec<i32>]`.
    pub fn matmul_batch_vecs_q12(&self, xs_q12: &[Vec<i32>], outs_q12: &mut [Vec<i32>]) {
        let batch = xs_q12.len();
        debug_assert_eq!(batch, outs_q12.len());
        if batch == 0 {
            return;
        }
        if batch == 1 {
            self.matvec_q12(&xs_q12[0], &mut outs_q12[0]);
            return;
        }
        let rows = self.rows as usize;
        let cols = self.cols as usize;
        let gpr = self.groups_per_row as usize;
        const STRIP: usize = 32;
        let mut unpacked = [0i8; 64];

        let mut b0 = 0usize;
        while b0 < batch {
            let b_len = (batch - b0).min(STRIP);
            let xs_strip = &xs_q12[b0..b0 + b_len];
            let outs_strip = &mut outs_q12[b0..b0 + b_len];
            for r in 0..rows {
                let row_scales = &self.scales_q12[r * gpr..(r + 1) * gpr];
                let mut row_accs = [0i64; STRIP];
                for (g, &scale_i16) in row_scales.iter().enumerate() {
                    let scale = scale_i16 as i64;
                    if scale == 0 {
                        continue;
                    }
                    let packed =
                        &self.packed_weights[(r * gpr + g) * 32..(r * gpr + g + 1) * 32];
                    for (pair, &byte) in packed.iter().enumerate() {
                        unpacked[pair * 2] = ((byte << 4) as i8) >> 4;
                        unpacked[pair * 2 + 1] = (byte as i8) >> 4;
                    }
                    let c0 = g * 64;
                    let c1 = (c0 + 64).min(cols);
                    if c1 - c0 == 64 {
                        for (acc, x_lane) in row_accs[..b_len].iter_mut().zip(xs_strip.iter()) {
                            let tile_acc = dot_unpacked_i8_i32_64(&unpacked, &x_lane[c0..c1]);
                            *acc += (tile_acc as i64) * scale;
                        }
                    } else {
                        let len = c1 - c0;
                        for (acc, x_lane) in row_accs[..b_len].iter_mut().zip(xs_strip.iter()) {
                            let mut tile_acc: i32 = 0;
                            for (&w, &x) in unpacked[..len].iter().zip(x_lane[c0..c1].iter()) {
                                tile_acc += (w as i32) * x;
                            }
                            *acc += (tile_acc as i64) * scale;
                        }
                    }
                }
                for (&acc, out_lane) in row_accs[..b_len].iter().zip(outs_strip.iter_mut()) {
                    out_lane[r] = ((acc + (1i64 << 14)) >> 15)
                        .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
                        as i32;
                }
            }
            b0 += b_len;
        }
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(MatrixDtype::Int4Group64 as u8);
        buf.extend_from_slice(&self.rows.to_le_bytes());
        buf.extend_from_slice(&self.cols.to_le_bytes());
        buf.reserve(self.scales_q12.len() * 2 + self.packed_weights.len());
        for &s in &self.scales_q12 {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        buf.extend_from_slice(&self.packed_weights);
    }

    pub fn decode_body(
        bytes: &[u8],
        cursor: &mut usize,
        rows: usize,
        cols: usize,
    ) -> Result<Self, crate::error::NeuralCodecError> {
        let gpr = cols.div_ceil(64);
        let group_count = rows
            .checked_mul(gpr)
            .ok_or_else(|| crate::error::NeuralCodecError::InvalidModel("group count overflow".into()))?;
        let scale_bytes = group_count
            .checked_mul(2)
            .ok_or_else(|| crate::error::NeuralCodecError::InvalidModel("scale size overflow".into()))?;
        let packed_bytes = group_count
            .checked_mul(32)
            .ok_or_else(|| crate::error::NeuralCodecError::InvalidModel("packed size overflow".into()))?;
        let total = scale_bytes
            .checked_add(packed_bytes)
            .ok_or_else(|| crate::error::NeuralCodecError::InvalidModel("matrix size overflow".into()))?;
        if *cursor + total > bytes.len() {
            return Err(crate::error::NeuralCodecError::InvalidModel(
                "truncated Group64Int4Matrix payload".into(),
            ));
        }
        let mut scales_q12 = Vec::with_capacity(group_count);
        for &chunk in bytes[*cursor..*cursor + scale_bytes].as_chunks::<2>().0 {
            scales_q12.push(i16::from_le_bytes(chunk));
        }
        *cursor += scale_bytes;
        let packed_weights = bytes[*cursor..*cursor + packed_bytes].to_vec();
        *cursor += packed_bytes;
        Ok(Self {
            rows: rows as u32,
            cols: cols as u32,
            groups_per_row: gpr as u32,
            scales_q12,
            packed_weights,
        })
    }
}

#[inline]
fn dot_unpacked_i8_i32_64_scalar(w: &[i8; 64], x: &[i32]) -> i32 {
    debug_assert_eq!(x.len(), 64);
    let mut acc: i32 = 0;
    for (&wi, &xi) in w.iter().zip(x[..64].iter()) {
        acc += (wi as i32) * xi;
    }
    acc
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn dot_unpacked_i8_i32_64_avx2(w: &[i8; 64], x: &[i32]) -> i32 {
    dot_unpacked_i8_i32_64_scalar(w, x)
}

#[inline]
fn dot_unpacked_i8_i32_64(w: &[i8; 64], x: &[i32]) -> i32 {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_avx2() {
        // SAFETY: `has_avx2()` verified AVX2 support on the current CPU.
        return unsafe { dot_unpacked_i8_i32_64_avx2(w, x) };
    }
    dot_unpacked_i8_i32_64_scalar(w, x)
}

#[inline]
fn dot_i4_i32_group(packed: &[u8], x_slice: &[i32]) -> i32 {
    debug_assert_eq!(packed.len(), 32);
    let len = x_slice.len();
    let mut acc: i32 = 0;
    if len == 64 {
        let mut unpacked = [0i8; 64];
        for (pair, &byte) in packed.iter().enumerate() {
            unpacked[pair * 2] = ((byte << 4) as i8) >> 4;
            unpacked[pair * 2 + 1] = (byte as i8) >> 4;
        }
        acc = dot_unpacked_i8_i32_64(&unpacked, x_slice);
    } else {
        for (pair, &byte) in packed.iter().enumerate() {
            let j0 = pair * 2;
            if j0 >= len {
                break;
            }
            let w0 = (((byte << 4) as i8) >> 4) as i32;
            acc += w0 * x_slice[j0];
            let j1 = j0 + 1;
            if j1 < len {
                let w1 = ((byte as i8) >> 4) as i32;
                acc += w1 * x_slice[j1];
            }
        }
    }
    acc
}

/// Polymorphic quantized weight matrix supporting both [`MatrixDtype::Int8Row`] and
/// [`MatrixDtype::Int4Group64`] seamlessly inside `RNLM2` models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rwkv7Matrix {
    Int8Row(PerRowInt8Matrix),
    Int4Group64(Group64Int4Matrix),
}

impl Rwkv7Matrix {
    pub fn zeros(dtype: MatrixDtype, rows: usize, cols: usize) -> Self {
        match dtype {
            MatrixDtype::Int8Row => Self::Int8Row(PerRowInt8Matrix::zeros(rows, cols)),
            MatrixDtype::Int4Group64 => Self::Int4Group64(Group64Int4Matrix::zeros(rows, cols)),
        }
    }

    pub fn quantize_from_f32(dtype: MatrixDtype, rows: usize, cols: usize, data: &[f32]) -> Self {
        match dtype {
            MatrixDtype::Int8Row => {
                Self::Int8Row(PerRowInt8Matrix::quantize_from_f32(rows, cols, data))
            }
            MatrixDtype::Int4Group64 => {
                Self::Int4Group64(Group64Int4Matrix::quantize_from_f32(rows, cols, data))
            }
        }
    }

    pub fn dtype(&self) -> MatrixDtype {
        match self {
            Self::Int8Row(_) => MatrixDtype::Int8Row,
            Self::Int4Group64(_) => MatrixDtype::Int4Group64,
        }
    }

    pub fn rows(&self) -> usize {
        match self {
            Self::Int8Row(m) => m.rows as usize,
            Self::Int4Group64(m) => m.rows as usize,
        }
    }

    pub fn cols(&self) -> usize {
        match self {
            Self::Int8Row(m) => m.cols as usize,
            Self::Int4Group64(m) => m.cols as usize,
        }
    }

    pub fn row_q12(&self, row_idx: usize, out_q12: &mut [i32]) {
        match self {
            Self::Int8Row(m) => m.row_q12(row_idx, out_q12),
            Self::Int4Group64(m) => m.row_q12(row_idx, out_q12),
        }
    }

    pub fn matvec_q12(&self, x_q12: &[i32], out_q12: &mut [i32]) {
        match self {
            Self::Int8Row(m) => m.matvec_q12(x_q12, out_q12),
            Self::Int4Group64(m) => m.matvec_q12(x_q12, out_q12),
        }
    }

    pub fn matmul_batch_q12(&self, xs_q12: &[&[i32]], outs_q12: &mut [&mut [i32]]) {
        match self {
            Self::Int8Row(m) => m.matmul_batch_q12(xs_q12, outs_q12),
            Self::Int4Group64(m) => m.matmul_batch_q12(xs_q12, outs_q12),
        }
    }

    pub fn matmul_batch_vecs_q12(&self, xs_q12: &[Vec<i32>], outs_q12: &mut [Vec<i32>]) {
        match self {
            Self::Int8Row(m) => m.matmul_batch_vecs_q12(xs_q12, outs_q12),
            Self::Int4Group64(m) => m.matmul_batch_vecs_q12(xs_q12, outs_q12),
        }
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        match self {
            Self::Int8Row(m) => m.encode(buf),
            Self::Int4Group64(m) => m.encode(buf),
        }
    }

    pub fn decode(
        bytes: &[u8],
        cursor: &mut usize,
        expected_rows: usize,
        expected_cols: usize,
    ) -> Result<Self, crate::error::NeuralCodecError> {
        if *cursor + 9 > bytes.len() {
            return Err(crate::error::NeuralCodecError::InvalidModel(
                "truncated Rwkv7Matrix header".into(),
            ));
        }
        let dtype = MatrixDtype::from_u8(bytes[*cursor])?;
        let rows = u32::from_le_bytes(bytes[*cursor + 1..*cursor + 5].try_into().unwrap()) as usize;
        let cols = u32::from_le_bytes(bytes[*cursor + 5..*cursor + 9].try_into().unwrap()) as usize;
        *cursor += 9;
        if rows != expected_rows || cols != expected_cols {
            return Err(crate::error::NeuralCodecError::InvalidModel(format!(
                "Rwkv7Matrix shape mismatch: expected {expected_rows}x{expected_cols}, got {rows}x{cols}"
            )));
        }
        match dtype {
            MatrixDtype::Int8Row => {
                Ok(Self::Int8Row(PerRowInt8Matrix::decode_body(bytes, cursor, rows, cols)?))
            }
            MatrixDtype::Int4Group64 => Ok(Self::Int4Group64(
                Group64Int4Matrix::decode_body(bytes, cursor, rows, cols)?,
            )),
        }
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

    #[test]
    fn rnlm2_luts_and_norms_are_monotonic_symmetric_and_accurate() {
        // Sigmoid Q15
        assert_eq!(int_sigmoid_q15(0), 16_384);
        assert_eq!(int_sigmoid_q15(-50_000), SIGMOID_LUT_Q15[0] as i32);
        assert_eq!(int_sigmoid_q15(50_000), SIGMOID_LUT_Q15[256] as i32);
        for x in (-32_768..32_768).step_by(73) {
            assert!(int_sigmoid_q15(x) <= int_sigmoid_q15(x + 73));
            let s_pos = int_sigmoid_q15(x) as f64 / 32_768.0;
            let exact = 1.0 / (1.0 + (-(x as f64 / 4096.0)).exp());
            assert!(
                (s_pos - exact).abs() < 2e-4,
                "sigmoid error too large at x={x}: {s_pos} vs {exact}"
            );
        }

        // Tanh Q12 (exact odd symmetry!)
        assert_eq!(int_tanh_q12(0), 0);
        for x in (0..=24_576).step_by(59) {
            assert_eq!(int_tanh_q12(-x), -int_tanh_q12(x));
            let t = int_tanh_q12(x) as f64 / 4096.0;
            let exact = (x as f64 / 4096.0).tanh();
            assert!(
                (t - exact).abs() < 5e-4,
                "tanh error too large at x={x}: {t} vs {exact}"
            );
        }

        // Fused RWKV-7 decay Q15 (monotonically non-increasing)
        assert_eq!(int_rwkv7_decay_q15(0), 24_196);
        for z in (-32_768..32_768).step_by(89) {
            assert!(int_rwkv7_decay_q15(z) >= int_rwkv7_decay_q15(z + 89));
            let d = int_rwkv7_decay_q15(z) as f64 / 32_768.0;
            let sig = 1.0 / (1.0 + (-(z as f64 / 4096.0)).exp());
            let exact = (-0.606531 * sig).exp();
            assert!((d - exact).abs() < 2e-4, "decay error at z={z}: {d} vs {exact}");
        }

        // Exp(-x) Q20
        assert_eq!(int_exp_neg_q20(0), 1 << 20);
        assert_eq!(int_exp_neg_q20(-81_920), 0);
        for x in (-40_960..=0).step_by(257) {
            let v = int_exp_neg_q20(x) as f64 / ((1u32 << 20) as f64);
            let exact = (x as f64 / 4096.0).exp();
            assert!((v - exact).abs() < 2e-4, "exp error at x={x}: {v} vs {exact}");
        }

        // LayerNorm & GroupNorm & L2 norm
        let x = [4096, 8192, -4096, 0, 2048, -2048, 6144, -6144];
        let w = [Q12_SCALE; 8];
        let b = [0i32; 8];
        let mut ln_out = [0i32; 8];
        layer_norm_q12(&x, &w, &b, EPS_LN_Q24, &mut ln_out);
        let mean_ln: f64 = ln_out.iter().map(|&v| v as f64).sum::<f64>() / 8.0;
        assert!(mean_ln.abs() < 2.0, "LayerNorm output mean should be ~0, got {mean_ln}");

        let mut gn_out = [0i32; 8];
        group_norm_q12(&x, 2, &w, &b, EPS_GN_Q24, &mut gn_out);
        let mut g0_direct = [0i32; 4];
        layer_norm_q12(&x[..4], &w[..4], &b[..4], EPS_GN_Q24, &mut g0_direct);
        assert_eq!(&gn_out[..4], &g0_direct[..]);

        let mut l2 = [0i32; 8];
        l2_norm_per_head_q15(&x, 2, 4, &mut l2);
        for h in 0..2 {
            let sq: f64 = l2[h * 4..(h + 1) * 4]
                .iter()
                .map(|&v| (v as f64 / 32_768.0).powi(2))
                .sum();
            assert!((sq - 1.0).abs() < 1e-3, "L2 norm squared should be ~1.0, got {sq}");
        }
    }

    #[test]
    fn logits_to_cdf_24bit_handles_full_65536_vocab_and_extremes() {
        let mut logits = vec![-20_000i32; 65_536];
        logits[42] = 24_000;
        logits[12_345] = 22_000;
        logits[65_535] = 18_000;

        let cdf = logits_to_cdf_24bit(&logits);
        assert_eq!(cdf.len(), 65_537);
        assert_eq!(cdf[0], 0);
        assert_eq!(cdf[65_536], PROB_SCALE_24 as u32);
        for s in 0..65_536 {
            assert!(cdf[s + 1] > cdf[s], "token {s} must have freq >= 1");
        }
        assert!(cdf[43] - cdf[42] > cdf[12_346] - cdf[12_345]);
        assert!(cdf[12_346] - cdf[12_345] > cdf[65_536] - cdf[65_535]);
    }

    #[test]
    fn per_row_int8_and_group64_int4_batch1_equals_batch16_bit_identically() {
        // Test both divisible-by-64 (128) and non-divisible-by-64 (135) shapes!
        for &(rows, cols) in &[(48usize, 128usize), (37, 135)] {
            let mut weights_f = Vec::with_capacity(rows * cols);
            let mut seed = 0x1234_5678_9abc_def0u64;
            let mut next_u64 = || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                seed
            };
            for r in 0..rows {
                // Intentionally vary per-row magnitudes (0.05 to 2.5) to test per-row scaling
                let row_scale = if r % 11 == 0 {
                    0.0
                } else {
                    0.05 + ((r % 7) as f32) * 0.35
                };
                for _ in 0..cols {
                    let u = ((next_u64() >> 40) as f32) / ((1u32 << 24) as f32);
                    weights_f.push((u * 2.0 - 1.0) * row_scale);
                }
            }

            let m_i8 = Rwkv7Matrix::quantize_from_f32(MatrixDtype::Int8Row, rows, cols, &weights_f);
            let m_i4 =
                Rwkv7Matrix::quantize_from_f32(MatrixDtype::Int4Group64, rows, cols, &weights_f);

            // Round-trip binary serialization check
            for m in [&m_i8, &m_i4] {
                let mut enc = Vec::new();
                m.encode(&mut enc);
                let mut cur = 0usize;
                let dec = Rwkv7Matrix::decode(&enc, &mut cur, rows, cols).unwrap();
                assert_eq!(cur, enc.len());
                assert_eq!(&dec, m);
            }

            // Generate 16 diverse Q12 input vectors including extreme ±ACT_CLAMP_Q12 lanes
            let mut xs: Vec<Vec<i32>> = Vec::with_capacity(16);
            for b in 0..16 {
                let mut v = Vec::with_capacity(cols);
                for c in 0..cols {
                    let raw = if b == 15 {
                        if (c & 1) == 0 {
                            ACT_CLAMP_Q12
                        } else {
                            -ACT_CLAMP_Q12
                        }
                    } else {
                        ((next_u64() >> 45) as i32) - 262_144
                    };
                    v.push(raw.clamp(-ACT_CLAMP_Q12, ACT_CLAMP_Q12));
                }
                xs.push(v);
            }
            let x_refs: Vec<&[i32]> = xs.iter().map(Vec::as_slice).collect();

            for mat in [&m_i8, &m_i4] {
                // Single-vector reference
                let mut single_outs: Vec<Vec<i32>> = (0..16).map(|_| vec![0i32; rows]).collect();
                for b in 0..16 {
                    mat.matvec_q12(x_refs[b], &mut single_outs[b]);
                }

                // Lockstep batched execution (`batch = 16`)
                let mut batch_outs: Vec<Vec<i32>> = (0..16).map(|_| vec![0i32; rows]).collect();
                let mut out_refs: Vec<&mut [i32]> =
                    batch_outs.iter_mut().map(Vec::as_mut_slice).collect();
                mat.matmul_batch_q12(&x_refs, &mut out_refs);

                assert_eq!(
                    batch_outs, single_outs,
                    "batch=16 must be 100% bit-identical to batch=1 for {:?} ({rows}x{cols})",
                    mat.dtype()
                );

                // Row lookup sanity on non-zero row 1
                let mut row1 = vec![0i32; cols];
                mat.row_q12(1, &mut row1);
                assert!(row1.iter().any(|&v| v != 0));
            }
        }
    }
}
