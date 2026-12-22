//! `RNLM2` — Bit-Exact Zero-Float Integer-Quantized `RWKV-7 "Goose" x070` Predictor.
//!
//! Matches BlinkDL's `RWKV_x070` (`rwkv7-g1d-0.1b-20260129-ctx8192.pth`: `n_layer=12`, `n_embd=768`,
//! `n_head=12`, `head_size=64`, `vocab_size=65_536`) with **zero floating-point instructions**
//! anywhere in inference, state updates, norms, LUTs, or 24-bit softmax CDF construction.
//!
//! Binary wire layout (`RNLM2`, little-endian, 50-year archival self-describing format):
//! ```text
//! [0..64)   Fixed 64-byte RNLM2 header:
//!             [0..4)   magic: "RNLM"
//!             [4..8)   version: u32 = 2
//!             [8..12)  arch_id: u32 = 2 (RNLM_ARCH_RWKV7_X070_V1)
//!             [12..16) vocab_size: u32 (257..=65_536)
//!             [16..20) n_layer: u32 (1..=64)
//!             [20..24) n_embd: u32 (1..=8192)
//!             [24..28) n_head: u32 (1..=128)
//!             [28..32) head_size: u32 (n_head * head_size == n_embd)
//!             [32..36) d_ffn: u32 (1..=32_768)
//!             [36..38) decay_lora: u16
//!             [38..40) iclr_lora: u16
//!             [40..42) val_lora: u16
//!             [42..44) gate_lora: u16
//!             [44]     quant_mode: u8 (0 = Q8, 1 = Q4Mixed, 2 = Q4All)
//!             [45]     adaptive_ctx_order: u8 (0..=4)
//!             [46..48) adaptive_mix_q10: u16 (0..=4096)
//!             [48..52) flags: u32 (bit 0 = RNLM2_FLAG_HAS_HEAD_BIAS)
//!             [52..56) vocab_compressed_len: u32
//!             [56..64) param_count: u64
//! [64..64+V] Zstd-compressed canonical RWKV World vocab table (`RwkvWorldTokenizer`)
//! [tensors]  Deterministic tensor stream (all matrices stored as `(out_features, in_features)`):
//!            - emb_w: Rwkv7Matrix(vocab_size, n_embd) (blocks.0.ln0 folded offline on export)
//!            - layers[0..n_layer]:
//!                ln1_w[C], ln1_b[C] (i32 Q12)
//!                x_r[C], x_w[C], x_k[C], x_v[C], x_a[C], x_g[C] (i32 Q12)
//!                w0[C] (i32 Q12), w1(decay_lora, C), w2(C, decay_lora)
//!                a0[C] (i32 Q12), a1(iclr_lora, C), a2(C, iclr_lora)
//!                if l > 0: v0[C] (i32 Q12), v1(val_lora, C), v2(C, val_lora)
//!                g1(gate_lora, C), g2(C, gate_lora)
//!                k_k[C], k_a[C], r_k[C] (i32 Q12)
//!                receptance(C, C), key(C, C), value(C, C), output(C, C)
//!                ln_x_w[C], ln_x_b[C] (i32 Q12)
//!                ln2_w[C], ln2_b[C] (i32 Q12)
//!                ffn_x_k[C] (i32 Q12)
//!                ffn_key(d_ffn, C), ffn_value(C, d_ffn)
//!            - ln_out_w[C], ln_out_b[C] (i32 Q12)
//!            - head_w: Rwkv7Matrix(vocab_size, n_embd)
//!            - optional head_b[vocab_size] (i32 Q12, when RNLM2_FLAG_HAS_HEAD_BIAS set)
//! ```

use crate::error::NeuralCodecError;
use crate::math::{
    group_norm_q12, int_rwkv7_decay_q15, int_sigmoid_q15, int_tanh_q12, l2_norm_per_head_q15,
    layer_norm_q12, logits_to_cdf_24bit, logits_to_cdf_24bit_into, MatrixDtype, Rwkv7Matrix,
    ACT_CLAMP_Q12, EPS_GN_Q24, EPS_LN_Q24, MAX_RNLM2_VOCAB_SIZE, Q12_SCALE, Q15_SCALE,
    STATE_CLAMP_Q15,
};
use crate::model::{RNLM_HEADER_LEN, RNLM_MAGIC};
use crate::tokenizer::{RwkvWorldTokenizer, RWKV7_BOS_TOKEN};

/// `.rnlm` schema version 2 (RWKV-7 `x070` + embedded 65k vocab + 24-bit rANS).
pub const RNLM_VERSION_2: u32 = 2;
/// Architecture ID for bit-exact integer `RWKV-7 x070`.
pub const RNLM_ARCH_RWKV7_X070_V1: u32 = 2;
/// Header flag bit: optional `head_b[vocab_size]` Q12 bias vector follows `head_w`.
pub const RNLM2_FLAG_HAS_HEAD_BIAS: u32 = 1 << 0;

/// Quantization preset recorded in the `RNLM2` header (individual matrices also carry their own
/// `MatrixDtype` tag for self-describing archival decoding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Rwkv7QuantMode {
    /// Pure `Int8Row` everywhere (~191 MB for 0.1B; default official pre-ship target).
    Q8 = 0,
    /// `Int4Group64` for large `R/K/V/O`, `ffn_key/ffn_value`, `head` + `Int8Row` for `emb` & LoRAs (~125 MB).
    Q4Mixed = 1,
    /// `Int4Group64` for all weight matrices (~101 MB).
    Q4All = 2,
}

impl Rwkv7QuantMode {
    pub fn from_u8(v: u8) -> Result<Self, NeuralCodecError> {
        match v {
            0 => Ok(Self::Q8),
            1 => Ok(Self::Q4Mixed),
            2 => Ok(Self::Q4All),
            other => Err(NeuralCodecError::InvalidModel(format!(
                "unsupported RNLM2 quant_mode {other}"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Q8 => "q8",
            Self::Q4Mixed => "q4_mixed",
            Self::Q4All => "q4_all",
        }
    }
}

/// Architectural configuration of a frozen `RNLM2` (`RWKV-7 x070`) model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rwkv7Config {
    pub vocab_size: usize,
    pub n_layer: usize,
    pub n_embd: usize,
    pub n_head: usize,
    pub head_size: usize,
    pub d_ffn: usize,
    pub decay_lora: usize,
    pub iclr_lora: usize,
    pub val_lora: usize,
    pub gate_lora: usize,
    pub quant_mode: Rwkv7QuantMode,
    /// Chunk-local deterministic token N-gram cache order (`0..=4`; `0` = disabled).
    pub adaptive_ctx_order: u8,
    /// Chunk-local deterministic token cache logit weight in Q10 (`0` = disabled, `1024` = 1.0x).
    pub adaptive_mix_q10: u16,
    /// Feature flags (`RNLM2_FLAG_HAS_HEAD_BIAS`).
    pub flags: u32,
}

impl Rwkv7Config {
    pub fn validate(&self) -> Result<(), NeuralCodecError> {
        if !(257..=MAX_RNLM2_VOCAB_SIZE).contains(&self.vocab_size) {
            return Err(NeuralCodecError::InvalidModel(format!(
                "RNLM2 vocab_size {} out of range 257..={MAX_RNLM2_VOCAB_SIZE}",
                self.vocab_size
            )));
        }
        if self.n_layer == 0 || self.n_layer > 64 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "RNLM2 n_layer {} out of range 1..=64",
                self.n_layer
            )));
        }
        if self.n_embd == 0 || self.n_embd > 8192 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "RNLM2 n_embd {} out of range 1..=8192",
                self.n_embd
            )));
        }
        if self.n_head == 0 || self.n_head > 128 || self.head_size == 0 || self.n_head * self.head_size != self.n_embd {
            return Err(NeuralCodecError::InvalidModel(format!(
                "RNLM2 invalid heads: n_head={} * head_size={} != n_embd={}",
                self.n_head, self.head_size, self.n_embd
            )));
        }
        if self.d_ffn == 0 || self.d_ffn > 32_768 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "RNLM2 d_ffn {} out of range 1..=32768",
                self.d_ffn
            )));
        }
        if self.decay_lora == 0
            || self.decay_lora > 2048
            || self.iclr_lora == 0
            || self.iclr_lora > 2048
            || self.gate_lora == 0
            || self.gate_lora > 2048
            || (self.n_layer > 1 && (self.val_lora == 0 || self.val_lora > 2048))
        {
            return Err(NeuralCodecError::InvalidModel(format!(
                "RNLM2 invalid LoRA dims decay={}, iclr={}, val={}, gate={}",
                self.decay_lora, self.iclr_lora, self.val_lora, self.gate_lora
            )));
        }
        if self.adaptive_ctx_order > 4 || self.adaptive_mix_q10 > 4_096 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "RNLM2 invalid adaptive token cache params order={}, mix={}",
                self.adaptive_ctx_order, self.adaptive_mix_q10
            )));
        }
        Ok(())
    }

    /// Exact parameter count across embedding, all RWKV-7 blocks, final LayerNorm, and LM head.
    pub fn param_count(&self) -> u64 {
        let v = self.vocab_size as u64;
        let c = self.n_embd as u64;
        let f = self.d_ffn as u64;
        let l = self.n_layer as u64;
        let emb_and_head = 2 * v * c
            + 2 * c
            + if (self.flags & RNLM2_FLAG_HAS_HEAD_BIAS) != 0 {
                v
            } else {
                0
            };
        // Per-layer 1D vectors: ln1(2) + x_mix(6) + w0(1) + a0(1) + k_k,k_a,r_k(3) + ln_x(2) + ln2(2) + ffn_x_k(1) = 18 * C
        let per_layer_1d = 18 * c;
        let per_layer_2d = 4 * c * c
            + 2 * f * c
            + 2 * (self.decay_lora as u64) * c
            + 2 * (self.iclr_lora as u64) * c
            + 2 * (self.gate_lora as u64) * c;
        let val_res_layers = l.saturating_sub(1);
        let val_res_total = val_res_layers * (c + 2 * (self.val_lora as u64) * c);
        emb_and_head + l * (per_layer_1d + per_layer_2d) + val_res_total
    }
}

