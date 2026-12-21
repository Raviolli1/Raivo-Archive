//! Pure-Rust offline trainer and deterministic int8 quantizer for `.rnlm` (`RNLM1`) models.
//!
//! Offline training may use `f32` to fit corpus statistics & RWKV weights cleanly, then freezes
//! all weights into a 100% integer-only `RNLM1` binary. During compression and decompression,
//! **zero floating-point instructions** ever execute.

use tracing::debug;

use crate::error::NeuralCodecError;
use crate::math::{QuantizedMatrix, Q_SCALE};
use crate::model::{Int8RwkvLayer, RnlmConfig, RnlmModel, RNLM_FLAG_HAS_BIGRAM_PRIOR, RNLM_VOCAB_SIZE};

/// Hyperparameters for training a frozen integer-quantized Int8 RWKV `.rnlm` model over a corpus.
#[derive(Debug, Clone)]
pub struct TrainRnlmOptions {
    pub d_model: usize,
    pub d_ffn: usize,
    pub n_layers: usize,
    /// Deterministic integer chunk-local cache-LM residual weight in Q10 (`1024 = 1.0x`, `0 = pure RWKV`).
    pub adaptive_mix_q10: u32,
    /// Maximum byte context order (`0..=8`) tracked by the chunk-local integer cache adapter.
    pub adaptive_ctx_order: u32,
    /// Maximum corpus bytes scanned during offline training (keeps CPU training fast & bounded).
    pub max_train_bytes: usize,
    /// Number of online readout SGD passes over sampled training windows.
    pub epochs: usize,
    /// Deterministic PRNG seed for reproducible initial weights (exact bit-for-bit reproducible training!).
    pub seed: u64,
}

impl Default for TrainRnlmOptions {
    fn default() -> Self {
        Self {
            d_model: 32,
            d_ffn: 64,
            n_layers: 2,
            adaptive_mix_q10: 1_024,
            adaptive_ctx_order: 6,
            max_train_bytes: 2 * 1024 * 1024,
            epochs: 2,
            seed: 0x5241_4956_4f5f_5631, // "RAIVO_V1"
        }
    }
}

/// Deterministic SplitMix64 PRNG so model training is 100% bit-reproducible for a given corpus & seed.
struct DetRng(u64);

impl DetRng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform float in `[-scale, +scale]`.
    fn next_signed(&mut self, scale: f32) -> f32 {
        let u = ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32);
        (u * 2.0 - 1.0) * scale
    }
}

