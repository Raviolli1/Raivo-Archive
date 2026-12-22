//! `rnlm-verify` — Cross-Language 0-Bit Parity & CPU Benchmark CLI for `RNLM2` / `RNS2`.
//!
//! Invoked by `tools/train-neural-codec/export_rnlm2.py` to enforce exact 0-bit integer logit and
//! 24-bit CDF parity between Python's `forward_int_exact` and Rust's `Rwkv7Model`, and to measure
//! lossless round-trip bpb and lockstep CPU decode throughput (KB/s).
//!
//! Usage:
//! ```text
//! rnlm-verify --model <file.rnlm> [--tokens <json_array_or_path>] [--dump-logits]
//!             [--bench-file <path>] [--chunk-size <bytes>]
//! rnlm-verify --emit-synthetic <out.rnlm> [--quant q8|q4_mixed|q4_all]
//! ```

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use neural_codec::{
    compress_chunked, decompress_chunked, decompress_rns2_with_batch_size, inspect_rns2_header,
    RnlmModel, Rwkv7Model, Rwkv7QuantMode, DEFAULT_NEURAL_CHUNK_BYTES, RWKV7_BOS_TOKEN,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn print_usage() {
    eprintln!(
        "rnlm-verify — Bit-Exact RNLM2 / RNS2 Parity & Benchmark Tool\n\
         \n\
         USAGE:\n\
           rnlm-verify --model <file.rnlm> [--tokens <json_or_path>] [--dump-logits]\n\
                       [--bench-file <path>] [--chunk-size <bytes>]\n\
           rnlm-verify --emit-synthetic <out.rnlm> [--quant q8|q4_mixed|q4_all]\n"
    );
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return Ok(());
    }

    let mut model_path: Option<PathBuf> = None;
    let mut tokens_arg: Option<String> = None;
    let mut dump_logits = false;
    let mut bench_file: Option<PathBuf> = None;
    let mut chunk_size: usize = DEFAULT_NEURAL_CHUNK_BYTES;
    let mut emit_synthetic: Option<PathBuf> = None;
    let mut quant_str = String::from("q8");

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--model" => {
                i += 1;
                let v = args.get(i).ok_or("--model requires a path")?;
                model_path = Some(PathBuf::from(v));
            }
            "--tokens" => {
                i += 1;
                let v = args.get(i).ok_or("--tokens requires a JSON array or file path")?;
                tokens_arg = Some(v.clone());
            }
            "--dump-logits" => {
                dump_logits = true;
            }
            "--bench-file" => {
                i += 1;
                let v = args.get(i).ok_or("--bench-file requires a path")?;
                bench_file = Some(PathBuf::from(v));
            }
            "--chunk-size" => {
                i += 1;
                let v = args.get(i).ok_or("--chunk-size requires an integer")?;
                chunk_size = v
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --chunk-size '{v}': {e}"))?;
            }
            "--emit-synthetic" => {
                i += 1;
                let v = args.get(i).ok_or("--emit-synthetic requires an output path")?;
                emit_synthetic = Some(PathBuf::from(v));
            }
            "--quant" => {
                i += 1;
                let v = args.get(i).ok_or("--quant requires q8|q4_mixed|q4_all")?;
                quant_str = v.clone();
            }
            other => {
                return Err(format!("unknown argument '{other}'"));
            }
        }
        i += 1;
    }

    if let Some(out_path) = emit_synthetic {
        let qmode = match quant_str.as_str() {
            "q8" => Rwkv7QuantMode::Q8,
            "q4_mixed" => Rwkv7QuantMode::Q4Mixed,
            "q4_all" => Rwkv7QuantMode::Q4All,
            other => return Err(format!("unsupported --quant '{other}' (expected q8|q4_mixed|q4_all)")),
        };
        let rwkv7 = Rwkv7Model::synthetic_for_test(qmode, 0, 42)
            .map_err(|e| format!("failed creating synthetic RNLM2: {e}"))?;
        let (model, bytes) = RnlmModel::from_rwkv7(rwkv7)
            .map_err(|e| format!("failed serializing synthetic RNLM2: {e}"))?;
        fs::write(&out_path, &bytes)
            .map_err(|e| format!("failed writing '{}': {e}", out_path.display()))?;
        let report = json!({
            "action": "emit_synthetic",
            "path": out_path.to_string_lossy(),
            "version": model.version(),
            "quant_mode": qmode.as_str(),
            "byte_len": model.byte_len,
            "param_count": model.param_count(),
            "sha256": model.sha256_hex,
        });
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return Ok(());
    }

    let model_path = model_path.ok_or("missing required --model <file.rnlm>")?;
    let model_bytes = fs::read(&model_path)
        .map_err(|e| format!("failed reading '{}': {e}", model_path.display()))?;
    let model = RnlmModel::from_bytes(&model_bytes)
        .map_err(|e| format!("failed parsing '{}': {e}", model_path.display()))?;

    let mut report = serde_json::Map::new();
    report.insert("model_path".into(), json!(model_path.to_string_lossy()));
    report.insert("version".into(), json!(model.version()));
    report.insert("model_sha256".into(), json!(model.sha256_hex));
    report.insert("model_byte_len".into(), json!(model.byte_len));
    report.insert("param_count".into(), json!(model.param_count()));

    if let Some(v2) = model.as_v2() {
        report.insert("arch".into(), json!("rwkv7_x070_v1"));
        report.insert("vocab_size".into(), json!(v2.config.vocab_size));
        report.insert("n_layer".into(), json!(v2.config.n_layer));
        report.insert("n_embd".into(), json!(v2.config.n_embd));
        report.insert("n_head".into(), json!(v2.config.n_head));
        report.insert("head_size".into(), json!(v2.config.head_size));
        report.insert("d_ffn".into(), json!(v2.config.d_ffn));
        report.insert("quant_mode".into(), json!(v2.config.quant_mode.as_str()));
        report.insert("adaptive_ctx_order".into(), json!(v2.config.adaptive_ctx_order));
        report.insert("adaptive_mix_q10".into(), json!(v2.config.adaptive_mix_q10));
    } else {
        report.insert("arch".into(), json!("int8_rwkv_v1"));
        report.insert("vocab_size".into(), json!(256));
        report.insert("d_model".into(), json!(model.config.d_model));
        report.insert("d_ffn".into(), json!(model.config.d_ffn));
        report.insert("n_layers".into(), json!(model.config.n_layers));
    }

    // 1. Exact token-by-token integer logit & 24-bit CDF verification mode
    if let Some(tok_spec) = tokens_arg {
        let v2 = model
            .as_v2()
            .ok_or("--tokens verification mode requires an RNLM2 (RWKV-7) model")?;
        let tokens = load_tokens_json(&tok_spec)?;
        for &tok in &tokens {
            if (tok as usize) >= v2.config.vocab_size {
                return Err(format!(
                    "token {tok} out of range for model vocab_size {}",
                    v2.config.vocab_size
                ));
            }
        }

        let t0 = Instant::now();
        let mut state = v2.new_state();
        let mut cdf_buf = vec![0u32; v2.config.vocab_size + 1];
        let mut combined_logits_hasher = Sha256::new();
        let mut combined_cdf_hasher = Sha256::new();
        let mut steps_json: Vec<Value> = Vec::with_capacity(tokens.len());

        // Step every provided token in exact order (caller may include leading BOS 0 explicitly;
        // if empty, step BOS once so output is non-empty).
        let seq: Vec<u16> = if tokens.is_empty() {
            vec![RWKV7_BOS_TOKEN]
        } else {
            tokens
        };

        for (step_idx, &tok) in seq.iter().enumerate() {
            state.step_token(v2, tok);

            let (logits_sha, argmax, top_logit, min_logit) = {
                let logits = state.raw_logits_q12();
                let mut step_logits_hasher = Sha256::new();
                let mut argmax = 0usize;
                let mut top_logit = i32::MIN;
                let mut min_logit = i32::MAX;
                for (idx, &l) in logits.iter().enumerate() {
                    step_logits_hasher.update(l.to_le_bytes());
                    combined_logits_hasher.update(l.to_le_bytes());
                    if l > top_logit {
                        top_logit = l;
                        argmax = idx;
                    }
                    if l < min_logit {
                        min_logit = l;
                    }
                }
                (
                    hex::encode(step_logits_hasher.finalize()),
                    argmax,
                    top_logit,
                    min_logit,
                )
            };

            state.predict_cdf_24bit_into(v2, &mut cdf_buf);
            let mut step_cdf_hasher = Sha256::new();
            for &c in &cdf_buf {
                step_cdf_hasher.update(c.to_le_bytes());
                combined_cdf_hasher.update(c.to_le_bytes());
            }
            let cdf_sha = hex::encode(step_cdf_hasher.finalize());

            let logits = state.raw_logits_q12();
            let mut step_obj = serde_json::Map::new();
            step_obj.insert("step".into(), json!(step_idx));
            step_obj.insert("input_token".into(), json!(tok));
            step_obj.insert("argmax".into(), json!(argmax));
            step_obj.insert("top_logit_q12".into(), json!(top_logit));
            step_obj.insert("min_logit_q12".into(), json!(min_logit));
            step_obj.insert("logits_sha256".into(), json!(logits_sha));
            step_obj.insert("cdf_sha256".into(), json!(cdf_sha));
            if dump_logits {
                step_obj.insert("logits_q12".into(), json!(logits));
            } else {
                let preview = &logits[..logits.len().min(16)];
                step_obj.insert("logits_q12_head16".into(), json!(preview));
            }
            steps_json.push(Value::Object(step_obj));
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        report.insert(
            "token_verify".into(),
            json!({
                "token_count": seq.len(),
                "elapsed_ms": (elapsed_ms * 100.0).round() / 100.0,
                "tokens_per_sec": if elapsed_ms > 0.0 {
                    ((seq.len() as f64) / (elapsed_ms / 1000.0) * 100.0).round() / 100.0
                } else {
                    0.0
                },
                "all_logits_sha256": hex::encode(combined_logits_hasher.finalize()),
                "all_cdf_sha256": hex::encode(combined_cdf_hasher.finalize()),
                "steps": steps_json,
            }),
        );
    }

    // 2. End-to-end file compression, lossless verification & CPU throughput benchmark
    if let Some(bench_path) = bench_file {
        let raw = fs::read(&bench_path)
            .map_err(|e| format!("failed reading --bench-file '{}': {e}", bench_path.display()))?;

        let t_enc = Instant::now();
        let compressed = compress_chunked(&model, &raw, chunk_size, None, false)
            .map_err(|e| format!("compress_chunked failed: {e}"))?;
        let enc_secs = t_enc.elapsed().as_secs_f64();

        let t_dec = Instant::now();
        let restored = decompress_chunked(&model, &compressed, None, Some(raw.len()))
            .map_err(|e| format!("decompress_chunked failed: {e}"))?;
        let dec_secs = t_dec.elapsed().as_secs_f64();

        if restored != raw {
            return Err("LOSSLESS VERIFICATION FAILED: decompressed bytes differ from input!".into());
        }

        // Verify batch=1 parity on RNS2 streams
        let mut chunk_count = 0usize;
        let mut token_count = 0u64;
        if let Some(v2) = model.as_v2() {
            let hdr = inspect_rns2_header(&compressed)
                .map_err(|e| format!("inspect_rns2_header failed: {e}"))?;
            chunk_count = hdr.chunks.len();
            token_count = hdr.chunks.iter().map(|c| c.token_count as u64).sum();
            let restored_b1 = decompress_rns2_with_batch_size(v2, &compressed, None, Some(raw.len()), 1)
                .map_err(|e| format!("batch=1 RNS2 verification failed: {e}"))?;
            if restored_b1 != raw {
                return Err("batch=1 vs lockstep RNS2 decode mismatch!".into());
            }
        }

        let zstd6 = zstd::bulk::compress(&raw, 6)
            .map_err(|e| format!("zstd benchmark failed: {e}"))?;
        let raw_len = raw.len().max(1) as f64;
        let bpb = (compressed.len() as f64 * 8.0) / raw_len;
        let zstd6_bpb = (zstd6.len() as f64 * 8.0) / raw_len;
        let decode_kb_per_sec = if dec_secs > 0.0 {
            (raw.len() as f64 / 1024.0) / dec_secs
        } else {
            0.0
        };
        let encode_kb_per_sec = if enc_secs > 0.0 {
            (raw.len() as f64 / 1024.0) / enc_secs
        } else {
            0.0
        };

        report.insert(
            "benchmark".into(),
            json!({
                "file": bench_path.to_string_lossy(),
                "raw_bytes": raw.len(),
                "compressed_bytes": compressed.len(),
                "compressed_sha256": hex::encode(Sha256::digest(&compressed)),
                "bpb": (bpb * 10000.0).round() / 10000.0,
                "zstd6_bytes": zstd6.len(),
                "zstd6_bpb": (zstd6_bpb * 10000.0).round() / 10000.0,
                "chunk_size": chunk_size,
                "chunk_count": chunk_count,
                "token_count": token_count,
                "encode_ms": (enc_secs * 1000.0 * 100.0).round() / 100.0,
                "decode_ms": (dec_secs * 1000.0 * 100.0).round() / 100.0,
                "encode_kb_per_sec": (encode_kb_per_sec * 100.0).round() / 100.0,
                "decode_kb_per_sec": (decode_kb_per_sec * 100.0).round() / 100.0,
                "lossless_verified": true,
            }),
        );
    }

    println!("{}", serde_json::to_string_pretty(&Value::Object(report)).unwrap());
    Ok(())
}

fn load_tokens_json(spec: &str) -> Result<Vec<u16>, String> {
    let trimmed = spec.trim();
    let raw_json = if trimmed.starts_with('[') {
        trimmed.to_owned()
    } else {
        fs::read_to_string(trimmed)
            .map_err(|e| format!("failed reading --tokens file '{trimmed}': {e}"))?
    };
    serde_json::from_str::<Vec<u16>>(&raw_json)
        .map_err(|e| format!("failed parsing --tokens JSON as u16 array: {e}"))
}