/// Optional value-residual LoRA (`v0`, `v1`, `v2`) present on layers `1..n_layer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rwkv7ValueResidual {
    /// Bias in Q12 (`C`).
    pub v0: Vec<i32>,
    /// Down-projection `(val_lora, C)`.
    pub v1: Rwkv7Matrix,
    /// Up-projection `(C, val_lora)`.
    pub v2: Rwkv7Matrix,
}

/// One frozen bit-exact integer `RWKV-7 x070` layer (Time-Mixing with Delta-Rule WKV + Squared-ReLU FFN).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rwkv7Layer {
    pub ln1_w: Vec<i32>,
    pub ln1_b: Vec<i32>,
    pub x_r: Vec<i32>,
    pub x_w: Vec<i32>,
    pub x_k: Vec<i32>,
    pub x_v: Vec<i32>,
    pub x_a: Vec<i32>,
    pub x_g: Vec<i32>,
    pub w0: Vec<i32>,
    pub w1: Rwkv7Matrix,
    pub w2: Rwkv7Matrix,
    pub a0: Vec<i32>,
    pub a1: Rwkv7Matrix,
    pub a2: Rwkv7Matrix,
    pub value_residual: Option<Rwkv7ValueResidual>,
    pub g1: Rwkv7Matrix,
    pub g2: Rwkv7Matrix,
    pub k_k: Vec<i32>,
    pub k_a: Vec<i32>,
    pub r_k: Vec<i32>,
    pub receptance: Rwkv7Matrix,
    pub key: Rwkv7Matrix,
    pub value: Rwkv7Matrix,
    pub output: Rwkv7Matrix,
    pub ln_x_w: Vec<i32>,
    pub ln_x_b: Vec<i32>,
    pub ln2_w: Vec<i32>,
    pub ln2_b: Vec<i32>,
    pub ffn_x_k: Vec<i32>,
    pub ffn_key: Rwkv7Matrix,
    pub ffn_value: Rwkv7Matrix,
}

/// Complete immutable frozen integer `RWKV-7 x070` (`RNLM2`) model with embedded byte-trie tokenizer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rwkv7Model {
    pub config: Rwkv7Config,
    pub tokenizer: RwkvWorldTokenizer,
    /// Token embedding table `(vocab_size, n_embd)` with `blocks.0.ln0` folded offline during export.
    pub emb_w: Rwkv7Matrix,
    pub layers: Vec<Rwkv7Layer>,
    pub ln_out_w: Vec<i32>,
    pub ln_out_b: Vec<i32>,
    pub head_w: Rwkv7Matrix,
    pub head_b: Option<Vec<i32>>,
}

impl Rwkv7Model {
    /// Allocates a single-stream recurrent state (`batch = 1`).
    pub fn new_state(&self) -> Rwkv7State {
        Rwkv7State::new(&self.config)
    }

    /// Allocates a lockstep batched recurrent state for `batch_size` parallel streams.
    pub fn new_batch_state(&self, batch_size: usize) -> Rwkv7BatchState {
        Rwkv7BatchState::new(&self.config, batch_size)
    }

    /// Validates all tensor shapes strictly against `self.config` and `self.tokenizer`.
    pub fn validate_shapes(&self) -> Result<(), NeuralCodecError> {
        self.config.validate()?;
        let v = self.config.vocab_size;
        let c = self.config.n_embd;
        let f = self.config.d_ffn;
        if self.tokenizer.vocab_size() != v {
            return Err(NeuralCodecError::InvalidModel(format!(
                "tokenizer vocab_size {} != config.vocab_size {v}",
                self.tokenizer.vocab_size()
            )));
        }
        if self.emb_w.rows() != v || self.emb_w.cols() != c {
            return Err(NeuralCodecError::InvalidModel(
                "emb_w shape mismatch".into(),
            ));
        }
        if self.layers.len() != self.config.n_layer {
            return Err(NeuralCodecError::InvalidModel(
                "layers.len() != config.n_layer".into(),
            ));
        }
        for (l_idx, layer) in self.layers.iter().enumerate() {
            let vecs_ok = layer.ln1_w.len() == c
                && layer.ln1_b.len() == c
                && layer.x_r.len() == c
                && layer.x_w.len() == c
                && layer.x_k.len() == c
                && layer.x_v.len() == c
                && layer.x_a.len() == c
                && layer.x_g.len() == c
                && layer.w0.len() == c
                && layer.a0.len() == c
                && layer.k_k.len() == c
                && layer.k_a.len() == c
                && layer.r_k.len() == c
                && layer.ln_x_w.len() == c
                && layer.ln_x_b.len() == c
                && layer.ln2_w.len() == c
                && layer.ln2_b.len() == c
                && layer.ffn_x_k.len() == c;
            if !vecs_ok {
                return Err(NeuralCodecError::InvalidModel(format!(
                    "layer {l_idx} 1D vector length mismatch (expected {c})"
                )));
            }
            let mats_ok = layer.w1.rows() == self.config.decay_lora
                && layer.w1.cols() == c
                && layer.w2.rows() == c
                && layer.w2.cols() == self.config.decay_lora
                && layer.a1.rows() == self.config.iclr_lora
                && layer.a1.cols() == c
                && layer.a2.rows() == c
                && layer.a2.cols() == self.config.iclr_lora
                && layer.g1.rows() == self.config.gate_lora
                && layer.g1.cols() == c
                && layer.g2.rows() == c
                && layer.g2.cols() == self.config.gate_lora
                && layer.receptance.rows() == c
                && layer.receptance.cols() == c
                && layer.key.rows() == c
                && layer.key.cols() == c
                && layer.value.rows() == c
                && layer.value.cols() == c
                && layer.output.rows() == c
                && layer.output.cols() == c
                && layer.ffn_key.rows() == f
                && layer.ffn_key.cols() == c
                && layer.ffn_value.rows() == c
                && layer.ffn_value.cols() == f;
            if !mats_ok {
                return Err(NeuralCodecError::InvalidModel(format!(
                    "layer {l_idx} matrix shape mismatch"
                )));
            }
            if l_idx == 0 {
                if layer.value_residual.is_some() {
                    return Err(NeuralCodecError::InvalidModel(
                        "layer 0 must not carry value_residual".into(),
                    ));
                }
            } else {
                let Some(ref vr) = layer.value_residual else {
                    return Err(NeuralCodecError::InvalidModel(format!(
                        "layer {l_idx} missing value_residual"
                    )));
                };
                if vr.v0.len() != c
                    || vr.v1.rows() != self.config.val_lora
                    || vr.v1.cols() != c
                    || vr.v2.rows() != c
                    || vr.v2.cols() != self.config.val_lora
                {
                    return Err(NeuralCodecError::InvalidModel(format!(
                        "layer {l_idx} value_residual shape mismatch"
                    )));
                }
            }
        }
        if self.ln_out_w.len() != c || self.ln_out_b.len() != c {
            return Err(NeuralCodecError::InvalidModel(
                "ln_out shape mismatch".into(),
            ));
        }
        if self.head_w.rows() != v || self.head_w.cols() != c {
            return Err(NeuralCodecError::InvalidModel(
                "head_w shape mismatch".into(),
            ));
        }
        let has_bias_flag = (self.config.flags & RNLM2_FLAG_HAS_HEAD_BIAS) != 0;
        match (&self.head_b, has_bias_flag) {
            (Some(b), true) if b.len() == v => {}
            (None, false) => {}
            _ => {
                return Err(NeuralCodecError::InvalidModel(
                    "head_b presence/length mismatches RNLM2_FLAG_HAS_HEAD_BIAS".into(),
                ));
            }
        }
        Ok(())
    }

