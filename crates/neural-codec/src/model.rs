//! `RNLM1` — Frozen Bit-Exact Integer-Quantized RWKV Autoregressive Byte Predictor.
//!
//! Binary layout (`.rnlm`, 50-year archival self-describing little-endian format):
//! ```text
//! [0..64)   Fixed 64-byte RNLM1 header (version, arch_id, d_model, d_ffn, n_layers,
//!           vocab_size=256, adaptive_mix_q10, adaptive_ctx_order, flags, param_count)
//! [64..]    Deterministic tensor stream:
//!           - embed_w: QuantizedMatrix (256 x d_model)
//!           - layers[0..n_layers]:
//!               ln1_gain[d_model] (i16 Q10)
//!               time_mix_mu[d_model] (i16 Q10)
//!               time_decay[d_model] (i16 Q10)
//!               w_r, w_k, w_v, w_o (d_model x d_model QuantizedMatrix)
//!               ln2_gain[d_model] (i16 Q10)
//!               ffn_r (d_model x d_model), ffn_k (d_ffn x d_model), ffn_v (d_model x d_ffn)
//!           - ln_out_gain[d_model] (i16 Q10)
//!           - head_w: QuantizedMatrix (256 x d_model)
//!           - head_b: [i32; 256] (Q10)
//!           - optional static bigram prior [i16; 256 * 256] (when RNLM_FLAG_HAS_BIGRAM_PRIOR set)
//! ```
//!
//! Scales seamlessly from compact CPU-trained models (`d_model=16..64`, `~150 KiB–1 MiB`)
//! to frozen 150M-parameter int8 RWKV models (`d_model=1024, d_ffn=3072, n_layers=12`, `~140 MiB`)
//! distributed once via `BEP 52` BitTorrent v2 and pinned in `RootManifestPayload.codec_artifacts`.

use sha2::{Digest, Sha256};

use crate::error::NeuralCodecError;
use crate::math::{int_sigmoid_q10, logits_to_cdf_12bit, rms_norm_q10, QuantizedMatrix, Q_BITS, Q_SCALE};

/// 4-byte binary magic for `.rnlm` frozen integer language model artifacts.
pub const RNLM_MAGIC: &[u8; 4] = b"RNLM";
/// Current `.rnlm` binary schema version.
pub const RNLM_VERSION: u32 = 1;
/// Architecture ID for bit-exact Int8 RWKV byte-level predictor.
pub const RNLM_ARCH_INT8_RWKV_V1: u32 = 1;
/// Fixed header size in bytes.
pub const RNLM_HEADER_LEN: usize = 64;
/// Byte-level universal vocabulary (`0..=255`).
pub const RNLM_VOCAB_SIZE: usize = 256;
/// Header flag bit: model includes a frozen 256x256 static byte-bigram Q10 prior table.
pub const RNLM_FLAG_HAS_BIGRAM_PRIOR: u32 = 1 << 0;

/// Fixed deterministic hash table sizes for the optional chunk-local integer cache adapter.
const CTX_BUCKETS: usize = 16_384;
const CTX_MASK: usize = CTX_BUCKETS - 1;
const MATCH_BUCKETS: usize = 16_384;
const MATCH_MASK: usize = MATCH_BUCKETS - 1;

/// Configuration header of a frozen `.rnlm` model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RnlmConfig {
    pub d_model: usize,
    pub d_ffn: usize,
    pub n_layers: usize,
    /// Deterministic integer cache-LM residual weight in Q10 (`0` = pure frozen RWKV, `1024` = 1.0x).
    pub adaptive_mix_q10: u32,
    /// Maximum byte context order (`0..=8`) tracked by the chunk-local integer cache adapter.
    pub adaptive_ctx_order: u32,
    /// Feature flags (`RNLM_FLAG_HAS_BIGRAM_PRIOR`).
    pub flags: u32,
}

impl RnlmConfig {
    /// Calculates the exact quantized parameter count of this Int8 RWKV architecture.
    pub fn param_count(&self) -> u64 {
        let d = self.d_model as u64;
        let f = self.d_ffn as u64;
        let v = RNLM_VOCAB_SIZE as u64;
        let embed_and_head = 2 * v * d + v + d;
        let per_layer = 4 * d + 5 * d * d + 2 * f * d;
        let bigram = if (self.flags & RNLM_FLAG_HAS_BIGRAM_PRIOR) != 0 {
            v * v
        } else {
            0
        };
        embed_and_head + (self.n_layers as u64) * per_layer + bigram
    }
}

