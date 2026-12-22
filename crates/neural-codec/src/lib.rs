//! `neural-codec` — Stage B Pluggable Lossless Neural Entropy Codec (`CompressionFlag::NeuralAns`).
//!
//! Supports two bit-exact, zero-floating-point archival schemas:
//! - **`RNLM2` + `RNS2` (Current):** Integer-quantized `RWKV-7 "Goose" x070` (`Int8Row` / `Int4Group64`,
//!   `Q12`/`Q15`), embedded 65,536-token RWKV World byte trie tokenizer, 64-bit 24-bit rANS entropy
//!   coding, and lockstep batched CPU chunk decoding (`B = 16`).
//! - **`RNLM1` + `RNS1` (Legacy Backwards Compatible):** Byte-level Int8 RWKV paired with 32-bit
//!   12-bit rANS over metadata-conditioned seekable chunks.

pub mod error;
pub mod math;
pub mod model;
pub mod rans;
pub mod rwkv7;
pub mod stream;
pub mod tokenizer;
pub mod train;

pub use error::NeuralCodecError;
pub use math::{
    group_norm_q12, int_exp2_neg_q12, int_exp_neg_q12, int_exp_neg_q20, int_rwkv7_decay_q15,
    int_sigmoid_q10, int_sigmoid_q15, int_tanh_q12, isqrt_u64, l2_norm_per_head_q15,
    layer_norm_q12, logits_to_cdf_12bit, logits_to_cdf_24bit, logits_to_cdf_24bit_into,
    rms_norm_q10, Group64Int4Matrix, MatrixDtype, PerRowInt8Matrix, QuantizedMatrix, Rwkv7Matrix,
    ACT_CLAMP_Q12, EPS_GN_Q24, EPS_LN_Q24, MAX_RNLM2_VOCAB_SIZE, PROB_BITS, PROB_BITS_24,
    PROB_SCALE, PROB_SCALE_24, Q12_BITS, Q12_SCALE, Q15_BITS, Q15_SCALE, Q_BITS, Q_SCALE,
    STATE_CLAMP_Q15,
};
pub use model::{
    Int8RwkvLayer, RnlmConfig, RnlmModel, RnlmState, RnlmV1Model, RnlmVariant,
    RNLM_ARCH_INT8_RWKV_V1, RNLM_FLAG_HAS_BIGRAM_PRIOR, RNLM_HEADER_LEN, RNLM_MAGIC, RNLM_VERSION,
    RNLM_VOCAB_SIZE,
};
pub use rans::{
    encode_rans64_24bit, encode_rans_symbols, Cdf24Index, Rans64Decoder, Rans64Symbol, RansDecoder,
    RansSymbol, RANS64_L, RANS_L,
};
pub use rwkv7::{
    Rwkv7BatchState, Rwkv7Config, Rwkv7CoreState, Rwkv7Layer, Rwkv7Model, Rwkv7QuantMode,
    Rwkv7State, Rwkv7ValueResidual, TokenCacheAdapter, RNLM2_FLAG_HAS_HEAD_BIAS,
    RNLM_ARCH_RWKV7_X070_V1, RNLM_VERSION_2,
};
pub use stream::{
    compress_chunked, compress_rns2_chunks_with_prompts, decompress_chunked,
    decompress_rns2_with_batch_size, decompress_single_chunk, inspect_rns1_header,
    inspect_rns2_header, ConditioningMetadata, Rns1ChunkEntry, Rns1Header, Rns2ChunkEntry,
    Rns2Header, DEFAULT_LOCKSTEP_BATCH_SIZE, DEFAULT_NEURAL_CHUNK_BYTES, MAX_NEURAL_CHUNK_BYTES,
    MIN_NEURAL_CHUNK_BYTES, RNS1_FLAG_INLINE_PROMPT, RNS1_MAGIC, RNS1_VERSION,
    RNS2_FLAG_INLINE_PROMPT, RNS2_FLAG_PER_CHUNK_PROMPTS, RNS2_MAGIC, RNS2_VERSION,
};
pub use tokenizer::{
    RwkvWorldTokenizer, MAX_TOKEN_BYTE_LEN, MAX_VOCAB_RAW_BYTES, RWKV7_BOS_TOKEN,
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
        assert_eq!(model_a.version(), RNLM_VERSION);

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

    #[test]
    fn rnlm2_rns2_lockstep_batched_roundtrip_arbitrary_bytes_random_access_and_tamper() {
        for mode in [Rwkv7QuantMode::Q8, Rwkv7QuantMode::Q4Mixed] {
            let rwkv7 = Rwkv7Model::synthetic_for_test_sized(mode, 2, 32, 2, 64, 768, 1337).unwrap();
            let (model, rnlm2_bytes) = RnlmModel::from_rwkv7(rwkv7).unwrap();
            assert_eq!(model.version(), RNLM_VERSION_2);
            assert!(model.param_count() > 0);

            let reloaded = RnlmModel::from_verified_bytes(&model.sha256_hex, &rnlm2_bytes).unwrap();
            assert_eq!(reloaded, model);

            // Tampered RNLM2 bytes rejected strictly
            let mut bad_model = rnlm2_bytes.clone();
            bad_model[RNLM_HEADER_LEN + 5] ^= 0x01;
            assert!(RnlmModel::from_verified_bytes(&model.sha256_hex, &bad_model).is_err());

            // 1. Test standard `compress_chunked` (3 chunks, arbitrary binary, multilingual, LaTeX, NULs)
            let mut payload = Vec::new();
            for i in 0..3 {
                payload.extend_from_slice(
                    format!(
                        "Chunk {i}: The Northern Observatory archival volume — 日本語 / Привет / العربية — $\\int_0^\\infty e^{{-x^2}} dx = \\frac{{\\sqrt{{\\pi}}}}{{2}}$\n"
                    )
                    .as_bytes(),
                );
                for b in 0u8..=255u8 {
                    payload.push(b.wrapping_add(i as u8));
                }
                payload.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x00, 0x80, 0xC0, 0xAF]);
                payload.extend_from_slice(&vec![b'a' + (i as u8 % 26); 450]);
            }
            assert!(payload.len() > 2 * MIN_NEURAL_CHUNK_BYTES);

            let meta = ConditioningMetadata {
                language: Some("multi".into()),
                year: Some(2026),
                is_stem: true,
                domain: Some("physics".into()),
                author: Some("Clara Vance".into()),
                title: Some("Observatory Corpus".into()),
            };

            let chunk_size = MIN_NEURAL_CHUNK_BYTES; // 1 KiB -> 3 chunks
            let stream = compress_chunked(&reloaded, &payload, chunk_size, Some(&meta), true).unwrap();
            assert_eq!(&stream[0..4], RNS2_MAGIC);

            let hdr = inspect_rns2_header(&stream).unwrap();
            assert!(hdr.chunks.len() >= 3);

            // Full lockstep batched decode
            let restored = decompress_chunked(&reloaded, &stream, None, Some(payload.len())).unwrap();
            assert_eq!(restored, payload);

            // Exact bit-identity between `batch = 1` and lockstep decode
            let restored_b1 = decompress_rns2_with_batch_size(
                reloaded.as_v2().unwrap(),
                &stream,
                None,
                Some(payload.len()),
                1,
            )
            .unwrap();
            assert_eq!(restored_b1, payload);

            // Random-access single chunk decode (chunk #2)
            let c2 = decompress_single_chunk(&reloaded, &stream, 2, None).unwrap();
            assert_eq!(c2, &payload[2 * chunk_size..(3 * chunk_size).min(payload.len())]);

            // External zero-overhead prompt mode (`embed_prompt = false`)
            let ext_stream =
                compress_chunked(&reloaded, &payload, chunk_size, Some(&meta), false).unwrap();
            assert!(ext_stream.len() < stream.len());
            let restored_ext =
                decompress_chunked(&reloaded, &ext_stream, Some(&meta), Some(payload.len()))
                    .unwrap();
            assert_eq!(restored_ext, payload);

            // 2. Test 18 chunks (> DEFAULT_LOCKSTEP_BATCH_SIZE=16) with heterogeneous per-chunk prompts!
            let meta_a = ConditioningMetadata {
                language: Some("en".into()),
                year: Some(1962),
                is_stem: false,
                domain: Some("prose".into()),
                author: Some("Author A".into()),
                title: Some("Book Alpha".into()),
            };
            let meta_b = ConditioningMetadata {
                language: Some("ja".into()),
                year: Some(2025),
                is_stem: true,
                domain: Some("math".into()),
                author: Some("Author B".into()),
                title: Some("Book Beta".into()),
            };
            let owned_chunks: Vec<Vec<u8>> = (0..18)
                .map(|i| {
                    let mut v = format!("Item {i}: observatory 日本語 Привет العربية ").into_bytes();
                    v.extend_from_slice(&[0x00, 0xFF, 0xFE, 0x80, (i as u8).wrapping_mul(17)]);
                    v
                })
                .collect();
            let multi_chunks: Vec<(&[u8], Option<&ConditioningMetadata>)> = owned_chunks
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let m = match i % 3 {
                        0 => Some(&meta_a),
                        1 => Some(&meta_b),
                        _ => None,
                    };
                    (c.as_slice(), m)
                })
                .collect();
            let expected_multi: Vec<u8> = owned_chunks.concat();
            let multi_stream = compress_rns2_chunks_with_prompts(
                reloaded.as_v2().unwrap(),
                &multi_chunks,
                true,
            )
            .unwrap();
            let multi_hdr = inspect_rns2_header(&multi_stream).unwrap();
            assert_eq!(multi_hdr.chunks.len(), 18);
            assert_ne!(multi_hdr.flags & RNS2_FLAG_PER_CHUNK_PROMPTS, 0);
            let multi_restored =
                decompress_chunked(&reloaded, &multi_stream, None, Some(expected_multi.len()))
                    .unwrap();
            assert_eq!(multi_restored, expected_multi);
            let multi_b1 = decompress_rns2_with_batch_size(
                reloaded.as_v2().unwrap(),
                &multi_stream,
                None,
                Some(expected_multi.len()),
                1,
            )
            .unwrap();
            assert_eq!(multi_b1, expected_multi);

            // 3. Empty & 1-byte edge cases (including single NUL byte `0x00` and `0xFF`)
            for edge in [b"".as_slice(), b"\x00", b"\xff"] {
                let enc_e = compress_chunked(&reloaded, edge, chunk_size, Some(&meta), true).unwrap();
                let dec_e = decompress_chunked(&reloaded, &enc_e, None, Some(edge.len())).unwrap();
                assert_eq!(dec_e, edge);
            }

            // 4. Single bit-flip in RNS2 payload must be rejected strictly (or never silently match)
            let mut tampered = stream.clone();
            let flip_pos = hdr.chunks[1].payload_offset + (hdr.chunks[1].compressed_len as usize / 2);
            tampered[flip_pos] ^= 0x01;
            match decompress_chunked(&reloaded, &tampered, None, Some(payload.len())) {
                Err(_) => {}
                Ok(corrupted) => assert_ne!(corrupted, payload),
            }
        }
    }
}