    /// Serializes this `Rwkv7Model` into the canonical little-endian `RNLM2` binary format.
    pub fn encode_bytes(&self) -> Result<Vec<u8>, NeuralCodecError> {
        self.validate_shapes()?;
        let vocab_zstd = self.tokenizer.encode_vocab_zstd(9)?;
        let vocab_len = u32::try_from(vocab_zstd.len()).map_err(|_| {
            NeuralCodecError::InvalidModel("compressed vocab exceeds u32::MAX".into())
        })?;

        let mut header = [0u8; RNLM_HEADER_LEN];
        header[0..4].copy_from_slice(RNLM_MAGIC);
        header[4..8].copy_from_slice(&RNLM_VERSION_2.to_le_bytes());
        header[8..12].copy_from_slice(&RNLM_ARCH_RWKV7_X070_V1.to_le_bytes());
        header[12..16].copy_from_slice(&(self.config.vocab_size as u32).to_le_bytes());
        header[16..20].copy_from_slice(&(self.config.n_layer as u32).to_le_bytes());
        header[20..24].copy_from_slice(&(self.config.n_embd as u32).to_le_bytes());
        header[24..28].copy_from_slice(&(self.config.n_head as u32).to_le_bytes());
        header[28..32].copy_from_slice(&(self.config.head_size as u32).to_le_bytes());
        header[32..36].copy_from_slice(&(self.config.d_ffn as u32).to_le_bytes());
        header[36..38].copy_from_slice(&(self.config.decay_lora as u16).to_le_bytes());
        header[38..40].copy_from_slice(&(self.config.iclr_lora as u16).to_le_bytes());
        header[40..42].copy_from_slice(&(self.config.val_lora as u16).to_le_bytes());
        header[42..44].copy_from_slice(&(self.config.gate_lora as u16).to_le_bytes());
        header[44] = self.config.quant_mode as u8;
        header[45] = self.config.adaptive_ctx_order;
        header[46..48].copy_from_slice(&self.config.adaptive_mix_q10.to_le_bytes());
        header[48..52].copy_from_slice(&self.config.flags.to_le_bytes());
        header[52..56].copy_from_slice(&vocab_len.to_le_bytes());
        header[56..64].copy_from_slice(&self.config.param_count().to_le_bytes());

        let mut out = Vec::with_capacity(RNLM_HEADER_LEN + vocab_zstd.len() + 65_536);
        out.extend_from_slice(&header);
        out.extend_from_slice(&vocab_zstd);

        self.emb_w.encode(&mut out);
        for (l_idx, layer) in self.layers.iter().enumerate() {
            encode_i32_slice(&layer.ln1_w, &mut out);
            encode_i32_slice(&layer.ln1_b, &mut out);
            encode_i32_slice(&layer.x_r, &mut out);
            encode_i32_slice(&layer.x_w, &mut out);
            encode_i32_slice(&layer.x_k, &mut out);
            encode_i32_slice(&layer.x_v, &mut out);
            encode_i32_slice(&layer.x_a, &mut out);
            encode_i32_slice(&layer.x_g, &mut out);
            encode_i32_slice(&layer.w0, &mut out);
            layer.w1.encode(&mut out);
            layer.w2.encode(&mut out);
            encode_i32_slice(&layer.a0, &mut out);
            layer.a1.encode(&mut out);
            layer.a2.encode(&mut out);
            if l_idx > 0 {
                let vr = layer.value_residual.as_ref().unwrap();
                encode_i32_slice(&vr.v0, &mut out);
                vr.v1.encode(&mut out);
                vr.v2.encode(&mut out);
            }
            layer.g1.encode(&mut out);
            layer.g2.encode(&mut out);
            encode_i32_slice(&layer.k_k, &mut out);
            encode_i32_slice(&layer.k_a, &mut out);
            encode_i32_slice(&layer.r_k, &mut out);
            layer.receptance.encode(&mut out);
            layer.key.encode(&mut out);
            layer.value.encode(&mut out);
            layer.output.encode(&mut out);
            encode_i32_slice(&layer.ln_x_w, &mut out);
            encode_i32_slice(&layer.ln_x_b, &mut out);
            encode_i32_slice(&layer.ln2_w, &mut out);
            encode_i32_slice(&layer.ln2_b, &mut out);
            encode_i32_slice(&layer.ffn_x_k, &mut out);
            layer.ffn_key.encode(&mut out);
            layer.ffn_value.encode(&mut out);
        }
        encode_i32_slice(&self.ln_out_w, &mut out);
        encode_i32_slice(&self.ln_out_b, &mut out);
        self.head_w.encode(&mut out);
        if let Some(ref hb) = self.head_b {
            encode_i32_slice(hb, &mut out);
        }
        Ok(out)
    }