/// One frozen integer-quantized RWKV block (Time-Mixing + Squared-ReLU Channel-Mixing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Int8RwkvLayer {
    pub ln1_gain: Vec<i16>,
    pub time_mix_mu: Vec<i16>,
    pub time_decay: Vec<i16>,
    pub w_r: QuantizedMatrix,
    pub w_k: QuantizedMatrix,
    pub w_v: QuantizedMatrix,
    pub w_o: QuantizedMatrix,
    pub ln2_gain: Vec<i16>,
    pub ffn_r: QuantizedMatrix,
    pub ffn_k: QuantizedMatrix,
    pub ffn_v: QuantizedMatrix,
}

/// Complete legacy `RNLM1` byte-level Int8 RWKV tensor payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RnlmV1Model {
    pub config: RnlmConfig,
    pub embed_w: QuantizedMatrix,
    pub layers: Vec<Int8RwkvLayer>,
    pub ln_out_gain: Vec<i16>,
    pub head_w: QuantizedMatrix,
    pub head_b: Vec<i32>,
    /// Optional frozen 256x256 byte-bigram Q10 logit table (`prev_byte * 256 + next_byte`).
    pub bigram_prior_q10: Option<Vec<i16>>,
}

impl RnlmV1Model {
    fn encode_bytes(&self) -> Result<Vec<u8>, NeuralCodecError> {
        self.validate_shapes()?;
        let mut out = Vec::with_capacity(self.config.param_count() as usize + 4096);

        let mut header = [0u8; RNLM_HEADER_LEN];
        header[0..4].copy_from_slice(RNLM_MAGIC);
        header[4..8].copy_from_slice(&RNLM_VERSION.to_le_bytes());
        header[8..12].copy_from_slice(&RNLM_ARCH_INT8_RWKV_V1.to_le_bytes());
        header[12..16].copy_from_slice(&(self.config.d_model as u32).to_le_bytes());
        header[16..20].copy_from_slice(&(self.config.d_ffn as u32).to_le_bytes());
        header[20..24].copy_from_slice(&(self.config.n_layers as u32).to_le_bytes());
        header[24..28].copy_from_slice(&(RNLM_VOCAB_SIZE as u32).to_le_bytes());
        header[28..32].copy_from_slice(&self.config.adaptive_mix_q10.to_le_bytes());
        header[32..36].copy_from_slice(&self.config.adaptive_ctx_order.to_le_bytes());
        header[36..40].copy_from_slice(&self.config.flags.to_le_bytes());
        header[40..48].copy_from_slice(&self.config.param_count().to_le_bytes());
        out.extend_from_slice(&header);

        self.embed_w.encode(&mut out);
        for layer in &self.layers {
            encode_i16_slice(&layer.ln1_gain, &mut out);
            encode_i16_slice(&layer.time_mix_mu, &mut out);
            encode_i16_slice(&layer.time_decay, &mut out);
            layer.w_r.encode(&mut out);
            layer.w_k.encode(&mut out);
            layer.w_v.encode(&mut out);
            layer.w_o.encode(&mut out);
            encode_i16_slice(&layer.ln2_gain, &mut out);
            layer.ffn_r.encode(&mut out);
            layer.ffn_k.encode(&mut out);
            layer.ffn_v.encode(&mut out);
        }
        encode_i16_slice(&self.ln_out_gain, &mut out);
        self.head_w.encode(&mut out);
        for &b in &self.head_b {
            out.extend_from_slice(&b.to_le_bytes());
        }
        if let Some(ref bigram) = self.bigram_prior_q10 {
            encode_i16_slice(bigram, &mut out);
        }
        Ok(out)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, NeuralCodecError> {
        let arch = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if arch != RNLM_ARCH_INT8_RWKV_V1 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "unsupported .rnlm architecture id {arch}"
            )));
        }
        let d_model = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        let d_ffn = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        let n_layers = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
        let vocab_size = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
        let adaptive_mix_q10 = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        let adaptive_ctx_order = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
        let flags = u32::from_le_bytes(bytes[36..40].try_into().unwrap());

        if d_model == 0 || d_model > 8192 || d_ffn == 0 || d_ffn > 32768 || n_layers > 64 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "out-of-range dimensions d_model={d_model}, d_ffn={d_ffn}, n_layers={n_layers}"
            )));
        }
        if vocab_size != RNLM_VOCAB_SIZE {
            return Err(NeuralCodecError::InvalidModel(format!(
                "expected byte vocab_size {RNLM_VOCAB_SIZE}, got {vocab_size}"
            )));
        }
        if adaptive_mix_q10 > 4_096 || adaptive_ctx_order > 8 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "invalid adaptive cache parameters mix={adaptive_mix_q10}, order={adaptive_ctx_order}"
            )));
        }

        let mut cursor = RNLM_HEADER_LEN;
        let embed_w = QuantizedMatrix::decode(bytes, &mut cursor, RNLM_VOCAB_SIZE, d_model)?;
        let mut layers = Vec::with_capacity(n_layers);
        for _ in 0..n_layers {
            let ln1_gain = decode_i16_vec(bytes, &mut cursor, d_model)?;
            let time_mix_mu = decode_i16_vec(bytes, &mut cursor, d_model)?;
            let time_decay = decode_i16_vec(bytes, &mut cursor, d_model)?;
            let w_r = QuantizedMatrix::decode(bytes, &mut cursor, d_model, d_model)?;
            let w_k = QuantizedMatrix::decode(bytes, &mut cursor, d_model, d_model)?;
            let w_v = QuantizedMatrix::decode(bytes, &mut cursor, d_model, d_model)?;
            let w_o = QuantizedMatrix::decode(bytes, &mut cursor, d_model, d_model)?;
            let ln2_gain = decode_i16_vec(bytes, &mut cursor, d_model)?;
            let ffn_r = QuantizedMatrix::decode(bytes, &mut cursor, d_model, d_model)?;
            let ffn_k = QuantizedMatrix::decode(bytes, &mut cursor, d_ffn, d_model)?;
            let ffn_v = QuantizedMatrix::decode(bytes, &mut cursor, d_model, d_ffn)?;
            layers.push(Int8RwkvLayer {
                ln1_gain,
                time_mix_mu,
                time_decay,
                w_r,
                w_k,
                w_v,
                w_o,
                ln2_gain,
                ffn_r,
                ffn_k,
                ffn_v,
            });
        }
        let ln_out_gain = decode_i16_vec(bytes, &mut cursor, d_model)?;
        let head_w = QuantizedMatrix::decode(bytes, &mut cursor, RNLM_VOCAB_SIZE, d_model)?;
        let head_b = decode_i32_vec(bytes, &mut cursor, RNLM_VOCAB_SIZE)?;
        let bigram_prior_q10 = if (flags & RNLM_FLAG_HAS_BIGRAM_PRIOR) != 0 {
            Some(decode_i16_vec(
                bytes,
                &mut cursor,
                RNLM_VOCAB_SIZE * RNLM_VOCAB_SIZE,
            )?)
        } else {
            None
        };
        if cursor != bytes.len() {
            return Err(NeuralCodecError::InvalidModel(format!(
                "trailing {} unexpected bytes in .rnlm file",
                bytes.len() - cursor
            )));
        }

        let model = Self {
            config: RnlmConfig {
                d_model,
                d_ffn,
                n_layers,
                adaptive_mix_q10,
                adaptive_ctx_order,
                flags,
            },
            embed_w,
            layers,
            ln_out_gain,
            head_w,
            head_b,
            bigram_prior_q10,
        };
        model.validate_shapes()?;
        Ok(model)
    }

    fn validate_shapes(&self) -> Result<(), NeuralCodecError> {
        let d = self.config.d_model;
        let f = self.config.d_ffn;
        if self.layers.len() != self.config.n_layers {
            return Err(NeuralCodecError::InvalidModel(
                "layers.len() != config.n_layers".into(),
            ));
        }
        if self.ln_out_gain.len() != d || self.head_b.len() != RNLM_VOCAB_SIZE {
            return Err(NeuralCodecError::InvalidModel(
                "ln_out_gain or head_b dimension mismatch".into(),
            ));
        }
        for layer in &self.layers {
            if layer.ln1_gain.len() != d
                || layer.time_mix_mu.len() != d
                || layer.time_decay.len() != d
                || layer.ln2_gain.len() != d
                || layer.ffn_k.rows as usize != f
                || layer.ffn_v.cols as usize != f
            {
                return Err(NeuralCodecError::InvalidModel(
                    "Int8RwkvLayer tensor dimension mismatch".into(),
                ));
            }
        }
        let has_flag = (self.config.flags & RNLM_FLAG_HAS_BIGRAM_PRIOR) != 0;
        if has_flag {
            let Some(ref bg) = self.bigram_prior_q10 else {
                return Err(NeuralCodecError::InvalidModel(
                    "RNLM_FLAG_HAS_BIGRAM_PRIOR set without bigram table".into(),
                ));
            };
            if bg.len() != RNLM_VOCAB_SIZE * RNLM_VOCAB_SIZE {
                return Err(NeuralCodecError::InvalidModel(
                    "bigram prior length must be 65536".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Discriminated model payload supporting both legacy `RNLM1` and `RWKV-7 x070` `RNLM2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RnlmVariant {
    V1(Box<RnlmV1Model>),
    V2(Box<crate::rwkv7::Rwkv7Model>),
}

/// Complete immutable frozen integer neural model (`.rnlm`, `RNLM1` or `RNLM2`) with canonical SHA-256 identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RnlmModel {
    /// Summary dimensions populated for both `RNLM1` and `RNLM2` (preserving downstream compatibility).
    pub config: RnlmConfig,
    /// Underlying versioned architecture payload (`RNLM1` byte RWKV or `RNLM2` RWKV-7 `x070`).
    pub variant: RnlmVariant,
    /// Canonical SHA-256 digest of the serialized `.rnlm` bytes (`model_sha256`).
    pub sha256: [u8; 32],
    pub sha256_hex: String,
    pub byte_len: u64,
}

impl RnlmModel {
    /// Finalizes a legacy `RNLM1` model by serializing its canonical `.rnlm` binary and pinning `sha256`.
    pub fn finalize(
        config: RnlmConfig,
        embed_w: QuantizedMatrix,
        layers: Vec<Int8RwkvLayer>,
        ln_out_gain: Vec<i16>,
        head_w: QuantizedMatrix,
        head_b: Vec<i32>,
        bigram_prior_q10: Option<Vec<i16>>,
    ) -> Result<(Self, Vec<u8>), NeuralCodecError> {
        let v1 = RnlmV1Model {
            config: config.clone(),
            embed_w,
            layers,
            ln_out_gain,
            head_w,
            head_b,
            bigram_prior_q10,
        };
        let bytes = v1.encode_bytes()?;
        let sha256: [u8; 32] = Sha256::digest(&bytes).into();
        let sha256_hex = hex::encode(sha256);
        let byte_len = bytes.len() as u64;
        let model = Self {
            config,
            variant: RnlmVariant::V1(Box::new(v1)),
            sha256,
            sha256_hex,
            byte_len,
        };
        Ok((model, bytes))
    }

    /// Finalizes an `RNLM2` (`RWKV-7 x070`) model by serializing its canonical `.rnlm` binary and pinning `sha256`.
    pub fn from_rwkv7(
        rwkv7: crate::rwkv7::Rwkv7Model,
    ) -> Result<(Self, Vec<u8>), NeuralCodecError> {
        let bytes = rwkv7.encode_bytes()?;
        let sha256: [u8; 32] = Sha256::digest(&bytes).into();
        let sha256_hex = hex::encode(sha256);
        let byte_len = bytes.len() as u64;
        let summary_cfg = RnlmConfig {
            d_model: rwkv7.config.n_embd,
            d_ffn: rwkv7.config.d_ffn,
            n_layers: rwkv7.config.n_layer,
            adaptive_mix_q10: rwkv7.config.adaptive_mix_q10 as u32,
            adaptive_ctx_order: rwkv7.config.adaptive_ctx_order as u32,
            flags: rwkv7.config.flags,
        };
        let model = Self {
            config: summary_cfg,
            variant: RnlmVariant::V2(Box::new(rwkv7)),
            sha256,
            sha256_hex,
            byte_len,
        };
        Ok((model, bytes))
    }

    /// Returns the `.rnlm` binary schema version (`1` for `RNLM1`, `2` for `RNLM2`).
    #[inline]
    pub fn version(&self) -> u32 {
        match &self.variant {
            RnlmVariant::V1(_) => RNLM_VERSION,
            RnlmVariant::V2(_) => crate::rwkv7::RNLM_VERSION_2,
        }
    }

    /// Returns the exact parameter count for either `RNLM1` or `RNLM2`.
    #[inline]
    pub fn param_count(&self) -> u64 {
        match &self.variant {
            RnlmVariant::V1(v1) => v1.config.param_count(),
            RnlmVariant::V2(v2) => v2.config.param_count(),
        }
    }

    #[inline]
    pub fn as_v1(&self) -> Option<&RnlmV1Model> {
        match &self.variant {
            RnlmVariant::V1(v1) => Some(v1),
            RnlmVariant::V2(_) => None,
        }
    }

    #[inline]
    pub fn as_v2(&self) -> Option<&crate::rwkv7::Rwkv7Model> {
        match &self.variant {
            RnlmVariant::V1(_) => None,
            RnlmVariant::V2(v2) => Some(v2),
        }
    }

    /// Serializes this model into its canonical little-endian `RNLM1` or `RNLM2` binary format.
    pub fn encode_bytes(&self) -> Result<Vec<u8>, NeuralCodecError> {
        match &self.variant {
            RnlmVariant::V1(v1) => v1.encode_bytes(),
            RnlmVariant::V2(v2) => v2.encode_bytes(),
        }
    }

    /// Loads a frozen `.rnlm` binary model (`RNLM1` or `RNLM2`) and computes its canonical SHA-256 identity.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NeuralCodecError> {
        if bytes.len() < RNLM_HEADER_LEN {
            return Err(NeuralCodecError::InvalidModel(format!(
                ".rnlm buffer too small ({} < {RNLM_HEADER_LEN})",
                bytes.len()
            )));
        }
        if &bytes[0..4] != RNLM_MAGIC {
            return Err(NeuralCodecError::InvalidModel("missing RNLM magic".into()));
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let sha256: [u8; 32] = Sha256::digest(bytes).into();
        let sha256_hex = hex::encode(sha256);
        let byte_len = bytes.len() as u64;

        match version {
            RNLM_VERSION => {
                let v1 = RnlmV1Model::from_bytes(bytes)?;
                let config = v1.config.clone();
                Ok(Self {
                    config,
                    variant: RnlmVariant::V1(Box::new(v1)),
                    sha256,
                    sha256_hex,
                    byte_len,
                })
            }
            crate::rwkv7::RNLM_VERSION_2 => {
                let v2 = crate::rwkv7::Rwkv7Model::from_bytes(bytes)?;
                let config = RnlmConfig {
                    d_model: v2.config.n_embd,
                    d_ffn: v2.config.d_ffn,
                    n_layers: v2.config.n_layer,
                    adaptive_mix_q10: v2.config.adaptive_mix_q10 as u32,
                    adaptive_ctx_order: v2.config.adaptive_ctx_order as u32,
                    flags: v2.config.flags,
                };
                Ok(Self {
                    config,
                    variant: RnlmVariant::V2(Box::new(v2)),
                    sha256,
                    sha256_hex,
                    byte_len,
                })
            }
            other => Err(NeuralCodecError::InvalidModel(format!(
                "unsupported .rnlm version {other}"
            ))),
        }
    }

    /// Loads a frozen `.rnlm` binary model while strictly enforcing `SHA-256(bytes) == expected_sha256`.
    pub fn from_verified_bytes(
        expected_sha256: &str,
        bytes: &[u8],
    ) -> Result<Self, NeuralCodecError> {
        let actual_hex = hex::encode(Sha256::digest(bytes));
        if !actual_hex.eq_ignore_ascii_case(expected_sha256) {
            return Err(NeuralCodecError::IntegrityMismatch {
                expected: expected_sha256.to_ascii_lowercase(),
                actual: actual_hex,
            });
        }
        Self::from_bytes(bytes)
    }

    /// Allocates a fresh zero-initialized legacy `RNLM1` recurrent inference state for one chunk.
    pub fn new_state(&self) -> RnlmState {
        RnlmState::new(&self.config)
    }
}

/// Compact 4-slot deterministic integer context bucket (zero randomized hashing!).
#[derive(Debug, Clone, Copy, Default)]
struct CtxBucket {
    syms: [u8; 4],
    counts: [u8; 4],
}

impl CtxBucket {
    #[inline]
    fn observe(&mut self, sym: u8) {
        let mut empty_slot: Option<usize> = None;
        let mut min_slot = 0usize;
        let mut min_count = u8::MAX;
        for i in 0..4 {
            let c = self.counts[i];
            if c > 0 && self.syms[i] == sym {
                if c < 250 {
                    self.counts[i] = c + 1;
                } else {
                    // Deterministic integer halving on saturation keeps recency sharp
                    for cnt in &mut self.counts {
                        *cnt = (*cnt + 1) >> 1;
                    }
                }
                return;
            }
            if c == 0 && empty_slot.is_none() {
                empty_slot = Some(i);
            }
            if c < min_count {
                min_count = c;
                min_slot = i;
            }
        }
        let target = empty_slot.unwrap_or(min_slot);
        self.syms[target] = sym;
        self.counts[target] = 1;
    }

    #[inline]
    fn accumulate_logits(&self, weight_q10: i32, out_logits: &mut [i32; 256]) {
        let mut total: u32 = 0;
        for &c in &self.counts {
            total += c as u32;
        }
        if total == 0 {
            return;
        }
        for i in 0..4 {
            let c = self.counts[i] as u32;
            if c > 0 {
                // Integer log-like sharpness proportional to `(c / (total + 1))`
                let boost = ((weight_q10 as i64) * (c as i64) / ((total + 1) as i64)) as i32;
                let s = self.syms[i] as usize;
                out_logits[s] = out_logits[s].saturating_add(boost);
            }
        }
    }
}

/// Deterministic chunk-local integer cache-LM adapter (multi-order context + longest-match).
/// Reset strictly at every independent chapter chunk boundary so chunks decode in parallel!
struct DeterministicIntCache {
    max_order: usize,
    history: Vec<u8>,
    ctx_tables: Vec<Vec<CtxBucket>>,
    /// Direct-mapped 4-byte suffix hash -> last index in `history` (`u32::MAX` = empty).
    match_pos: Vec<u32>,
    /// Active longest-match pointer `(matched_history_idx, match_len)`.
    active_match: Option<(usize, u32)>,
}

impl DeterministicIntCache {
    fn new(max_order: usize) -> Self {
        let orders = max_order.min(8);
        let ctx_tables = (0..orders)
            .map(|_| vec![CtxBucket::default(); CTX_BUCKETS])
            .collect();
        let match_pos = if orders > 0 {
            vec![u32::MAX; MATCH_BUCKETS]
        } else {
            Vec::new()
        };
        Self {
            max_order: orders,
            history: Vec::with_capacity(20_480),
            ctx_tables,
            match_pos,
            active_match: None,
        }
    }

    fn reset(&mut self) {
        self.history.clear();
        for tbl in &mut self.ctx_tables {
            tbl.fill(CtxBucket::default());
        }
        self.match_pos.fill(u32::MAX);
        self.active_match = None;
    }

    #[inline]
    fn context_hash(&self, order: usize) -> usize {
        let len = self.history.len();
        // Fixed deterministic FNV-1a 32-bit hash over exact last `order` bytes
        let mut h: u32 = 2_166_136_261u32 ^ ((order as u32).wrapping_mul(16_777_619));
        for &b in &self.history[len - order..len] {
            h ^= b as u32;
            h = h.wrapping_mul(16_777_619);
        }
        (h as usize) & CTX_MASK
    }

    #[inline]
    fn match_hash_4(&self) -> Option<usize> {
        let len = self.history.len();
        if len < 4 {
            return None;
        }
        let s = &self.history[len - 4..len];
        let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
        let h = v.wrapping_mul(2_654_435_761u32) >> 18;
        Some((h as usize) & MATCH_MASK)
    }

    /// Computes deterministic integer Q10 residual logits from chunk-local context & active match.
    fn add_cache_logits(&self, mix_q10: u32, logits: &mut [i32; 256]) {
        if self.max_order == 0 || mix_q10 == 0 || self.history.is_empty() {
            return;
        }
        let mut cache_logits = [0i32; 256];
        let avail = self.history.len().min(self.max_order);
        // Higher context orders earn exponentially sharper integer weights
        const ORDER_WEIGHTS: [i32; 8] = [600, 1_100, 1_700, 2_400, 3_100, 3_800, 4_400, 5_000];
        for order in 1..=avail {
            let bucket_idx = self.context_hash(order);
            self.ctx_tables[order - 1][bucket_idx]
                .accumulate_logits(ORDER_WEIGHTS[order - 1], &mut cache_logits);
        }

        // Longest-match continuation boost (crucial for character names, CBOR keys, repeated clauses)
        if let Some((mpos, mlen)) = self.active_match {
            if mpos < self.history.len() {
                let pred = self.history[mpos] as usize;
                let bonus = (1_800 + (mlen.min(32) as i32) * 220).min(7_500);
                cache_logits[pred] = cache_logits[pred].saturating_add(bonus);
            }
        }

        let mix = mix_q10 as i64;
        for i in 0..256 {
            if cache_logits[i] != 0 {
                let delta = ((cache_logits[i] as i64 * mix) >> Q_BITS) as i32;
                logits[i] = logits[i].saturating_add(delta);
            }
        }
    }

    /// Deterministically updates context tables and longest-match state after observing `byte`.
    fn observe(&mut self, byte: u8) {
        if self.max_order == 0 {
            return;
        }
        let len = self.history.len();
        let avail = len.min(self.max_order);
        for order in 1..=avail {
            let bucket_idx = self.context_hash(order);
            self.ctx_tables[order - 1][bucket_idx].observe(byte);
        }

        // Update active longest-match pointer
        let continued = match self.active_match {
            Some((mpos, mlen)) if mpos < len && self.history[mpos] == byte => {
                Some((mpos + 1, mlen.saturating_add(1)))
            }
            _ => None,
        };

        // Record current 4-byte suffix hash -> position before pushing `byte`
        let h4_opt = self.match_hash_4();
        let prev_match = h4_opt.and_then(|h| {
            let p = self.match_pos[h];
            (p != u32::MAX).then_some(p as usize)
        });
        if let Some(h) = h4_opt {
            self.match_pos[h] = len as u32;
        }

        self.history.push(byte);

        // If active match broke, attempt to lock onto the previous occurrence of the new 4-byte suffix!
        self.active_match = continued.or_else(|| {
            if let Some(prev) = prev_match {
                if prev < len && self.history[prev] == byte {
                    return Some((prev + 1, 5));
                }
            }
            // Also check the newly formed 4-byte suffix ending with `byte`
            let new_h4 = self.match_hash_4()?;
            let cand = self.match_pos[new_h4];
            if cand != u32::MAX && (cand as usize) < self.history.len().saturating_sub(1) {
                let c = cand as usize;
                // Verify exact 4-byte match to avoid hash-collision false positives
                let cur_len = self.history.len();
                if c >= 4
                    && self.history[c - 4..c] == self.history[cur_len - 4..cur_len]
                {
                    return Some((c, 4));
                }
            }
            None
        });
    }
}

/// Recurrent per-chunk inference state for [`RnlmModel`] (100% integer-only).
pub struct RnlmState {
    d_model: usize,
    prev_x: Vec<Vec<i32>>,
    rwkv_state: Vec<Vec<i32>>,
    /// Scratch buffers reused across steps for zero per-byte heap allocation!
    x_buf: Vec<i32>,
    xn_buf: Vec<i32>,
    xmix_buf: Vec<i32>,
    r_buf: Vec<i32>,
    k_buf: Vec<i32>,
    v_buf: Vec<i32>,
    o_buf: Vec<i32>,
    ffn_k_buf: Vec<i32>,
    logits_buf: [i32; 256],
    last_byte: Option<u8>,
    cache: DeterministicIntCache,
}

impl RnlmState {
    pub fn new(cfg: &RnlmConfig) -> Self {
        let d = cfg.d_model;
        let f = cfg.d_ffn;
        let l = cfg.n_layers;
        Self {
            d_model: d,
            prev_x: vec![vec![0i32; d]; l],
            rwkv_state: vec![vec![0i32; d]; l],
            x_buf: vec![0i32; d],
            xn_buf: vec![0i32; d],
            xmix_buf: vec![0i32; d],
            r_buf: vec![0i32; d],
            k_buf: vec![0i32; d],
            v_buf: vec![0i32; d],
            o_buf: vec![0i32; d],
            ffn_k_buf: vec![0i32; f],
            logits_buf: [0i32; 256],
            last_byte: None,
            cache: DeterministicIntCache::new(cfg.adaptive_ctx_order as usize),
        }
    }

    /// Resets recurrent hidden state and chunk-local cache cleanly for a new independent chunk.
    pub fn reset(&mut self) {
        for v in &mut self.prev_x {
            v.fill(0);
        }
        for v in &mut self.rwkv_state {
            v.fill(0);
        }
        self.x_buf.fill(0);
        self.logits_buf.fill(0);
        self.last_byte = None;
        self.cache.reset();
    }

    /// Initializes the logits buffer with the unconditioned prior (`head_b`) before any bytes are seen.
    pub fn init_prior(&mut self, model: &RnlmModel) {
        let v1 = model
            .as_v1()
            .expect("RnlmState::init_prior requires an RNLM1 model");
        self.init_prior_v1(v1);
    }

    pub fn init_prior_v1(&mut self, model: &RnlmV1Model) {
        self.reset();
        self.logits_buf.copy_from_slice(&model.head_b);
    }

    /// Feeds a free conditioning metadata prefix (e.g. `[lang=en][year=1962][is_stem=true]...\n`)
    /// through the predictor before coding byte 0 of a chapter chunk.
    pub fn feed_prefix(&mut self, model: &RnlmModel, prefix: &[u8]) {
        let v1 = model
            .as_v1()
            .expect("RnlmState::feed_prefix requires an RNLM1 model");
        self.feed_prefix_v1(v1, prefix);
    }

    pub fn feed_prefix_v1(&mut self, model: &RnlmV1Model, prefix: &[u8]) {
        self.init_prior_v1(model);
        for &b in prefix {
            self.step_byte_v1(model, b);
        }
    }

    /// Returns the Q10 post-RMSNorm final RWKV hidden vector produced by the latest `step_byte`.
    #[inline]
    pub fn last_normed_hidden(&self) -> &[i32] {
        &self.xn_buf
    }

    /// Returns the bit-exact 12-bit rANS cumulative distribution for the next byte.
    pub fn predict_cdf(&self, model: &RnlmModel) -> [u16; 257] {
        let v1 = model
            .as_v1()
            .expect("RnlmState::predict_cdf requires an RNLM1 model");
        self.predict_cdf_v1(v1)
    }

    pub fn predict_cdf_v1(&self, model: &RnlmV1Model) -> [u16; 257] {
        let mut combined = self.logits_buf;
        if let (Some(prev), Some(ref bigram)) = (self.last_byte, &model.bigram_prior_q10) {
            let row = &bigram[(prev as usize) * 256..(prev as usize + 1) * 256];
            for i in 0..256 {
                combined[i] = combined[i].saturating_add(row[i] as i32);
            }
        }
        if model.config.adaptive_mix_q10 > 0 {
            self.cache
                .add_cache_logits(model.config.adaptive_mix_q10, &mut combined);
        }
        logits_to_cdf_12bit(&combined)
    }

    /// Advances the bit-exact integer RWKV state and chunk-local cache by one observed `byte`.
    /// Strictly zero floating-point operations!
    pub fn step_byte(&mut self, model: &RnlmModel, byte: u8) {
        let v1 = model
            .as_v1()
            .expect("RnlmState::step_byte requires an RNLM1 model");
        self.step_byte_v1(v1, byte);
    }

    pub fn step_byte_v1(&mut self, model: &RnlmV1Model, byte: u8) {
        let d = self.d_model;
        model.embed_w.row_q10(byte as usize, &mut self.x_buf);

        for (layer_idx, layer) in model.layers.iter().enumerate() {
            // 1. Time-Mixing (Token Shift + Exponential Decay Linear Recurrence)
            rms_norm_q10(&self.x_buf, &layer.ln1_gain, &mut self.xn_buf);
            let prev = &mut self.prev_x[layer_idx];
            for i in 0..d {
                let mu = (layer.time_mix_mu[i] as i32).clamp(0, Q_SCALE) as i64;
                let cur = self.xn_buf[i] as i64;
                let prv = prev[i] as i64;
                self.xmix_buf[i] = ((mu * cur + (Q_SCALE as i64 - mu) * prv) >> Q_BITS) as i32;
                prev[i] = self.xn_buf[i];
            }

            layer.w_r.matvec_q10(&self.xmix_buf, &mut self.r_buf);
            layer.w_k.matvec_q10(&self.xmix_buf, &mut self.k_buf);
            layer.w_v.matvec_q10(&self.xmix_buf, &mut self.v_buf);

            let state = &mut self.rwkv_state[layer_idx];
            for i in 0..d {
                let r = int_sigmoid_q10(self.r_buf[i]) as i64;
                let k_gate = int_sigmoid_q10(self.k_buf[i]) as i64;
                let kv = (k_gate * (self.v_buf[i] as i64)) >> Q_BITS;
                let decay = (layer.time_decay[i] as i32).clamp(0, Q_SCALE) as i64;
                let next_s = ((decay * (state[i] as i64) + (Q_SCALE as i64 - decay) * kv) >> Q_BITS)
                    .clamp(-32_768, 32_767) as i32;
                state[i] = next_s;
                self.k_buf[i] = ((r * (next_s as i64)) >> Q_BITS) as i32;
            }

            layer.w_o.matvec_q10(&self.k_buf, &mut self.o_buf);
            for i in 0..d {
                self.x_buf[i] = self.x_buf[i].saturating_add(self.o_buf[i]).clamp(-32_768, 32_767);
            }

            // 2. Channel-Mixing (Squared-ReLU FFN — pure integer multiply + shift!)
            rms_norm_q10(&self.x_buf, &layer.ln2_gain, &mut self.xn_buf);
            layer.ffn_r.matvec_q10(&self.xn_buf, &mut self.r_buf);
            layer.ffn_k.matvec_q10(&self.xn_buf, &mut self.ffn_k_buf);
            for v in &mut self.ffn_k_buf {
                if *v > 0 {
                    let c = (*v).min(4_096) as i64;
                    *v = ((c * c) >> Q_BITS) as i32;
                } else {
                    *v = 0;
                }
            }
            layer.ffn_v.matvec_q10(&self.ffn_k_buf, &mut self.o_buf);
            for i in 0..d {
                let r = int_sigmoid_q10(self.r_buf[i]) as i64;
                let gated = ((r * (self.o_buf[i] as i64)) >> Q_BITS) as i32;
                self.x_buf[i] = self.x_buf[i].saturating_add(gated).clamp(-32_768, 32_767);
            }
        }

        // 3. Final RMSNorm + Int8 Head projection + bias
        rms_norm_q10(&self.x_buf, &model.ln_out_gain, &mut self.xn_buf);
        model.head_w.matvec_q10(&self.xn_buf, &mut self.logits_buf);
        for (l, &b) in self.logits_buf.iter_mut().zip(model.head_b.iter()) {
            *l = l.saturating_add(b);
        }

        self.last_byte = Some(byte);
        self.cache.observe(byte);
    }
}

fn encode_i16_slice(vals: &[i16], out: &mut Vec<u8>) {
    out.reserve(vals.len() * 2);
    for &v in vals {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn decode_i16_vec(
    bytes: &[u8],
    cursor: &mut usize,
    count: usize,
) -> Result<Vec<i16>, NeuralCodecError> {
    let needed = count * 2;
    if *cursor + needed > bytes.len() {
        return Err(NeuralCodecError::InvalidModel(
            "truncated i16 tensor in .rnlm".into(),
        ));
    }
    let mut out = Vec::with_capacity(count);
    for &chunk in bytes[*cursor..*cursor + needed].as_chunks::<2>().0 {
        out.push(i16::from_le_bytes(chunk));
    }
    *cursor += needed;
    Ok(out)
}

fn decode_i32_vec(
    bytes: &[u8],
    cursor: &mut usize,
    count: usize,
) -> Result<Vec<i32>, NeuralCodecError> {
    let needed = count * 4;
    if *cursor + needed > bytes.len() {
        return Err(NeuralCodecError::InvalidModel(
            "truncated i32 tensor in .rnlm".into(),
        ));
    }
    let mut out = Vec::with_capacity(count);
    for &chunk in bytes[*cursor..*cursor + needed].as_chunks::<4>().0 {
        out.push(i32::from_le_bytes(chunk));
    }
    *cursor += needed;
    Ok(out)
}
