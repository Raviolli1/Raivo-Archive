//! `core-distiller train-dict` — Trains an immutable Stage A per-language / per-domain
//! Zstandard dictionary (e.g. `raivo-dict-en-prose-v1`, `raivo-dict-en-stem-v1`, `1–4 MiB`)
//! over canonical `.rbk` ASTs, packages it as a standalone BitTorrent v2 (`BEP 52`) `.torrent`,
//! emits an exact [`manifest::CodecArtifactPin`] JSON ready for `curator-cli init-manifest --codec-pin`,
//! and measures compression ratios + sub-millisecond decompression latency.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use canonical_ir::{decode_rbook, encode_rbook, ingest_book_file};
use corpus_pack::{
    canonical_dict_codec_id, train_immutable_domain_dictionary, write_dictionary_file,
    CorpusCodec, ZstdDictCodec, ZstdSolidCodec, MAX_IMMUTABLE_DICT_BYTES,
};
use libtorrent_bridge::create_torrent;
use manifest::{format_bt2_uri, normalize_bt2_hash, CodecArtifactPin, CodecKind};
use tracing::{info, warn};
use walkdir::WalkDir;

use crate::rpk_distill::is_supported_canonical_input;

/// Configuration parameters for `core-distiller train-dict`.
pub struct TrainDictArgs {
    pub input_dir: PathBuf,
    pub output_dir: PathBuf,
    pub language: String,
    pub domain: String,
    pub dict_version: u32,
    pub codec_id: Option<String>,
    pub max_dict_bytes: usize,
    pub zstd_level: i32,
    pub mirror_urls: Vec<String>,
    pub description: Option<String>,
    pub skip_missing: bool,
}