    /// Parses and validates an `RNLM2` binary buffer.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NeuralCodecError> {
        if bytes.len() < RNLM_HEADER_LEN {
            return Err(NeuralCodecError::InvalidModel(format!(
                ".rnlm RNLM2 buffer too small ({} < {RNLM_HEADER_LEN})",
                bytes.len()
            )));
        }
        if &bytes[0..4] != RNLM_MAGIC {
            return Err(NeuralCodecError::InvalidModel("missing RNLM magic".into()));
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if version != RNLM_VERSION_2 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "expected RNLM version {RNLM_VERSION_2}, got {version}"
            )));
        }
        let arch = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if arch != RNLM_ARCH_RWKV7_X070_V1 {
            return Err(NeuralCodecError::InvalidModel(format!(
                "unsupported RNLM2 architecture id {arch}"
            )));
        }
        let config = Rwkv7Config {
            vocab_size: u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize,
            n_layer: u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize,
            n_embd: u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize,
            n_head: u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize,
            head_size: u32::from_le_bytes(bytes[28..32].try_into().unwrap()) as usize,
            d_ffn: u32::from_le_bytes(bytes[32..36].try_into().unwrap()) as usize,
            decay_lora: u16::from_le_bytes(bytes[36..38].try_into().unwrap()) as usize,
            iclr_lora: u16::from_le_bytes(bytes[38..40].try_into().unwrap()) as usize,
            val_lora: u16::from_le_bytes(bytes[40..42].try_into().unwrap()) as usize,
            gate_lora: u16::from_le_bytes(bytes[42..44].try_into().unwrap()) as usize,
            quant_mode: Rwkv7QuantMode::from_u8(bytes[44])?,
            adaptive_ctx_order: bytes[45],
            adaptive_mix_q10: u16::from_le_bytes(bytes[46..48].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[48..52].try_into().unwrap()),
        };
        config.validate()?;
        let vocab_compressed_len = u32::from_le_bytes(bytes[52..56].try_into().unwrap()) as usize;

        let mut cursor = RNLM_HEADER_LEN;
        if cursor + vocab_compressed_len > bytes.len() {
            return Err(NeuralCodecError::InvalidModel(
                "truncated RNLM2 embedded vocab section".into(),
            ));
        }
        let tokenizer = RwkvWorldTokenizer::decode_vocab_zstd(
            &bytes[cursor..cursor + vocab_compressed_len],
            config.vocab_size,
        )?;
        cursor += vocab_compressed_len;

        let v = config.vocab_size;
        let c = config.n_embd;
        let f = config.d_ffn;
        let emb_w = Rwkv7Matrix::decode(bytes, &mut cursor, v, c)?;

        let mut layers = Vec::with_capacity(config.n_layer);
        for l_idx in 0..config.n_layer {
            let ln1_w = decode_i32_vec(bytes, &mut cursor, c)?;
            let ln1_b = decode_i32_vec(bytes, &mut cursor, c)?;
            let x_r = decode_i32_vec(bytes, &mut cursor, c)?;
            let x_w = decode_i32_vec(bytes, &mut cursor, c)?;
            let x_k = decode_i32_vec(bytes, &mut cursor, c)?;
            let x_v = decode_i32_vec(bytes, &mut cursor, c)?;
            let x_a = decode_i32_vec(bytes, &mut cursor, c)?;
            let x_g = decode_i32_vec(bytes, &mut cursor, c)?;
            let w0 = decode_i32_vec(bytes, &mut cursor, c)?;
            let w1 = Rwkv7Matrix::decode(bytes, &mut cursor, config.decay_lora, c)?;
            let w2 = Rwkv7Matrix::decode(bytes, &mut cursor, c, config.decay_lora)?;
            let a0 = decode_i32_vec(bytes, &mut cursor, c)?;
            let a1 = Rwkv7Matrix::decode(bytes, &mut cursor, config.iclr_lora, c)?;
            let a2 = Rwkv7Matrix::decode(bytes, &mut cursor, c, config.iclr_lora)?;
            let value_residual = if l_idx > 0 {
                let v0 = decode_i32_vec(bytes, &mut cursor, c)?;
                let v1 = Rwkv7Matrix::decode(bytes, &mut cursor, config.val_lora, c)?;
                let v2 = Rwkv7Matrix::decode(bytes, &mut cursor, c, config.val_lora)?;
                Some(Rwkv7ValueResidual { v0, v1, v2 })
            } else {
                None
            };
            let g1 = Rwkv7Matrix::decode(bytes, &mut cursor, config.gate_lora, c)?;
            let g2 = Rwkv7Matrix::decode(bytes, &mut cursor, c, config.gate_lora)?;
            let k_k = decode_i32_vec(bytes, &mut cursor, c)?;
            let k_a = decode_i32_vec(bytes, &mut cursor, c)?;
            let r_k = decode_i32_vec(bytes, &mut cursor, c)?;
            let receptance = Rwkv7Matrix::decode(bytes, &mut cursor, c, c)?;
            let key = Rwkv7Matrix::decode(bytes, &mut cursor, c, c)?;
            let value = Rwkv7Matrix::decode(bytes, &mut cursor, c, c)?;
            let output = Rwkv7Matrix::decode(bytes, &mut cursor, c, c)?;
            let ln_x_w = decode_i32_vec(bytes, &mut cursor, c)?;
            let ln_x_b = decode_i32_vec(bytes, &mut cursor, c)?;
            let ln2_w = decode_i32_vec(bytes, &mut cursor, c)?;
            let ln2_b = decode_i32_vec(bytes, &mut cursor, c)?;
            let ffn_x_k = decode_i32_vec(bytes, &mut cursor, c)?;
            let ffn_key = Rwkv7Matrix::decode(bytes, &mut cursor, f, c)?;
            let ffn_value = Rwkv7Matrix::decode(bytes, &mut cursor, c, f)?;
            layers.push(Rwkv7Layer {
                ln1_w,
                ln1_b,
                x_r,
                x_w,
                x_k,
                x_v,
                x_a,
                x_g,
                w0,
                w1,
                w2,
                a0,
                a1,
                a2,
                value_residual,
                g1,
                g2,
                k_k,
                k_a,
                r_k,
                receptance,
                key,
                value,
                output,
                ln_x_w,
                ln_x_b,
                ln2_w,
                ln2_b,
                ffn_x_k,
                ffn_key,
                ffn_value,
            });
        }
        let ln_out_w = decode_i32_vec(bytes, &mut cursor, c)?;
        let ln_out_b = decode_i32_vec(bytes, &mut cursor, c)?;
        let head_w = Rwkv7Matrix::decode(bytes, &mut cursor, v, c)?;
        let head_b = if (config.flags & RNLM2_FLAG_HAS_HEAD_BIAS) != 0 {
            Some(decode_i32_vec(bytes, &mut cursor, v)?)
        } else {
            None
        };
        if cursor != bytes.len() {
            return Err(NeuralCodecError::InvalidModel(format!(
                "trailing {} unexpected bytes in RNLM2 file",
                bytes.len() - cursor
            )));
        }

        let model = Self {
            config,
            tokenizer,
            emb_w,
            layers,
            ln_out_w,
            ln_out_b,
            head_w,
            head_b,
        };
        model.validate_shapes()?;
        Ok(model)
    }

    /// Deterministic small synthetic `RWKV-7 x070` model (`n_layer=2, n_embd=64, n_head=2, head_size=32, d_ffn=128`)
    /// with realistic weight magnitudes for fast CI unit/E2E tests (runs in milliseconds without HF downloads).
    pub fn synthetic_for_test(
        quant_mode: Rwkv7QuantMode,
        adaptive_mix_q10: u16,
        seed: u64,
    ) -> Result<Self, NeuralCodecError> {
        Self::synthetic_for_test_sized(quant_mode, 2, 64, 2, 128, adaptive_mix_q10, seed)
    }

    /// Parameterized deterministic synthetic `RWKV-7 x070` model builder for fast unit & E2E tests.
    pub fn synthetic_for_test_sized(
        quant_mode: Rwkv7QuantMode,
        n_layer: usize,
        n_embd: usize,
        n_head: usize,
        d_ffn: usize,
        adaptive_mix_q10: u16,
        seed: u64,
    ) -> Result<Self, NeuralCodecError> {
        let extras: &[&[u8]] = &[
            b"the ",
            b"The ",
            b"and ",
            b"of ",
            b"in ",
            b"to ",
            b"ing",
            b"tion",
            b"observatory",
            b"archival",
            b"[lang=",
            b"][year=",
            b"][is_stem=",
            b"][domain=",
            b"][author=",
            b"][title=",
            "日本語".as_bytes(),
            "Привет".as_bytes(),
            "العربية".as_bytes(),
        ];
        let tokenizer = RwkvWorldTokenizer::byte_level_with_extras(extras)?;
        let v = tokenizer.vocab_size();
        let c = n_embd;
        let head_size = c / n_head;
        let decay_lora = (c / 4).max(8);
        let iclr_lora = (c / 4).max(8);
        let val_lora = (c / 8).max(4);
        let gate_lora = (c / 4).max(8);

        let large_dtype = match quant_mode {
            Rwkv7QuantMode::Q8 => MatrixDtype::Int8Row,
            Rwkv7QuantMode::Q4Mixed | Rwkv7QuantMode::Q4All => MatrixDtype::Int4Group64,
        };
        let small_dtype = match quant_mode {
            Rwkv7QuantMode::Q8 | Rwkv7QuantMode::Q4Mixed => MatrixDtype::Int8Row,
            Rwkv7QuantMode::Q4All => MatrixDtype::Int4Group64,
        };

        struct SynthRng(u64);
        impl SynthRng {
            fn next_f32(&mut self, scale: f32) -> f32 {
                self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^= z >> 31;
                let u = ((z >> 40) as f32) / ((1u32 << 24) as f32);
                (u * 2.0 - 1.0) * scale
            }
            fn mk_mat(
                &mut self,
                dtype: MatrixDtype,
                rows: usize,
                cols: usize,
                scale: f32,
            ) -> Rwkv7Matrix {
                let data: Vec<f32> = (0..rows * cols).map(|_| self.next_f32(scale)).collect();
                Rwkv7Matrix::quantize_from_f32(dtype, rows, cols, &data)
            }
            fn mk_vec_q12(&mut self, len: usize, base: f32, spread: f32) -> Vec<i32> {
                (0..len)
                    .map(|_| ((base + self.next_f32(spread)) * (Q12_SCALE as f32)).round() as i32)
                    .collect()
            }
        }
        let mut rng = SynthRng(seed ^ 0x5257_4b56_375f_5431);

        let emb_w = rng.mk_mat(small_dtype, v, c, 0.45);
        let mut layers = Vec::with_capacity(n_layer);
        for l_idx in 0..n_layer {
            let value_residual = if l_idx > 0 {
                Some(Rwkv7ValueResidual {
                    v0: rng.mk_vec_q12(c, -0.5, 0.3),
                    v1: rng.mk_mat(small_dtype, val_lora, c, 0.15),
                    v2: rng.mk_mat(small_dtype, c, val_lora, 0.15),
                })
            } else {
                None
            };
            layers.push(Rwkv7Layer {
                ln1_w: rng.mk_vec_q12(c, 1.0, 0.1),
                ln1_b: rng.mk_vec_q12(c, 0.0, 0.05),
                x_r: rng.mk_vec_q12(c, 0.4, 0.2),
                x_w: rng.mk_vec_q12(c, 0.5, 0.2),
                x_k: rng.mk_vec_q12(c, 0.4, 0.2),
                x_v: rng.mk_vec_q12(c, 0.3, 0.2),
                x_a: rng.mk_vec_q12(c, 0.5, 0.2),
                x_g: rng.mk_vec_q12(c, 0.4, 0.2),
                w0: rng.mk_vec_q12(c, -1.5, 1.0),
                w1: rng.mk_mat(small_dtype, decay_lora, c, 0.15),
                w2: rng.mk_mat(small_dtype, c, decay_lora, 0.15),
                a0: rng.mk_vec_q12(c, -0.2, 0.5),
                a1: rng.mk_mat(small_dtype, iclr_lora, c, 0.15),
                a2: rng.mk_mat(small_dtype, c, iclr_lora, 0.15),
                value_residual,
                g1: rng.mk_mat(small_dtype, gate_lora, c, 0.15),
                g2: rng.mk_mat(small_dtype, c, gate_lora, 0.15),
                k_k: rng.mk_vec_q12(c, 0.8, 0.2),
                k_a: rng.mk_vec_q12(c, 1.0, 0.15),
                r_k: rng.mk_vec_q12(c, 0.05, 0.1),
                receptance: rng.mk_mat(large_dtype, c, c, 0.12),
                key: rng.mk_mat(large_dtype, c, c, 0.12),
                value: rng.mk_mat(large_dtype, c, c, 0.12),
                output: rng.mk_mat(large_dtype, c, c, 0.08),
                ln_x_w: rng.mk_vec_q12(c, 1.0, 0.1),
                ln_x_b: rng.mk_vec_q12(c, 0.0, 0.05),
                ln2_w: rng.mk_vec_q12(c, 1.0, 0.1),
                ln2_b: rng.mk_vec_q12(c, 0.0, 0.05),
                ffn_x_k: rng.mk_vec_q12(c, 0.5, 0.2),
                ffn_key: rng.mk_mat(large_dtype, d_ffn, c, 0.12),
                ffn_value: rng.mk_mat(large_dtype, c, d_ffn, 0.08),
            });
        }

        let ln_out_w = rng.mk_vec_q12(c, 1.0, 0.1);
        let ln_out_b = rng.mk_vec_q12(c, 0.0, 0.05);
        let head_w = rng.mk_mat(large_dtype, v, c, 0.18);
        let config = Rwkv7Config {
            vocab_size: v,
            n_layer,
            n_embd: c,
            n_head,
            head_size,
            d_ffn,
            decay_lora,
            iclr_lora,
            val_lora,
            gate_lora,
            quant_mode,
            adaptive_ctx_order: if adaptive_mix_q10 > 0 { 4 } else { 0 },
            adaptive_mix_q10,
            flags: 0,
        };
        let model = Self {
            config,
            tokenizer,
            emb_w,
            layers,
            ln_out_w,
            ln_out_b,
            head_w,
            head_b: None,
        };
        model.validate_shapes()?;
        Ok(model)
    }
}

// ============================================================================
// Chunk-Local Deterministic Token Cache Mixer (Order 1..=4, Reset Per Chunk)
// ============================================================================

const TOKEN_CTX_BUCKETS: usize = 16_384;
const TOKEN_CTX_MASK: usize = TOKEN_CTX_BUCKETS - 1;

#[derive(Debug, Clone, Copy, Default)]
struct TokenCtxBucket {
    tokens: [u16; 4],
    counts: [u8; 4],
}

