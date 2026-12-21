//! `core-distiller train-neural-codec` — Trains a frozen bit-exact integer-quantized Int8 RWKV
//! model (`.rnlm`, Stage B `CompressionFlag::NeuralAns`), packages it as a pure `BEP 52` BitTorrent v2
//! `.torrent`, emits an exact [`manifest::CodecArtifactPin`] JSON ready for
//! `curator-cli init-manifest --codec-pin`, and benchmarks metadata-conditioned bits/byte vs `zstd`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use canonical_ir::{decode_rbook, encode_rbook, ingest_book_file};
use corpus_pack::{CorpusCodec, ZstdSolidCodec};
use libtorrent_bridge::create_torrent;
use manifest::{format_bt2_uri, normalize_bt2_hash, CodecArtifactPin, CodecKind};
use neural_codec::{
    canonical_neural_codec_id, compress_chunked, decompress_chunked, train_rnlm_from_corpus,
    ConditioningMetadata, TrainRnlmOptions, MAX_NEURAL_CHUNK_BYTES, MIN_NEURAL_CHUNK_BYTES,
};
use tracing::{info, warn};
use walkdir::WalkDir;

use crate::rpk_distill::is_supported_canonical_input;

/// Configuration parameters for `core-distiller train-neural-codec`.
pub struct TrainNeuralArgs {
    pub input_dir: PathBuf,
    pub output_dir: PathBuf,
    pub language: String,
    pub domain: String,
    pub model_version: u32,
    pub codec_id: Option<String>,
    pub d_model: usize,
    pub d_ffn: usize,
    pub n_layers: usize,
    pub adaptive_mix_q10: u32,
    pub adaptive_ctx_order: u32,
    pub chunk_size: usize,
    pub epochs: usize,
    pub max_train_bytes: usize,
    pub seed: u64,
    pub mirror_urls: Vec<String>,
    pub description: Option<String>,
    pub skip_missing: bool,
}

struct LoadedSample {
    rbk_bytes: Vec<u8>,
    source_byte_len: u64,
    metadata: ConditioningMetadata,
}