/// Trains a frozen integer-quantized `RNLM1` model over a slice of canonical `.rbk` or prose buffers.
///
/// Returns `(RnlmModel, canonical_rnlm_bytes)` ready to be saved as `<codec_id>.rnlm`, packaged into
/// a `BEP 52` BitTorrent v2 `.torrent`, and pinned in `RootManifestPayload.codec_artifacts`.
pub fn train_rnlm_from_corpus(
    payloads: &[&[u8]],
    opts: &TrainRnlmOptions,
) -> Result<(RnlmModel, Vec<u8>), NeuralCodecError> {
    if payloads.is_empty() {
        return Err(NeuralCodecError::InvalidConfig(
            "cannot train .rnlm model from 0 payloads".into(),
        ));
    }
    if opts.d_model == 0 || opts.d_model > 8192 || opts.d_ffn == 0 || opts.n_layers > 64 {
        return Err(NeuralCodecError::InvalidConfig(format!(
            "invalid model dimensions d_model={}, d_ffn={}, n_layers={}",
            opts.d_model, opts.d_ffn, opts.n_layers
        )));
    }

    let d = opts.d_model;
    let f = opts.d_ffn;

    // 1. Gather exact unigram and bigram byte statistics over the corpus (up to `max_train_bytes`)
    let mut unigram = [1u64; RNLM_VOCAB_SIZE]; // Laplace smoothing = 1
    let mut bigram = vec![1u64; RNLM_VOCAB_SIZE * RNLM_VOCAB_SIZE];
    let mut row_totals = [RNLM_VOCAB_SIZE as u64; RNLM_VOCAB_SIZE];
    let mut total_bytes = RNLM_VOCAB_SIZE as u64;
    let mut scanned = 0usize;

    for &buf in payloads {
        if buf.is_empty() {
            continue;
        }
        let take = buf.len().min(opts.max_train_bytes.saturating_sub(scanned));
        if take == 0 {
            break;
        }
        let slice = &buf[..take];
        for (idx, &b) in slice.iter().enumerate() {
            unigram[b as usize] += 1;
            total_bytes += 1;
            if idx > 0 {
                let prev = slice[idx - 1] as usize;
                bigram[prev * RNLM_VOCAB_SIZE + b as usize] += 1;
                row_totals[prev] += 1;
            }
        }
        scanned += take;
    }

    // Compute centered Q10 log-unigram bias `head_b`
    let mut unigram_log = [0.0f32; RNLM_VOCAB_SIZE];
    let mut mean_u = 0.0f32;
    for i in 0..RNLM_VOCAB_SIZE {
        let lp = (unigram[i] as f32 / total_bytes as f32).ln();
        unigram_log[i] = lp;
        mean_u += lp;
    }
    mean_u /= RNLM_VOCAB_SIZE as f32;
    let head_b: Vec<i32> = unigram_log
        .iter()
        .map(|&lp| ((lp - mean_u) * (Q_SCALE as f32)).round().clamp(-16_384.0, 16_384.0) as i32)
        .collect();

    // Compute smoothed bigram PMI residual logits: `log P(y|x) - log P(y)` in Q10!
    // Strong shrinkage (`alpha = 8.0`) keeps unseen byte pairs close to 0 so unigram + RWKV dominate cleanly.
    let mut bigram_prior_q10 = vec![0i16; RNLM_VOCAB_SIZE * RNLM_VOCAB_SIZE];
    for prev in 0..RNLM_VOCAB_SIZE {
        let row_n = row_totals[prev] as f32;
        if row_n <= RNLM_VOCAB_SIZE as f32 + 1.0 {
            continue;
        }
        let alpha = 12.0f32;
        let denom = (row_n - RNLM_VOCAB_SIZE as f32) + alpha;
        for next in 0..RNLM_VOCAB_SIZE {
            let count = (bigram[prev * RNLM_VOCAB_SIZE + next] - 1) as f32;
            let p_unigram = unigram[next] as f32 / total_bytes as f32;
            let p_smooth = (count + alpha * p_unigram) / denom;
            let pmi = (p_smooth / p_unigram).ln();
            let q = (pmi * (Q_SCALE as f32)).round().clamp(-12_000.0, 12_000.0) as i16;
            bigram_prior_q10[prev * RNLM_VOCAB_SIZE + next] = q;
        }
    }

    // 2. Initialize deterministic Int8 RWKV weights with multi-timescale decay horizons
    let mut rng = DetRng(opts.seed);
    let init_scale = (1.0f32 / (d as f32).sqrt()).min(0.25);

    let mut embed_f = vec![0.0f32; RNLM_VOCAB_SIZE * d];
    for v in &mut embed_f {
        *v = rng.next_signed(0.5);
    }
    let embed_w = QuantizedMatrix::quantize_from_f32(RNLM_VOCAB_SIZE, d, &embed_f);

    let mut layers = Vec::with_capacity(opts.n_layers);
    for l_idx in 0..opts.n_layers {
        let ln1_gain = vec![Q_SCALE as i16; d];
        let ln2_gain = vec![Q_SCALE as i16; d];
        // Multi-scale token-shift mixing and exponential decay across channels (short -> long memory)
        let mut time_mix_mu = Vec::with_capacity(d);
        let mut time_decay = Vec::with_capacity(d);
        for ch in 0..d {
            let frac = (ch as f32) / (d.max(1) as f32);
            let mu = ((0.35 + 0.50 * frac) * Q_SCALE as f32).round() as i16;
            let decay_base = 0.25 + 0.68 * frac + 0.03 * (l_idx as f32).min(2.0);
            let decay = (decay_base.min(0.97) * Q_SCALE as f32).round() as i16;
            time_mix_mu.push(mu.clamp(64, 960));
            time_decay.push(decay.clamp(128, 992));
        }

        let mk_mat = |rng: &mut DetRng, rows: usize, cols: usize, s: f32| -> QuantizedMatrix {
            let vals: Vec<f32> = (0..rows * cols).map(|_| rng.next_signed(s)).collect();
            QuantizedMatrix::quantize_from_f32(rows, cols, &vals)
        };

        let w_r = mk_mat(&mut rng, d, d, init_scale);
        let w_k = mk_mat(&mut rng, d, d, init_scale);
        let w_v = mk_mat(&mut rng, d, d, init_scale);
        let w_o = mk_mat(&mut rng, d, d, init_scale * 0.5);
        let ffn_r = mk_mat(&mut rng, d, d, init_scale);
        let ffn_k = mk_mat(&mut rng, f, d, init_scale);
        let ffn_v = mk_mat(&mut rng, d, f, init_scale * 0.5);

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

    let ln_out_gain = vec![Q_SCALE as i16; d];
    let head_w_zero = QuantizedMatrix::zeros(RNLM_VOCAB_SIZE, d, 0);
    let config = RnlmConfig {
        d_model: d,
        d_ffn: f,
        n_layers: opts.n_layers,
        adaptive_mix_q10: opts.adaptive_mix_q10,
        adaptive_ctx_order: opts.adaptive_ctx_order,
        flags: RNLM_FLAG_HAS_BIGRAM_PRIOR,
    };

    // 3. Offline readout SGD: run the exact frozen integer RWKV reservoir over training slices and
    //    fit `head_w` (`256 x d`) to predict residual next-byte logits on top of `head_b + bigram`!
    let mut head_w_f = vec![0.0f32; RNLM_VOCAB_SIZE * d];
    if opts.epochs > 0 {
        let (base_model, _) = RnlmModel::finalize(
            config.clone(),
            embed_w.clone(),
            layers.clone(),
            ln_out_gain.clone(),
            head_w_zero,
            head_b.clone(),
            Some(bigram_prior_q10.clone()),
        )?;

        let sgd_budget = opts.max_train_bytes.min(8 * 1024);
        let lr = 0.05f32;
        let l2 = 1e-4f32;
        let mut feat = vec![0.0f32; d];
        let mut probs = [0.0f32; RNLM_VOCAB_SIZE];

        for _epoch in 0..opts.epochs {
            let mut seen = 0usize;
            let mut state = base_model.new_state();
            for &buf in payloads {
                if buf.len() < 2 || seen >= sgd_budget {
                    break;
                }
                state.init_prior(&base_model);
                let limit = (buf.len() - 1).min(sgd_budget - seen);
                for pos in 0..limit {
                    let prev_b = buf[pos];
                    let target_b = buf[pos + 1] as usize;
                    state.step_byte(&base_model, prev_b);

                    let prev_row = &bigram_prior_q10[(prev_b as usize) * RNLM_VOCAB_SIZE
                        ..(prev_b as usize + 1) * RNLM_VOCAB_SIZE];
                    // Fit readout `head_w` directly on the exact integer RWKV recurrent hidden state!
                    let hidden = state.last_normed_hidden();
                    for j in 0..d {
                        feat[j] = (hidden[j] as f32) / (Q_SCALE as f32);
                    }

                    // Compute softmax probabilities under `head_b + bigram + head_w_f @ hidden`
                    let mut max_z = f32::NEG_INFINITY;
                    for v in 0..RNLM_VOCAB_SIZE {
                        let row_off = v * d;
                        let mut dot = 0.0f32;
                        for j in 0..d {
                            dot += head_w_f[row_off + j] * feat[j];
                        }
                        let z = ((head_b[v] + prev_row[v] as i32) as f32) / (Q_SCALE as f32) + dot;
                        probs[v] = z;
                        if z > max_z {
                            max_z = z;
                        }
                    }
                    let mut sum_e = 0.0f32;
                    for p in &mut probs {
                        *p = (*p - max_z).exp();
                        sum_e += *p;
                    }
                    let inv_sum = 1.0f32 / sum_e.max(1e-12);
                    for (v, &prob_raw) in probs.iter().enumerate() {
                        let p = prob_raw * inv_sum;
                        let grad = if v == target_b { p - 1.0 } else { p };
                        if grad.abs() > 1e-4 {
                            let row_off = v * d;
                            for j in 0..d {
                                head_w_f[row_off + j] =
                                    head_w_f[row_off + j] * (1.0 - lr * l2) - lr * grad * feat[j];
                            }
                        }
                    }
                    seen += 1;
                }
            }
        }
    }

    let head_w = QuantizedMatrix::quantize_from_f32(RNLM_VOCAB_SIZE, d, &head_w_f);
    let (model, bytes) = RnlmModel::finalize(
        config,
        embed_w,
        layers,
        ln_out_gain,
        head_w,
        head_b,
        Some(bigram_prior_q10),
    )?;

    debug!(
        d_model = d,
        d_ffn = f,
        n_layers = opts.n_layers,
        params = model.config.param_count(),
        rnlm_bytes = bytes.len(),
        model_sha256 = %model.sha256_hex,
        "trained frozen bit-exact integer RNLM1 model"
    );
    Ok((model, bytes))
}
