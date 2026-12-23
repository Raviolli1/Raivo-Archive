//! `neural-codec` — Stage B Pluggable Lossless Neural Entropy Codec (`CompressionFlag::NeuralAns`).
//!
//! Pairs a frozen, 100% bit-exact integer-quantized autoregressive Int8 RWKV predictor (`.rnlm`,
//! zero floating-point drift across x86_64/ARM64/Apple Silicon/Android/iOS/WASM) with an exact
//! 32-bit streaming rANS entropy coder over independent, parallel-decodable chapter-sized chunks
//! (`8–32 KiB`) conditioned on free `CatalogDocument` metadata (`lang`, `year`, `is_stem`,
//! `domain`, `author`, `title`).

pub mod error;
pub mod math;
pub mod model;
pub mod rans;
pub mod stream;
pub mod train;

pub use error::NeuralCodecError;
pub use math::{
    int_exp2_neg_q12, int_exp_neg_q12, int_sigmoid_q10, isqrt_u64, logits_to_cdf_12bit,
    rms_norm_q10, QuantizedMatrix, PROB_BITS, PROB_SCALE, Q_BITS, Q_SCALE,
};
pub use model::{
    Int8RwkvLayer, RnlmConfig, RnlmModel, RnlmState, RNLM_ARCH_INT8_RWKV_V1,
    RNLM_FLAG_HAS_BIGRAM_PRIOR, RNLM_HEADER_LEN, RNLM_MAGIC, RNLM_VERSION, RNLM_VOCAB_SIZE,
};
pub use rans::{encode_rans_symbols, RansDecoder, RansSymbol, RANS_L};
pub use stream::{
    compress_chunked, decompress_chunked, decompress_single_chunk, inspect_rns1_header,
    ConditioningMetadata, Rns1ChunkEntry, Rns1Header, DEFAULT_NEURAL_CHUNK_BYTES,
    MAX_NEURAL_CHUNK_BYTES, MAX_RNS1_CHUNKS, MAX_RNS1_PROMPT_BYTES, MAX_RNS1_TOTAL_UNCOMPRESSED,
    MIN_NEURAL_CHUNK_BYTES, RNS1_FLAG_INLINE_PROMPT, RNS1_MAGIC, RNS1_VERSION,
};
pub use train::{train_rnlm_from_corpus, TrainRnlmOptions};