/// Executes Stage A immutable dictionary training, BitTorrent v2 `.torrent` packaging,
/// `CodecArtifactPin` JSON emission, and compression/latency benchmarking.
pub fn run_train_dict(args: &TrainDictArgs) -> Result<()> {
    if !args.input_dir.is_dir() {
        bail!("--input-dir '{}' is not a directory", args.input_dir.display());
    }
    if args.max_dict_bytes < 4_096 || args.max_dict_bytes > MAX_IMMUTABLE_DICT_BYTES {
        bail!(
            "--max-dict-bytes must be in 4096..={} bytes (got {})",
            MAX_IMMUTABLE_DICT_BYTES,
            args.max_dict_bytes
        );
    }

    let codec_id = args.codec_id.clone().unwrap_or_else(|| {
        canonical_dict_codec_id(&args.language, &args.domain, args.dict_version)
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

    let mut rbk_payloads: Vec<Vec<u8>> = Vec::new();
    let mut total_source_bytes = 0u64;
    let mut skipped = 0usize;

    for path in files {
        if is_rbk_file(&path) {
            match fs::read(&path).and_then(|bytes| {
                let book = decode_rbook(&bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                Ok((bytes, book.provenance.source_byte_len))
            }) {
                Ok((bytes, src_len)) => {
                    total_source_bytes += src_len.max(bytes.len() as u64);
                    rbk_payloads.push(bytes);
                }
                Err(err) if args.skip_missing => {
                    warn!(path = %path.display(), error = %err, "skipping unreadable .rbk file");
                    skipped += 1;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed reading .rbk file '{}'", path.display()));
                }
            }
        } else {
            match ingest_book_file(&path, None, None) {
                Ok(ingested) => {
                    let src_len = ingested.book.provenance.source_byte_len;
                    let rbk_bytes = encode_rbook(&ingested.book)?;
                    total_source_bytes += src_len;
                    rbk_payloads.push(rbk_bytes);
                }
                Err(err) if args.skip_missing => {
                    warn!(path = %path.display(), error = %err, "skipping unreadable book during train-dict");
                    skipped += 1;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed ingesting '{}' for train-dict", path.display())
                    });
                }
            }
        }
    }

    if rbk_payloads.is_empty() {
        bail!(
            "train-dict found 0 valid books under '{}' (skipped: {skipped})",
            args.input_dir.display()
        );
    }

    let slices: Vec<&[u8]> = rbk_payloads.iter().map(Vec::as_slice).collect();
    let trained = train_immutable_domain_dictionary(&slices, args.max_dict_bytes).ok_or_else(
        || {
            anyhow::anyhow!(
                "training corpus too small for Zstd dictionary training ({} books, {} total .rbk bytes)",
                rbk_payloads.len(),
                rbk_payloads.iter().map(Vec::len).sum::<usize>()
            )
        },
    )?;

    let dict_path = args.output_dir.join(format!("{codec_id}.zdict"));
    write_dictionary_file(&dict_path, &trained.bytes)?;

    // Choose a clean power-of-two BEP 52 piece length appropriate for 1–4 MiB dictionaries
    let dict_len = trained.bytes.len() as u64;
    let torrent_piece_size: i32 = if dict_len <= 256 * 1024 {
        16_384
    } else if dict_len <= 1024 * 1024 {
        32_768
    } else {
        65_536
    };

    let created = create_torrent(
        &dict_path,
        torrent_piece_size,
        true, // pure BEP 52 BitTorrent v2 immutable artifact swarm
        args.mirror_urls.clone(),
        format!("Raivo Archive Stage A Immutable Codec Dictionary: {codec_id}"),
    )
    .with_context(|| format!("libtorrent failed packaging '{codec_id}.zdict'"))?;

    let torrent_path = args.output_dir.join(format!("{codec_id}.zdict.torrent"));
    fs::write(&torrent_path, &created.torrent_bytes)?;

    let bt2_uri = format_bt2_uri(&normalize_bt2_hash(&created.v2_infohash)?);
    let pin = CodecArtifactPin {
        codec_id: codec_id.clone(),
        codec: CodecKind::ZstdDict,
        language: args.language.trim().to_ascii_lowercase(),
        domain: args.domain.trim().to_ascii_lowercase(),
        artifact_sha256: trained.sha256_hex.clone(),
        bt2_infohash: bt2_uri.clone(),
        byte_len: dict_len,
        mirror_urls: args.mirror_urls.clone(),
        description: args.description.clone().or_else(|| {
            Some(format!(
                "Stage A immutable Zstd dictionary trained over {} canonical .rbk books ({}/{})",
                rbk_payloads.len(),
                args.language.trim().to_ascii_lowercase(),
                args.domain.trim().to_ascii_lowercase(),
            ))
        }),
    };
    pin.validate()?;

    let pin_path = args.output_dir.join(format!("{codec_id}.pin.json"));
    fs::write(&pin_path, serde_json::to_string_pretty(&pin)? + "\n")?;

    // Benchmark plain solid Zstd vs Stage A ZstdDict + exact per-book decompression latency
    let plain_codec = ZstdSolidCodec {
        level: args.zstd_level.clamp(1, 19),
    };
    let dict_codec = ZstdDictCodec::from_verified_bytes(
        &codec_id,
        &pin.language,
        &pin.domain,
        &trained.sha256_hex,
        trained.bytes,
        args.zstd_level,
    )?;

    let mut total_raw_rbk_bytes = 0u64;
    let mut total_plain_zstd_bytes = 0u64;
    let mut total_dict_zstd_bytes = 0u64;
    let mut total_decompress_ns = 0u128;
    let mut max_decompress_ns = 0u128;

    for rbk in &rbk_payloads {
        total_raw_rbk_bytes += rbk.len() as u64;
        let plain_c = plain_codec.compress(rbk)?;
        let dict_c = dict_codec.compress(rbk)?;
        total_plain_zstd_bytes += plain_c.len() as u64;
        total_dict_zstd_bytes += dict_c.len() as u64;

        let t0 = Instant::now();
        let restored = dict_codec.decompress(&dict_c, rbk.len())?;
        let elapsed_ns = t0.elapsed().as_nanos();
        if restored != *rbk {
            bail!("lossless round-trip verification failed for trained dictionary '{codec_id}'");
        }
        total_decompress_ns += elapsed_ns;
        max_decompress_ns = max_decompress_ns.max(elapsed_ns);
    }

    let n = rbk_payloads.len() as f64;
    let avg_decompress_us = (total_decompress_ns as f64) / n / 1_000.0;
    let max_decompress_us = (max_decompress_ns as f64) / 1_000.0;
    let ratio_vs_source = if total_dict_zstd_bytes > 0 {
        (total_source_bytes as f64) / (total_dict_zstd_bytes as f64)
    } else {
        0.0
    };
    let ratio_vs_rbk = if total_dict_zstd_bytes > 0 {
        (total_raw_rbk_bytes as f64) / (total_dict_zstd_bytes as f64)
    } else {
        0.0
    };
    let gain_over_plain_zstd_pct = if total_plain_zstd_bytes > 0 {
        (1.0 - (total_dict_zstd_bytes as f64) / (total_plain_zstd_bytes as f64)) * 100.0
    } else {
        0.0
    };

    info!(
        codec_id = %codec_id,
        dict_bytes = dict_len,
        books = rbk_payloads.len(),
        avg_decompress_us = format!("{avg_decompress_us:.1}"),
        gain_over_plain_pct = format!("{gain_over_plain_zstd_pct:.2}"),
        "trained immutable Stage A Zstd dictionary"
    );

    let report = serde_json::json!({
        "codec_id": codec_id,
        "codec": "zstd_dict",
        "language": pin.language,
        "domain": pin.domain,
        "dict_path": dict_path.to_string_lossy(),
        "torrent_path": torrent_path.to_string_lossy(),
        "pin_json_path": pin_path.to_string_lossy(),
        "artifact_sha256": pin.artifact_sha256,
        "bt2_infohash": bt2_uri,
        "dict_byte_len": dict_len,
        "books_trained": rbk_payloads.len(),
        "books_skipped": skipped,
        "benchmark": {
            "total_source_bytes": total_source_bytes,
            "total_raw_rbk_bytes": total_raw_rbk_bytes,
            "total_plain_zstd_bytes": total_plain_zstd_bytes,
            "total_dict_zstd_bytes": total_dict_zstd_bytes,
            "ratio_vs_source": (ratio_vs_source * 100.0).round() / 100.0,
            "ratio_vs_rbk": (ratio_vs_rbk * 100.0).round() / 100.0,
            "gain_over_plain_zstd_pct": (gain_over_plain_zstd_pct * 100.0).round() / 100.0,
            "avg_book_dict_bytes": (total_dict_zstd_bytes as f64 / n).round() as u64,
            "avg_decompress_us": (avg_decompress_us * 10.0).round() / 10.0,
            "max_decompress_us": (max_decompress_us * 10.0).round() / 10.0,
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