/// Executes Stage B `.rnlm` training, BitTorrent v2 `.torrent` packaging, `CodecArtifactPin` JSON
/// emission, and lossless metadata-conditioned bits/byte benchmarking.
pub fn run_train_neural(args: &TrainNeuralArgs) -> Result<()> {
    if !args.input_dir.is_dir() {
        bail!("--input-dir '{}' is not a directory", args.input_dir.display());
    }
    let chunk_size = args
        .chunk_size
        .clamp(MIN_NEURAL_CHUNK_BYTES, MAX_NEURAL_CHUNK_BYTES);
    let codec_id = args.codec_id.clone().unwrap_or_else(|| {
        canonical_neural_codec_id(&args.language, &args.domain, args.model_version)
    });
    fs::create_dir_all(&args.output_dir)?;

    let mut files: Vec<PathBuf> = WalkDir::new(&args.input_dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .filter(|p| is_rbk_file(p) || is_supported_canonical_input(p))
        .collect();
    files.sort();

    let mut samples: Vec<LoadedSample> = Vec::new();
    let mut skipped = 0usize;

    for path in files {
        if is_rbk_file(&path) {
            match fs::read(&path).and_then(|bytes| {
                let book = decode_rbook(&bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                Ok((bytes, book))
            }) {
                Ok((bytes, book)) => {
                    let source_byte_len = book.provenance.source_byte_len.max(bytes.len() as u64);
                    let metadata = ConditioningMetadata::from_canonical_book(&book);
                    samples.push(LoadedSample {
                        rbk_bytes: bytes,
                        source_byte_len,
                        metadata,
                    });
                }
                Err(err) if args.skip_missing => {
                    warn!(path = %path.display(), error = %err, "skipping unreadable .rbk file");
                    skipped += 1;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed reading .rbk '{}'", path.display()));
                }
            }
        } else {
            match ingest_book_file(&path, None, None) {
                Ok(ingested) => {
                    let source_byte_len = ingested.book.provenance.source_byte_len;
                    let metadata = ConditioningMetadata::from_canonical_book(&ingested.book);
                    let rbk_bytes = encode_rbook(&ingested.book)?;
                    samples.push(LoadedSample {
                        rbk_bytes,
                        source_byte_len,
                        metadata,
                    });
                }
                Err(err) if args.skip_missing => {
                    warn!(path = %path.display(), error = %err, "skipping unreadable book during train-neural-codec");
                    skipped += 1;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed ingesting '{}' for train-neural-codec", path.display())
                    });
                }
            }
        }
    }

    if samples.is_empty() {
        bail!(
            "train-neural-codec found 0 valid books under '{}' (skipped: {skipped})",
            args.input_dir.display()
        );
    }

    let slices: Vec<&[u8]> = samples.iter().map(|s| s.rbk_bytes.as_slice()).collect();
    let train_opts = TrainRnlmOptions {
        d_model: args.d_model,
        d_ffn: args.d_ffn,
        n_layers: args.n_layers,
        adaptive_mix_q10: args.adaptive_mix_q10,
        adaptive_ctx_order: args.adaptive_ctx_order,
        max_train_bytes: args.max_train_bytes,
        epochs: args.epochs,
        seed: args.seed,
    };
    let (model, model_bytes) = train_rnlm_from_corpus(&slices, &train_opts)?;

    let model_path = args.output_dir.join(format!("{codec_id}.rnlm"));
    let tmp = model_path.with_extension("rnlm.tmp");
    fs::write(&tmp, &model_bytes)?;
    fs::rename(&tmp, &model_path)?;

    // Choose a clean power-of-two BEP 52 piece length appropriate for 150 KB..150 MB `.rnlm` artifacts
    let model_len = model_bytes.len() as u64;
    let torrent_piece_size: i32 = if model_len <= 512 * 1024 {
        16_384
    } else if model_len <= 4 * 1024 * 1024 {
        65_536
    } else if model_len <= 64 * 1024 * 1024 {
        262_144
    } else {
        1_048_576
    };

    let created = create_torrent(
        &model_path,
        torrent_piece_size,
        true, // pure BEP 52 BitTorrent v2 immutable neural codec swarm
        args.mirror_urls.clone(),
        format!("Raivo Archive Stage B Frozen Integer Neural Codec (.rnlm): {codec_id}"),
    )
    .with_context(|| format!("libtorrent failed packaging '{codec_id}.rnlm'"))?;

    let torrent_path = args.output_dir.join(format!("{codec_id}.rnlm.torrent"));
    fs::write(&torrent_path, &created.torrent_bytes)?;

    let bt2_uri = format_bt2_uri(&normalize_bt2_hash(&created.v2_infohash)?);
    let pin = CodecArtifactPin {
        codec_id: codec_id.clone(),
        codec: CodecKind::NeuralAns,
        language: args.language.trim().to_ascii_lowercase(),
        domain: args.domain.trim().to_ascii_lowercase(),
        artifact_sha256: model.sha256_hex.clone(),
        bt2_infohash: bt2_uri.clone(),
        byte_len: model_len,
        mirror_urls: args.mirror_urls.clone(),
        description: args.description.clone().or_else(|| {
            Some(format!(
                "Stage B bit-exact Int8 RWKV + rANS model (d_model={}, n_layers={}, params={}) trained over {} .rbk books",
                model.config.d_model,
                model.config.n_layers,
                model.config.param_count(),
                samples.len(),
            ))
        }),
    };
    pin.validate()?;

    let pin_path = args.output_dir.join(format!("{codec_id}.pin.json"));
    fs::write(&pin_path, serde_json::to_string_pretty(&pin)? + "\n")?;

    // Benchmark representative books (up to 4 books to keep CLI responsive) comparing
    // plain Zstd vs Stage B metadata-conditioned NeuralAns and verifying bit-exact lossless decode!
    let plain_codec = ZstdSolidCodec { level: 6 };
    let bench_n = samples.len().min(4);
    let mut bench_source_bytes = 0u64;
    let mut bench_rbk_bytes = 0u64;
    let mut bench_plain_zstd_bytes = 0u64;
    let mut bench_neural_bytes = 0u64;
    let mut total_dec_ms = 0.0f64;

    for sample in &samples[..bench_n] {
        bench_source_bytes += sample.source_byte_len;
        bench_rbk_bytes += sample.rbk_bytes.len() as u64;
        let zc = plain_codec.compress(&sample.rbk_bytes)?;
        bench_plain_zstd_bytes += zc.len() as u64;

        let nc = compress_chunked(
            &model,
            &sample.rbk_bytes,
            chunk_size,
            Some(&sample.metadata),
            false,
        )?;
        bench_neural_bytes += nc.len() as u64;

        let t0 = Instant::now();
        let restored = decompress_chunked(
            &model,
            &nc,
            Some(&sample.metadata),
            Some(sample.rbk_bytes.len()),
        )?;
        total_dec_ms += t0.elapsed().as_secs_f64() * 1000.0;
        if restored != sample.rbk_bytes {
            bail!("lossless round-trip check failed for trained Stage B model '{codec_id}'");
        }
    }

    let bpb_zstd = if bench_rbk_bytes > 0 {
        (bench_plain_zstd_bytes as f64 * 8.0) / (bench_rbk_bytes as f64)
    } else {
        0.0
    };
    let bpb_neural = if bench_rbk_bytes > 0 {
        (bench_neural_bytes as f64 * 8.0) / (bench_rbk_bytes as f64)
    } else {
        0.0
    };
    let ratio_vs_source = if bench_neural_bytes > 0 {
        (bench_source_bytes as f64) / (bench_neural_bytes as f64)
    } else {
        0.0
    };
    let avg_decompress_ms = total_dec_ms / (bench_n.max(1) as f64);

    info!(
        codec_id = %codec_id,
        model_bytes = model_len,
        params = model.config.param_count(),
        bpb_zstd = format!("{bpb_zstd:.3}"),
        bpb_neural = format!("{bpb_neural:.3}"),
        "trained frozen Stage B integer NeuralAns model"
    );

    let report = serde_json::json!({
        "codec_id": codec_id,
        "codec": "neural_ans",
        "language": pin.language,
        "domain": pin.domain,
        "model_path": model_path.to_string_lossy(),
        "torrent_path": torrent_path.to_string_lossy(),
        "pin_json_path": pin_path.to_string_lossy(),
        "artifact_sha256": pin.artifact_sha256,
        "bt2_infohash": bt2_uri,
        "model_byte_len": model_len,
        "param_count": model.config.param_count(),
        "d_model": model.config.d_model,
        "d_ffn": model.config.d_ffn,
        "n_layers": model.config.n_layers,
        "chunk_size": chunk_size,
        "books_trained": samples.len(),
        "books_skipped": skipped,
        "benchmark": {
            "books_benchmarked": bench_n,
            "source_bytes": bench_source_bytes,
            "raw_rbk_bytes": bench_rbk_bytes,
            "plain_zstd_bytes": bench_plain_zstd_bytes,
            "neural_ans_bytes": bench_neural_bytes,
            "zstd_bits_per_byte": (bpb_zstd * 1000.0).round() / 1000.0,
            "neural_ans_bits_per_byte": (bpb_neural * 1000.0).round() / 1000.0,
            "ratio_vs_source": (ratio_vs_source * 100.0).round() / 100.0,
            "avg_decompress_ms": (avg_decompress_ms * 100.0).round() / 100.0,
        },
        "pin": pin,
    });

    let report_path = args.output_dir.join(format!("{codec_id}.report.json"));
    fs::write(&report_path, serde_json::to_string_pretty(&report)? + "\n")?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn is_rbk_file(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("rbk"))
        .unwrap_or(false)
}