impl TokenCtxBucket {
    #[inline]
    fn observe(&mut self, tok: u16) {
        let mut empty_slot: Option<usize> = None;
        let mut min_slot = 0usize;
        let mut min_count = u8::MAX;
        for i in 0..4 {
            let c = self.counts[i];
            if c > 0 && self.tokens[i] == tok {
                if c < 250 {
                    self.counts[i] = c + 1;
                } else {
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
        self.tokens[target] = tok;
        self.counts[target] = 1;
    }

    #[inline]
    fn accumulate_logits(&self, weight_q12: i32, mix_q10: u16, out_logits_q12: &mut [i32]) {
        let mut total: u32 = 0;
        for &c in &self.counts {
            total += c as u32;
        }
        if total == 0 {
            return;
        }
        let denom = (total + 1) as i64;
        let mix = mix_q10 as i64;
        for i in 0..4 {
            let c = self.counts[i] as u32;
            if c > 0 {
                let s = self.tokens[i] as usize;
                if s < out_logits_q12.len() {
                    let base_boost = ((weight_q12 as i64) * (c as i64)) / denom;
                    let delta = ((base_boost * mix) >> 10) as i32;
                    out_logits_q12[s] = out_logits_q12[s]
                        .saturating_add(delta)
                        .clamp(-ACT_CLAMP_Q12, ACT_CLAMP_Q12);
                }
            }
        }
    }
}

/// Deterministic chunk-local token N-gram hash table (order 1..=4, zero randomized hashing).
/// Strictly reset at every independent `RNS2` chunk boundary.
#[derive(Debug, Clone)]
pub struct TokenCacheAdapter {
    max_order: usize,
    history: Vec<u16>,
    tables: Vec<Vec<TokenCtxBucket>>,
}

impl TokenCacheAdapter {
    pub fn new(max_order: u8) -> Self {
        let orders = (max_order as usize).min(4);
        let tables = (0..orders)
            .map(|_| vec![TokenCtxBucket::default(); TOKEN_CTX_BUCKETS])
            .collect();
        Self {
            max_order: orders,
            history: if orders > 0 {
                Vec::with_capacity(8_192)
            } else {
                Vec::new()
            },
            tables,
        }
    }

    pub fn reset(&mut self) {
        self.history.clear();
        for tbl in &mut self.tables {
            tbl.fill(TokenCtxBucket::default());
        }
    }

    #[inline]
    fn context_hash(&self, order: usize) -> usize {
        let len = self.history.len();
        let mut h: u32 = 2_166_136_261u32 ^ ((order as u32).wrapping_mul(16_777_619));
        for &tok in &self.history[len - order..len] {
            let [lo, hi] = tok.to_le_bytes();
            h ^= lo as u32;
            h = h.wrapping_mul(16_777_619);
            h ^= hi as u32;
            h = h.wrapping_mul(16_777_619);
        }
        (h as usize) & TOKEN_CTX_MASK
    }

    /// Applies deterministic Q12 token-cache boosts onto `logits_q12`.
    pub fn apply_to_logits(&self, mix_q10: u16, logits_q12: &mut [i32]) {
        if self.max_order == 0 || mix_q10 == 0 || self.history.is_empty() {
            return;
        }
        const ORDER_WEIGHTS_Q12: [i32; 4] = [2_400, 4_800, 7_600, 10_400];
        let avail = self.history.len().min(self.max_order);
        for order in 1..=avail {
            let b = self.context_hash(order);
            self.tables[order - 1][b].accumulate_logits(
                ORDER_WEIGHTS_Q12[order - 1],
                mix_q10,
                logits_q12,
            );
        }
    }

    /// Records an observed non-BOS token into the chunk-local N-gram tables.
    pub fn observe(&mut self, tok: u16) {
        if self.max_order == 0 || tok == RWKV7_BOS_TOKEN {
            return;
        }
        let avail = self.history.len().min(self.max_order);
        for order in 1..=avail {
            let b = self.context_hash(order);
            self.tables[order - 1][b].observe(tok);
        }
        self.history.push(tok);
    }
}

// ============================================================================
// Shared Bit-Exact Per-Lane RWKV-7 Core Operations (Single & Batched)
// ============================================================================

/// Persistent recurrent state for ONE stream/chunk of `Rwkv7Model`.
#[derive(Debug, Clone)]
pub struct Rwkv7CoreState {
    pub prev_att_x: Vec<Vec<i32>>,
    pub prev_ffn_x: Vec<Vec<i32>>,
    /// Per-layer recurrent delta-rule matrix state `att_kv[l]` of length `n_head * head_size * head_size` in Q15.
    pub att_kv: Vec<Vec<i32>>,
    pub logits_q12: Vec<i32>,
    pub cache: TokenCacheAdapter,
}

impl Rwkv7CoreState {
    pub fn new(cfg: &Rwkv7Config) -> Self {
        let c = cfg.n_embd;
        let l = cfg.n_layer;
        let kv_len = cfg.n_head * cfg.head_size * cfg.head_size;
        Self {
            prev_att_x: vec![vec![0i32; c]; l],
            prev_ffn_x: vec![vec![0i32; c]; l],
            att_kv: vec![vec![0i32; kv_len]; l],
            logits_q12: vec![0i32; cfg.vocab_size],
            cache: TokenCacheAdapter::new(if cfg.adaptive_mix_q10 > 0 {
                cfg.adaptive_ctx_order
            } else {
                0
            }),
        }
    }

    pub fn reset(&mut self) {
        for v in &mut self.prev_att_x {
            v.fill(0);
        }
        for v in &mut self.prev_ffn_x {
            v.fill(0);
        }
        for v in &mut self.att_kv {
            v.fill(0);
        }
        self.logits_q12.fill(0);
        self.cache.reset();
    }

    /// Computes combined Q12 logits (`model_logits + chunk_local_cache`) into `out_logits`.
    pub fn combined_logits_into(&self, model: &Rwkv7Model, out_logits: &mut [i32]) {
        out_logits.copy_from_slice(&self.logits_q12);
        if model.config.adaptive_mix_q10 > 0 {
            self.cache
                .apply_to_logits(model.config.adaptive_mix_q10, out_logits);
        }
    }

    /// Produces the exact 24-bit rANS CDF (`len == vocab_size + 1`) into `cdf_buf`.
    pub fn predict_cdf_24bit_into(
        &self,
        model: &Rwkv7Model,
        scratch_logits: &mut [i32],
        cdf_buf: &mut [u32],
    ) {
        if model.config.adaptive_mix_q10 > 0 {
            self.combined_logits_into(model, scratch_logits);
            logits_to_cdf_24bit_into(scratch_logits, cdf_buf);
        } else {
            logits_to_cdf_24bit_into(&self.logits_q12, cdf_buf);
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn compute_att_token_shifts(
    xx: &[i32],
    prev_att_x: &mut [i32],
    layer: &Rwkv7Layer,
    xr: &mut [i32],
    xw: &mut [i32],
    xk: &mut [i32],
    xv: &mut [i32],
    xa: &mut [i32],
    xg: &mut [i32],
) {
    let c = xx.len();
    for i in 0..c {
        let cur = xx[i] as i64;
        let dx = (prev_att_x[i] as i64) - cur;
        prev_att_x[i] = xx[i];
        xr[i] = (cur + ((dx * (layer.x_r[i] as i64) + 2_048) >> 12))
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        xw[i] = (cur + ((dx * (layer.x_w[i] as i64) + 2_048) >> 12))
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        xk[i] = (cur + ((dx * (layer.x_k[i] as i64) + 2_048) >> 12))
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        xv[i] = (cur + ((dx * (layer.x_v[i] as i64) + 2_048) >> 12))
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        xa[i] = (cur + ((dx * (layer.x_a[i] as i64) + 2_048) >> 12))
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        xg[i] = (cur + ((dx * (layer.x_g[i] as i64) + 2_048) >> 12))
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
    }
}

/// Executes the exact $O(N^2)$ left-associated RWKV-7 delta-rule WKV step, GroupNorm, `r_k` bonus,
/// and `g` output gating for ONE lane. Shared identically by both `Rwkv7State` and `Rwkv7BatchState`.
#[allow(clippy::too_many_arguments)]
fn wkv7_delta_step_and_gate(
    cfg: &Rwkv7Config,
    layer: &Rwkv7Layer,
    r: &[i32],
    k: &mut [i32],
    v: &[i32],
    w_q15: &[i32],
    a_q15: &[i32],
    g: &[i32],
    att_kv: &mut [i32],
    kk_raw: &mut [i32],
    kk_q15: &mut [i32],
    y_raw: &mut [i32],
    y_gated: &mut [i32],
) {
    let c = cfg.n_embd;
    let h_count = cfg.n_head;
    let n = cfg.head_size;

    // 1. Key normalization `kk = l2_norm_per_head(k * k_k)` (Q15) and ICLR scaling `k = k * (1 + (a - 1) * k_a)` (Q12)
    for i in 0..c {
        kk_raw[i] = (((k[i] as i64) * (layer.k_k[i] as i64) + 2_048) >> 12)
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
    }
    l2_norm_per_head_q15(kk_raw, h_count, n, kk_q15);
    for i in 0..c {
        let a_minus_1_q15 = (a_q15[i] - Q15_SCALE) as i64;
        let delta_q12 = (a_minus_1_q15 * (layer.k_a[i] as i64) + 16_384) >> 15;
        let scale_q12 = (Q12_SCALE as i64) + delta_q12;
        k[i] = (((k[i] as i64) * scale_q12 + 2_048) >> 12)
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
    }

    // 2. O(N^2) left-associated delta-rule state update & readout per head
    let mut kk_a = [0i32; 128]; // head_size <= 128 in all practical RWKV-7 configs (64 in 0.1B)
    let mut kk_a_heap: Vec<i32>;
    let kk_a_buf: &mut [i32] = if n <= 128 {
        &mut kk_a[..n]
    } else {
        kk_a_heap = vec![0i32; n];
        &mut kk_a_heap
    };

    for h in 0..h_count {
        let off = h * n;
        let kv_off = h * n * n;
        let state = &mut att_kv[kv_off..kv_off + n * n];
        let r_h = &r[off..off + n];
        let k_h = &k[off..off + n];
        let v_h = &v[off..off + n];
        let w_h = &w_q15[off..off + n];
        let a_h = &a_q15[off..off + n];
        let kk_h = &kk_q15[off..off + n];
        let y_h = &mut y_raw[off..off + n];

        for j in 0..n {
            kk_a_buf[j] = (((kk_h[j] as i64) * (a_h[j] as i64) + 16_384) >> 15) as i32;
        }

        for i in 0..n {
            let row = &mut state[i * n..(i + 1) * n];
            // Step A: `sa[i] = sum_j state[i, j] * kk[j]` (Q30 -> Q15)
            let mut sa_q30: i64 = 0;
            for j in 0..n {
                sa_q30 += (row[j] as i64) * (kk_h[j] as i64);
            }
            let sa_i = (sa_q30 + 16_384) >> 15;

            // Step B + C fused per row: update `state[i, j]` and accumulate readout `y[i] = sum_j state[i, j] * r[j]`!
            let v_i = v_h[i] as i64;
            let mut y_q27: i64 = 0;
            for j in 0..n {
                let next_q30 = (row[j] as i64) * (w_h[j] as i64)
                    - sa_i * (kk_a_buf[j] as i64)
                    + ((v_i * (k_h[j] as i64)) << 6);
                let next_s = ((next_q30 + 16_384) >> 15)
                    .clamp(-STATE_CLAMP_Q15 as i64, STATE_CLAMP_Q15 as i64)
                    as i32;
                row[j] = next_s;
                y_q27 += (next_s as i64) * (r_h[j] as i64);
            }
            y_h[i] = ((y_q27 + 16_384) >> 15)
                .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        }
    }

    // 3. GroupNorm(H, eps=64e-5) + per-head `((r * k * r_k).sum(-1) * v)` bonus + `g` gate
    group_norm_q12(y_raw, h_count, &layer.ln_x_w, &layer.ln_x_b, EPS_GN_Q24, y_gated);
    for h in 0..h_count {
        let off = h * n;
        let mut dot_q24: i64 = 0;
        for j in 0..n {
            let rk_q12 = ((r[off + j] as i64) * (k[off + j] as i64) + 2_048) >> 12;
            dot_q24 += rk_q12 * (layer.r_k[off + j] as i64);
        }
        let dot_q12 = ((dot_q24 + 2_048) >> 12)
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64);
        for j in 0..n {
            let idx = off + j;
            let bonus = (dot_q12 * (v[idx] as i64) + 2_048) >> 12;
            let with_bonus = ((y_gated[idx] as i64) + bonus)
                .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64);
            y_gated[idx] = ((with_bonus * (g[idx] as i64) + 2_048) >> 12)
                .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
        }
    }
}

#[inline]
fn compute_ffn_token_shift(xx: &[i32], prev_ffn_x: &mut [i32], ffn_x_k: &[i32], xk: &mut [i32]) {
    let c = xx.len();
    for i in 0..c {
        let cur = xx[i] as i64;
        let dx = (prev_ffn_x[i] as i64) - cur;
        prev_ffn_x[i] = xx[i];
        xk[i] = (cur + ((dx * (ffn_x_k[i] as i64) + 2_048) >> 12))
            .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64) as i32;
    }
}

#[inline]
fn apply_squared_relu_q12(buf: &mut [i32]) {
    for v in buf.iter_mut() {
        if *v > 0 {
            let c = (*v).min(46_340) as i64;
            *v = (((c * c) + 2_048) >> 12).min(ACT_CLAMP_Q12 as i64) as i32;
        } else {
            *v = 0;
        }
    }
}

// ============================================================================
// Single-Stream State (`Rwkv7State`)
// ============================================================================

/// Single-stream recurrent inference state for [`Rwkv7Model`] (`batch = 1`, zero heap allocation per token).
pub struct Rwkv7State {
    pub core: Rwkv7CoreState,
    x: Vec<i32>,
    v_first: Vec<i32>,
    xx: Vec<i32>,
    xr: Vec<i32>,
    xw: Vec<i32>,
    xk: Vec<i32>,
    xv: Vec<i32>,
    xa: Vec<i32>,
    xg: Vec<i32>,
    r: Vec<i32>,
    k: Vec<i32>,
    v: Vec<i32>,
    w_mid: Vec<i32>,
    w_z: Vec<i32>,
    a_mid: Vec<i32>,
    a_z: Vec<i32>,
    v_mid: Vec<i32>,
    v_z: Vec<i32>,
    g_mid: Vec<i32>,
    g: Vec<i32>,
    kk_raw: Vec<i32>,
    kk_q15: Vec<i32>,
    y_raw: Vec<i32>,
    y_gated: Vec<i32>,
    o: Vec<i32>,
    ffn_k: Vec<i32>,
    scratch_logits: Vec<i32>,
}

impl Rwkv7State {
    pub fn new(cfg: &Rwkv7Config) -> Self {
        let c = cfg.n_embd;
        Self {
            core: Rwkv7CoreState::new(cfg),
            x: vec![0; c],
            v_first: vec![0; c],
            xx: vec![0; c],
            xr: vec![0; c],
            xw: vec![0; c],
            xk: vec![0; c],
            xv: vec![0; c],
            xa: vec![0; c],
            xg: vec![0; c],
            r: vec![0; c],
            k: vec![0; c],
            v: vec![0; c],
            w_mid: vec![0; cfg.decay_lora],
            w_z: vec![0; c],
            a_mid: vec![0; cfg.iclr_lora],
            a_z: vec![0; c],
            v_mid: vec![0; cfg.val_lora.max(1)],
            v_z: vec![0; c],
            g_mid: vec![0; cfg.gate_lora],
            g: vec![0; c],
            kk_raw: vec![0; c],
            kk_q15: vec![0; c],
            y_raw: vec![0; c],
            y_gated: vec![0; c],
            o: vec![0; c],
            ffn_k: vec![0; cfg.d_ffn],
            scratch_logits: vec![0; cfg.vocab_size],
        }
    }

    pub fn reset(&mut self) {
        self.core.reset();
    }

    /// Resets state, steps BOS (`0`), then steps every conditioning `prompt_tokens` entry.
    pub fn feed_prefix(&mut self, model: &Rwkv7Model, prompt_tokens: &[u16]) {
        self.reset();
        self.step_token(model, RWKV7_BOS_TOKEN);
        for &tok in prompt_tokens {
            self.step_token(model, tok);
        }
    }

    /// Returns the raw model Q12 logits produced by the latest [`Self::step_token`] call.
    #[inline]
    pub fn raw_logits_q12(&self) -> &[i32] {
        &self.core.logits_q12
    }

    /// Computes combined Q12 logits (`model + optional chunk-local cache`) and returns the 24-bit CDF.
    pub fn predict_cdf_24bit(&mut self, model: &Rwkv7Model) -> Vec<u32> {
        if model.config.adaptive_mix_q10 > 0 {
            self.core
                .combined_logits_into(model, &mut self.scratch_logits);
            logits_to_cdf_24bit(&self.scratch_logits)
        } else {
            logits_to_cdf_24bit(&self.core.logits_q12)
        }
    }

    /// Zero-allocation variant writing the 24-bit CDF into `cdf_buf` (`len == vocab_size + 1`).
    pub fn predict_cdf_24bit_into(&mut self, model: &Rwkv7Model, cdf_buf: &mut [u32]) {
        self.core
            .predict_cdf_24bit_into(model, &mut self.scratch_logits, cdf_buf);
    }

    /// Advances the bit-exact integer `RWKV-7 x070` state by one token (strictly zero floating-point ops!).
    pub fn step_token(&mut self, model: &Rwkv7Model, token_id: u16) {
        let c = model.config.n_embd;
        model.emb_w.row_q12(token_id as usize, &mut self.x);

        for (l_idx, layer) in model.layers.iter().enumerate() {
            // 1. Time-Mixing (LayerNorm + 6 token shifts + projections + LoRAs + Delta-Rule WKV)
            layer_norm_q12(&self.x, &layer.ln1_w, &layer.ln1_b, EPS_LN_Q24, &mut self.xx);
            compute_att_token_shifts(
                &self.xx,
                &mut self.core.prev_att_x[l_idx],
                layer,
                &mut self.xr,
                &mut self.xw,
                &mut self.xk,
                &mut self.xv,
                &mut self.xa,
                &mut self.xg,
            );

            layer.receptance.matvec_q12(&self.xr, &mut self.r);
            layer.key.matvec_q12(&self.xk, &mut self.k);
            layer.value.matvec_q12(&self.xv, &mut self.v);

            // Decay LoRA: `w_q15 = int_rwkv7_decay_q15(w0 + w2 @ tanh(w1 @ xw))`
            layer.w1.matvec_q12(&self.xw, &mut self.w_mid);
            for val in &mut self.w_mid {
                *val = int_tanh_q12(*val);
            }
            layer.w2.matvec_q12(&self.w_mid, &mut self.w_z);
            for i in 0..c {
                let z = self.w_z[i].saturating_add(layer.w0[i]);
                self.w_z[i] = int_rwkv7_decay_q15(z);
            }

            // ICLR LoRA: `a_q15 = int_sigmoid_q15(a0 + a2 @ (a1 @ xa))`
            layer.a1.matvec_q12(&self.xa, &mut self.a_mid);
            layer.a2.matvec_q12(&self.a_mid, &mut self.a_z);
            for i in 0..c {
                let z = self.a_z[i].saturating_add(layer.a0[i]);
                self.a_z[i] = int_sigmoid_q15(z);
            }

            // Value Residual LoRA (layers > 0 mix `v` toward `v_first`)
            if l_idx == 0 {
                self.v_first.copy_from_slice(&self.v);
            } else if let Some(ref vr) = layer.value_residual {
                vr.v1.matvec_q12(&self.xv, &mut self.v_mid);
                vr.v2.matvec_q12(&self.v_mid, &mut self.v_z);
                for i in 0..c {
                    let gate_q15 = int_sigmoid_q15(self.v_z[i].saturating_add(vr.v0[i])) as i64;
                    let diff = (self.v_first[i] as i64) - (self.v[i] as i64);
                    self.v[i] = ((self.v[i] as i64) + ((diff * gate_q15 + 16_384) >> 15))
                        .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
                        as i32;
                }
            }

            // Output Gate LoRA: `g = g2 @ sigmoid_q12(g1 @ xg)`
            layer.g1.matvec_q12(&self.xg, &mut self.g_mid);
            for val in &mut self.g_mid {
                *val = (int_sigmoid_q15(*val) + 4) >> 3;
            }
            layer.g2.matvec_q12(&self.g_mid, &mut self.g);

            // O(N^2) Delta-Rule WKV + GroupNorm + r_k bonus + g gate
            wkv7_delta_step_and_gate(
                &model.config,
                layer,
                &self.r,
                &mut self.k,
                &self.v,
                &self.w_z,
                &self.a_z,
                &self.g,
                &mut self.core.att_kv[l_idx],
                &mut self.kk_raw,
                &mut self.kk_q15,
                &mut self.y_raw,
                &mut self.y_gated,
            );

            layer.output.matvec_q12(&self.y_gated, &mut self.o);
            for i in 0..c {
                self.x[i] = self.x[i]
                    .saturating_add(self.o[i])
                    .clamp(-ACT_CLAMP_Q12, ACT_CLAMP_Q12);
            }

            // 2. Channel-Mixing (LayerNorm + token shift + Squared-ReLU FFN)
            layer_norm_q12(&self.x, &layer.ln2_w, &layer.ln2_b, EPS_LN_Q24, &mut self.xx);
            compute_ffn_token_shift(
                &self.xx,
                &mut self.core.prev_ffn_x[l_idx],
                &layer.ffn_x_k,
                &mut self.xk,
            );
            layer.ffn_key.matvec_q12(&self.xk, &mut self.ffn_k);
            apply_squared_relu_q12(&mut self.ffn_k);
            layer.ffn_value.matvec_q12(&self.ffn_k, &mut self.o);
            for i in 0..c {
                self.x[i] = self.x[i]
                    .saturating_add(self.o[i])
                    .clamp(-ACT_CLAMP_Q12, ACT_CLAMP_Q12);
            }
        }

        // 3. Final LayerNorm + Head projection (+ optional bias)
        layer_norm_q12(
            &self.x,
            &model.ln_out_w,
            &model.ln_out_b,
            EPS_LN_Q24,
            &mut self.xx,
        );
        model.head_w.matvec_q12(&self.xx, &mut self.core.logits_q12);
        if let Some(ref hb) = model.head_b {
            for (l, &b) in self.core.logits_q12.iter_mut().zip(hb.iter()) {
                *l = l.saturating_add(b).clamp(-ACT_CLAMP_Q12, ACT_CLAMP_Q12);
            }
        }

        self.core.cache.observe(token_id);
    }
}

// ============================================================================
// Lockstep Batched State (`Rwkv7BatchState`) — Streams Weights ONCE per B Tokens
// ============================================================================

/// Lockstep batched recurrent state advancing `B` independent `RNS2` chunks simultaneously,
/// streaming every weight matrix from DRAM once per `B` tokens while remaining **100% bit-identical**
/// to independent `batch = 1` [`Rwkv7State`] execution!
pub struct Rwkv7BatchState {
    pub lanes: Vec<Rwkv7CoreState>,
    x: Vec<Vec<i32>>,
    v_first: Vec<Vec<i32>>,
    xx: Vec<Vec<i32>>,
    xr: Vec<Vec<i32>>,
    xw: Vec<Vec<i32>>,
    xk: Vec<Vec<i32>>,
    xv: Vec<Vec<i32>>,
    xa: Vec<Vec<i32>>,
    xg: Vec<Vec<i32>>,
    r: Vec<Vec<i32>>,
    k: Vec<Vec<i32>>,
    v: Vec<Vec<i32>>,
    w_mid: Vec<Vec<i32>>,
    w_z: Vec<Vec<i32>>,
    a_mid: Vec<Vec<i32>>,
    a_z: Vec<Vec<i32>>,
    v_mid: Vec<Vec<i32>>,
    v_z: Vec<Vec<i32>>,
    g_mid: Vec<Vec<i32>>,
    g: Vec<Vec<i32>>,
    kk_raw: Vec<i32>,
    kk_q15: Vec<i32>,
    y_raw: Vec<i32>,
    y_gated: Vec<Vec<i32>>,
    o: Vec<Vec<i32>>,
    ffn_k: Vec<Vec<i32>>,
    batch_logits: Vec<Vec<i32>>,
    scratch_logits: Vec<i32>,
}

impl Rwkv7BatchState {
    pub fn new(cfg: &Rwkv7Config, batch_size: usize) -> Self {
        let b = batch_size.max(1);
        let c = cfg.n_embd;
        Self {
            lanes: (0..b).map(|_| Rwkv7CoreState::new(cfg)).collect(),
            x: vec![vec![0; c]; b],
            v_first: vec![vec![0; c]; b],
            xx: vec![vec![0; c]; b],
            xr: vec![vec![0; c]; b],
            xw: vec![vec![0; c]; b],
            xk: vec![vec![0; c]; b],
            xv: vec![vec![0; c]; b],
            xa: vec![vec![0; c]; b],
            xg: vec![vec![0; c]; b],
            r: vec![vec![0; c]; b],
            k: vec![vec![0; c]; b],
            v: vec![vec![0; c]; b],
            w_mid: vec![vec![0; cfg.decay_lora]; b],
            w_z: vec![vec![0; c]; b],
            a_mid: vec![vec![0; cfg.iclr_lora]; b],
            a_z: vec![vec![0; c]; b],
            v_mid: vec![vec![0; cfg.val_lora.max(1)]; b],
            v_z: vec![vec![0; c]; b],
            g_mid: vec![vec![0; cfg.gate_lora]; b],
            g: vec![vec![0; c]; b],
            kk_raw: vec![0; c],
            kk_q15: vec![0; c],
            y_raw: vec![0; c],
            y_gated: vec![vec![0; c]; b],
            o: vec![vec![0; c]; b],
            ffn_k: vec![vec![0; cfg.d_ffn]; b],
            batch_logits: vec![vec![0; cfg.vocab_size]; b],
            scratch_logits: vec![0; cfg.vocab_size],
        }
    }

    pub fn reset_all(&mut self) {
        for lane in &mut self.lanes {
            lane.reset();
        }
    }

    /// Computes lane `lane_idx`'s exact 24-bit rANS CDF into `cdf_buf`.
    pub fn predict_cdf_24bit_into(
        &mut self,
        model: &Rwkv7Model,
        lane_idx: usize,
        cdf_buf: &mut [u32],
    ) {
        self.lanes[lane_idx].predict_cdf_24bit_into(model, &mut self.scratch_logits, cdf_buf);
    }

    /// Advances all active `(lane_idx, token_id)` pairs in lockstep, sharing weight reads across
    /// every active lane via [`Rwkv7Matrix::matmul_batch_q12`].
    pub fn step_active_lanes(&mut self, model: &Rwkv7Model, active: &[(usize, u16)]) {
        let count = active.len();
        if count == 0 {
            return;
        }
        debug_assert!(count <= self.lanes.len());
        let c = model.config.n_embd;

        // 0. Embedding row lookup for each active lane
        for (slot, &(_, tok)) in active.iter().enumerate() {
            model.emb_w.row_q12(tok as usize, &mut self.x[slot]);
        }

        for (l_idx, layer) in model.layers.iter().enumerate() {
            // 1. Per-lane LayerNorm + token shifts
            for (slot, &(lane_idx, _)) in active.iter().enumerate() {
                layer_norm_q12(
                    &self.x[slot],
                    &layer.ln1_w,
                    &layer.ln1_b,
                    EPS_LN_Q24,
                    &mut self.xx[slot],
                );
                compute_att_token_shifts(
                    &self.xx[slot],
                    &mut self.lanes[lane_idx].prev_att_x[l_idx],
                    layer,
                    &mut self.xr[slot],
                    &mut self.xw[slot],
                    &mut self.xk[slot],
                    &mut self.xv[slot],
                    &mut self.xa[slot],
                    &mut self.xg[slot],
                );
            }

            // 2. Lockstep batched projections R, K, V
            batched_matmul(&layer.receptance, &self.xr[..count], &mut self.r[..count]);
            batched_matmul(&layer.key, &self.xk[..count], &mut self.k[..count]);
            batched_matmul(&layer.value, &self.xv[..count], &mut self.v[..count]);

            // 3. Decay LoRA
            batched_matmul(&layer.w1, &self.xw[..count], &mut self.w_mid[..count]);
            for w_mid_slot in self.w_mid.iter_mut().take(count) {
                for val in w_mid_slot.iter_mut() {
                    *val = int_tanh_q12(*val);
                }
            }
            batched_matmul(&layer.w2, &self.w_mid[..count], &mut self.w_z[..count]);
            for w_z_slot in self.w_z.iter_mut().take(count) {
                for (w_val, &w0_val) in w_z_slot.iter_mut().zip(layer.w0.iter()) {
                    *w_val = int_rwkv7_decay_q15(w_val.saturating_add(w0_val));
                }
            }

            // 4. ICLR LoRA
            batched_matmul(&layer.a1, &self.xa[..count], &mut self.a_mid[..count]);
            batched_matmul(&layer.a2, &self.a_mid[..count], &mut self.a_z[..count]);
            for a_z_slot in self.a_z.iter_mut().take(count) {
                for (a_val, &a0_val) in a_z_slot.iter_mut().zip(layer.a0.iter()) {
                    *a_val = int_sigmoid_q15(a_val.saturating_add(a0_val));
                }
            }

            // 5. Value Residual LoRA (layers > 0)
            if l_idx == 0 {
                for slot in 0..count {
                    self.v_first[slot].copy_from_slice(&self.v[slot]);
                }
            } else if let Some(ref vr) = layer.value_residual {
                batched_matmul(&vr.v1, &self.xv[..count], &mut self.v_mid[..count]);
                batched_matmul(&vr.v2, &self.v_mid[..count], &mut self.v_z[..count]);
                for slot in 0..count {
                    for i in 0..c {
                        let gate_q15 =
                            int_sigmoid_q15(self.v_z[slot][i].saturating_add(vr.v0[i])) as i64;
                        let diff = (self.v_first[slot][i] as i64) - (self.v[slot][i] as i64);
                        self.v[slot][i] =
                            ((self.v[slot][i] as i64) + ((diff * gate_q15 + 16_384) >> 15))
                                .clamp(-ACT_CLAMP_Q12 as i64, ACT_CLAMP_Q12 as i64)
                                as i32;
                    }
                }
            }

            // 6. Output Gate LoRA
            batched_matmul(&layer.g1, &self.xg[..count], &mut self.g_mid[..count]);
            for g_mid_slot in self.g_mid.iter_mut().take(count) {
                for val in g_mid_slot.iter_mut() {
                    *val = (int_sigmoid_q15(*val) + 4) >> 3;
                }
            }
            batched_matmul(&layer.g2, &self.g_mid[..count], &mut self.g[..count]);

            // 7. Per-lane O(N^2) Delta-Rule WKV + GroupNorm + r_k bonus + g gate
            for (slot, &(lane_idx, _)) in active.iter().enumerate() {
                wkv7_delta_step_and_gate(
                    &model.config,
                    layer,
                    &self.r[slot],
                    &mut self.k[slot],
                    &self.v[slot],
                    &self.w_z[slot],
                    &self.a_z[slot],
                    &self.g[slot],
                    &mut self.lanes[lane_idx].att_kv[l_idx],
                    &mut self.kk_raw,
                    &mut self.kk_q15,
                    &mut self.y_raw,
                    &mut self.y_gated[slot],
                );
            }

            // 8. Lockstep batched Output projection + residual
            batched_matmul(&layer.output, &self.y_gated[..count], &mut self.o[..count]);
            for slot in 0..count {
                for i in 0..c {
                    self.x[slot][i] = self.x[slot][i]
                        .saturating_add(self.o[slot][i])
                        .clamp(-ACT_CLAMP_Q12, ACT_CLAMP_Q12);
                }
            }

            // 9. Channel-Mixing (per-lane LayerNorm + token shift + batched Squared-ReLU FFN)
            for (slot, &(lane_idx, _)) in active.iter().enumerate() {
                layer_norm_q12(
                    &self.x[slot],
                    &layer.ln2_w,
                    &layer.ln2_b,
                    EPS_LN_Q24,
                    &mut self.xx[slot],
                );
                compute_ffn_token_shift(
                    &self.xx[slot],
                    &mut self.lanes[lane_idx].prev_ffn_x[l_idx],
                    &layer.ffn_x_k,
                    &mut self.xk[slot],
                );
            }
            batched_matmul(&layer.ffn_key, &self.xk[..count], &mut self.ffn_k[..count]);
            for ffn_k_slot in self.ffn_k.iter_mut().take(count) {
                apply_squared_relu_q12(ffn_k_slot);
            }
            batched_matmul(&layer.ffn_value, &self.ffn_k[..count], &mut self.o[..count]);
            for slot in 0..count {
                for i in 0..c {
                    self.x[slot][i] = self.x[slot][i]
                        .saturating_add(self.o[slot][i])
                        .clamp(-ACT_CLAMP_Q12, ACT_CLAMP_Q12);
                }
            }
        }

        // 10. Final LayerNorm + lockstep batched Head projection (+ optional bias)
        for slot in 0..count {
            layer_norm_q12(
                &self.x[slot],
                &model.ln_out_w,
                &model.ln_out_b,
                EPS_LN_Q24,
                &mut self.xx[slot],
            );
        }
        batched_matmul(
            &model.head_w,
            &self.xx[..count],
            &mut self.batch_logits[..count],
        );

        for (slot, &(lane_idx, tok)) in active.iter().enumerate() {
            let dst = &mut self.lanes[lane_idx].logits_q12;
            dst.copy_from_slice(&self.batch_logits[slot]);
            if let Some(ref hb) = model.head_b {
                for (l, &b) in dst.iter_mut().zip(hb.iter()) {
                    *l = l.saturating_add(b).clamp(-ACT_CLAMP_Q12, ACT_CLAMP_Q12);
                }
            }
            self.lanes[lane_idx].cache.observe(tok);
        }
    }
}

#[inline]
fn batched_matmul(mat: &Rwkv7Matrix, xs: &[Vec<i32>], outs: &mut [Vec<i32>]) {
    mat.matmul_batch_vecs_q12(xs, outs);
}

fn encode_i32_slice(vals: &[i32], out: &mut Vec<u8>) {
    out.reserve(vals.len() * 4);
    for &v in vals {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn decode_i32_vec(
    bytes: &[u8],
    cursor: &mut usize,
    count: usize,
) -> Result<Vec<i32>, NeuralCodecError> {
    let needed = count
        .checked_mul(4)
        .ok_or_else(|| NeuralCodecError::InvalidModel("i32 vector size overflow".into()))?;
    if *cursor + needed > bytes.len() {
        return Err(NeuralCodecError::InvalidModel(
            "truncated i32 tensor in RNLM2".into(),
        ));
    }
    let mut out = Vec::with_capacity(count);
    for &chunk in bytes[*cursor..*cursor + needed].as_chunks::<4>().0 {
        out.push(i32::from_le_bytes(chunk));
    }
    *cursor += needed;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rwkv7_rnlm2_serialization_and_batch1_vs_batch16_bit_exact_parity() {
        for mode in [Rwkv7QuantMode::Q8, Rwkv7QuantMode::Q4Mixed, Rwkv7QuantMode::Q4All] {
            let model = Rwkv7Model::synthetic_for_test(mode, 768, 42).unwrap();
            let encoded = model.encode_bytes().unwrap();
            let reloaded = Rwkv7Model::from_bytes(&encoded).unwrap();
            assert_eq!(reloaded, model, "RNLM2 binary round-trip mismatch for {mode:?}");

            // Build 16 distinct token streams of varying lengths (10..26 tokens)
            let mut streams: Vec<Vec<u16>> = Vec::with_capacity(16);
            for b in 0..16 {
                let sample = format!(
                    "[lang=en][year={}][author=Archivist {b}]\nThe Northern Observatory archival text #{b} 日本語 \0\x01",
                    1950 + b
                );
                let mut toks = reloaded.tokenizer.encode_bytes(sample.as_bytes());
                toks.truncate(10 + b);
                streams.push(toks);
            }

            // Reference: independent batch=1 states
            let mut single_logits: Vec<Vec<Vec<i32>>> = Vec::with_capacity(16);
            let mut single_cdfs: Vec<Vec<Vec<u32>>> = Vec::with_capacity(16);
            for toks in &streams {
                let mut st = reloaded.new_state();
                st.step_token(&reloaded, RWKV7_BOS_TOKEN);
                let mut l_seq = Vec::new();
                let mut c_seq = Vec::new();
                for &t in toks {
                    l_seq.push(st.raw_logits_q12().to_vec());
                    c_seq.push(st.predict_cdf_24bit(&reloaded));
                    st.step_token(&reloaded, t);
                }
                single_logits.push(l_seq);
                single_cdfs.push(c_seq);
            }

            // Lockstep batched execution across all 16 streams (dynamically dropping finished lanes!)
            let mut batch = reloaded.new_batch_state(16);
            let bos_active: Vec<(usize, u16)> = (0..16).map(|b| (b, RWKV7_BOS_TOKEN)).collect();
            batch.step_active_lanes(&reloaded, &bos_active);

            let max_len = streams.iter().map(Vec::len).max().unwrap_or(0);
            let mut cdf_buf = vec![0u32; reloaded.config.vocab_size + 1];
            for step in 0..max_len {
                let mut active = Vec::new();
                for (b, toks) in streams.iter().enumerate() {
                    if step < toks.len() {
                        assert_eq!(
                            batch.lanes[b].logits_q12, single_logits[b][step],
                            "raw logits diverged for {mode:?} lane {b} step {step}"
                        );
                        batch.predict_cdf_24bit_into(&reloaded, b, &mut cdf_buf);
                        assert_eq!(
                            cdf_buf, single_cdfs[b][step],
                            "24-bit CDF diverged for {mode:?} lane {b} step {step}"
                        );
                        active.push((b, toks[step]));
                    }
                }
                batch.step_active_lanes(&reloaded, &active);
            }
        }
    }
}