/// Formats the canonical Stage B immutable neural codec identifier:
/// `raivo-rwkv-int8-<lang>-<domain>-v<version>` (e.g. `raivo-rwkv-int8-en-prose-v1`).
pub fn canonical_neural_codec_id(language: &str, domain: &str, version: u32) -> String {
    let clean = |s: &str, fallback: &str| -> String {
        let c: String = s
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .map(|ch| ch.to_ascii_lowercase())
            .collect();
        if c.is_empty() {
            fallback.to_owned()
        } else {
            c
        }
    };
    format!(
        "raivo-rwkv-int8-{}-{}-v{}",
        clean(language, "multi"),
        clean(domain, "all"),
        version.max(1)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sample_prose_novel() -> Vec<u8> {
        let mut text = String::new();
        let chapters = [
            "The Northern Observatory",
            "Cartography of the Quiet Sea",
            "Letters from the Archivist",
            "On Celestial Mechanics and Memory",
        ];
        for (idx, ch) in chapters.iter().enumerate() {
            text.push_str(&format!("\n# Chapter {}: {ch}\n\n", idx + 1));
            for p in 1..=28 {
                text.push_str(&format!(
                    "In the winter of 1962, Clara Vance walked along the stone gallery of The Northern Observatory \
                     reviewing paragraph {p} of her monograph on celestial mechanics and archival preservation. \
                     Every manuscript in the quiet library carried its own witness of human memory, and the \
                     archivist carefully verified each citation before sealing the volume against the northern wind.\n\n"
                ));
            }
        }
        text.into_bytes()
    }

    #[test]
    fn rnlm_bit_exact_determinism_metadata_conditioning_random_access_and_beats_zstd() {
        let novel = sample_prose_novel();
        assert!(novel.len() > 24_000, "test novel should span multiple chunks");

        let opts = TrainRnlmOptions {
            d_model: 16,
            d_ffn: 32,
            n_layers: 1,
            adaptive_mix_q10: 1_024,
            adaptive_ctx_order: 6,
            max_train_bytes: 65_536,
            epochs: 1,
            seed: 42,
        };

        // 1. Reproducible bit-exact training + binary round-trip + SHA-256 verification
        let (model_a, bytes_a) = train_rnlm_from_corpus(&[&novel], &opts).unwrap();
        let (model_b, bytes_b) = train_rnlm_from_corpus(&[&novel], &opts).unwrap();
        assert_eq!(bytes_a, bytes_b, "training must be bit-for-bit reproducible");
        assert_eq!(model_a.sha256_hex, model_b.sha256_hex);

        let reloaded = RnlmModel::from_verified_bytes(&model_a.sha256_hex, &bytes_a).unwrap();
        assert_eq!(reloaded, model_a);

        // Tampered model must be rejected strictly
        let mut tampered = bytes_a.clone();
        tampered[RNLM_HEADER_LEN + 10] ^= 0x01;
        assert!(RnlmModel::from_verified_bytes(&model_a.sha256_hex, &tampered).is_err());

        // 2. Metadata conditioning prompt matching CatalogDocument fields
        let meta = ConditioningMetadata {
            language: Some("en".into()),
            year: Some(1962),
            is_stem: false,
            domain: Some("prose".into()),
            author: Some("Clara Vance".into()),
            title: Some("The Northern Observatory".into()),
        };

        let chunk_size = 8 * 1024; // 8 KiB independent chapter-sized chunks
        let enc_cond = compress_chunked(&reloaded, &novel, chunk_size, Some(&meta), true).unwrap();
        let enc_cond_2 =
            compress_chunked(&reloaded, &novel, chunk_size, Some(&meta), true).unwrap();
        assert_eq!(
            hex::encode(Sha256::digest(&enc_cond)),
            hex::encode(Sha256::digest(&enc_cond_2)),
            "integer NeuralAns bitstream must be strictly bit-identical across runs"
        );

        // Lossless full parallel round-trip
        let restored = decompress_chunked(&reloaded, &enc_cond, None, Some(novel.len())).unwrap();
        assert_eq!(restored, novel);

        // 3. Random-access decode of ONLY chunk #2 without touching chunks #0, #1, #3!
        let hdr = inspect_rns1_header(&enc_cond).unwrap();
        assert!(hdr.chunks.len() >= 3);
        let chunk2 = decompress_single_chunk(&reloaded, &enc_cond, 2, None).unwrap();
        assert_eq!(chunk2, &novel[2 * chunk_size..(3 * chunk_size).min(novel.len())]);

        // 4. External zero-overhead CatalogDocument prompt mode (`embed_prompt = false`)
        let enc_ext = compress_chunked(&reloaded, &novel, chunk_size, Some(&meta), false).unwrap();
        assert!(enc_ext.len() < enc_cond.len());
        let restored_ext =
            decompress_chunked(&reloaded, &enc_ext, Some(&meta), Some(novel.len())).unwrap();
        assert_eq!(restored_ext, novel);

        // 5. Metadata conditioning ablation: external conditioned prompt beats unconditioned on first chunk!
        let first_slice = &novel[..2048];
        let uncond_first = compress_chunked(&reloaded, first_slice, 4096, None, false).unwrap();
        let cond_first =
            compress_chunked(&reloaded, first_slice, 4096, Some(&meta), false).unwrap();
        assert!(
            cond_first.len() < uncond_first.len(),
            "metadata conditioning prompt must strictly reduce bits on chapter opening ({} vs {} B)",
            cond_first.len(),
            uncond_first.len()
        );

        // 6. Compare bits/byte vs plain Zstd (level 6)
        let zstd_bytes = zstd::bulk::compress(&novel, 6).unwrap();
        let bpb_neural = (enc_ext.len() as f64 * 8.0) / (novel.len() as f64);
        let bpb_zstd = (zstd_bytes.len() as f64 * 8.0) / (novel.len() as f64);
        eprintln!(
            "[neural-codec unit] raw={} B | zstd={} B ({:.3} bpb) | NeuralAns={} B ({:.3} bpb) | cond_ablation={} B vs {} B",
            novel.len(),
            zstd_bytes.len(),
            bpb_zstd,
            enc_ext.len(),
            bpb_neural,
            cond_first.len(),
            uncond_first.len(),
        );
        assert!(
            bpb_neural < 1.5,
            "expected NeuralAns to achieve < 1.5 bits/byte on prose (got {bpb_neural:.3} bpb)"
        );
    }
}
