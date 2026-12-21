//! `ZstdDictV1` — Per-shard domain dictionary trainer for canonical `.rpk` solid packs.
//!
//! Trains a compact domain dictionary (`16 KiB – 112 KiB`, default `64 KiB`) over
//! representative slices of canonical CBOR `.rbk` books in a shard (e.g. `stem-en`,
//! `prose-ru`, `literature-fr`). Stored once in Piece 0 of the `.rpk` file and cached by
//! SHA-256 digest, it captures recurring CBOR AST keys, metadata fields, domain vocabulary,
//! and typographic syntax across thousands of books.

use sha2::{Digest, Sha256};
use tracing::debug;

/// Minimum number of training sample slices required by `zstd::dict::from_samples`.
const MIN_DICT_SAMPLES: usize = 8;
/// Target slice size (`4 KiB`) when chunking books into training samples.
const SAMPLE_SLICE_LEN: usize = 4_096;
/// Cap total training sample bytes (`16 MiB`) so dictionary training stays fast (< 1s).
const MAX_TOTAL_SAMPLE_BYTES: usize = 16 * 1024 * 1024;
/// Minimum dictionary size (`4 KiB`) below which plain solid Zstd is preferable.
const MIN_DICT_BYTES: usize = 4_096;

/// Default Stage A immutable global dictionary target (`2 MiB`, within the `1–4 MiB` sweet spot).
pub const DEFAULT_IMMUTABLE_DICT_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound for Stage A immutable global Zstd dictionaries (`4 MiB`).
pub const MAX_IMMUTABLE_DICT_BYTES: usize = 4 * 1024 * 1024;

const IMMUTABLE_SAMPLE_SLICE_LEN: usize = 8_192;
const MAX_IMMUTABLE_SAMPLE_BYTES: usize = 64 * 1024 * 1024;

/// Trained Zstd domain dictionary plus its SHA-256 identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainedDictionary {
    pub sha256: [u8; 32],
    pub sha256_hex: String,
    pub bytes: Vec<u8>,
}

/// Trains a `ZstdDictV1` per-shard inline dictionary (typically `16–64 KiB` fitting in Piece 0).
///
/// Returns `None` cleanly if the corpus slice is too small for dictionary training
/// (caller seamlessly falls back to self-contained solid Zstd `CompressionFlag::ZipZstd`).
pub fn train_domain_dictionary(payloads: &[&[u8]], max_dict_bytes: usize) -> Option<TrainedDictionary> {
    train_dict_with_params(payloads, max_dict_bytes, SAMPLE_SLICE_LEN, MAX_TOTAL_SAMPLE_BYTES)
}

/// Trains a Stage A immutable global per-language / per-domain Zstandard dictionary
/// (e.g. `raivo-dict-en-prose-v1`, `raivo-dict-en-stem-v1`, typically `1–4 MiB`) over canonical
/// `.rbk` ASTs, intended to be pinned once inside `RootManifestPayload.codec_artifacts`.
pub fn train_immutable_domain_dictionary(
    payloads: &[&[u8]],
    target_dict_bytes: usize,
) -> Option<TrainedDictionary> {
    let clamped = target_dict_bytes.clamp(MIN_DICT_BYTES, MAX_IMMUTABLE_DICT_BYTES);
    train_dict_with_params(
        payloads,
        clamped,
        IMMUTABLE_SAMPLE_SLICE_LEN,
        MAX_IMMUTABLE_SAMPLE_BYTES,
    )
}

fn train_dict_with_params(
    payloads: &[&[u8]],
    max_dict_bytes: usize,
    slice_len: usize,
    max_total_sample_bytes: usize,
) -> Option<TrainedDictionary> {
    if max_dict_bytes < MIN_DICT_BYTES || payloads.is_empty() {
        return None;
    }

    let mut samples: Vec<&[u8]> = Vec::new();
    let mut total_sample_bytes = 0usize;

    'outer: for payload in payloads {
        if payload.len() < 64 {
            continue;
        }
        // Deterministically slice payloads into representative windows up to `max_total_sample_bytes`
        for chunk in payload.chunks(slice_len) {
            if chunk.len() < 64 {
                continue;
            }
            samples.push(chunk);
            total_sample_bytes += chunk.len();
            if total_sample_bytes >= max_total_sample_bytes {
                break 'outer;
            }
        }
    }

    if samples.len() < MIN_DICT_SAMPLES || total_sample_bytes < max_dict_bytes.min(8 * 1024) {
        debug!(
            sample_count = samples.len(),
            total_sample_bytes,
            "corpus slice too small for Zstd dictionary training; using plain solid Zstd"
        );
        return None;
    }

    // Scale dictionary size sensibly relative to total sample volume so small corpora still train cleanly
    let effective_dict_size = max_dict_bytes.min((total_sample_bytes / 4).max(MIN_DICT_BYTES));
    if effective_dict_size < MIN_DICT_BYTES {
        return None;
    }

    match zstd::dict::from_samples(&samples, effective_dict_size) {
        Ok(dict_bytes) if dict_bytes.len() >= 256 => {
            let sha256: [u8; 32] = Sha256::digest(&dict_bytes).into();
            let sha256_hex = hex::encode(sha256);
            debug!(
                dict_bytes = dict_bytes.len(),
                samples = samples.len(),
                dict_sha256 = %sha256_hex,
                "trained ZstdDictV1 domain dictionary"
            );
            Some(TrainedDictionary {
                sha256,
                sha256_hex,
                bytes: dict_bytes,
            })
        }
        Ok(_) => None,
        Err(err) => {
            debug!(error = %err, "zstd dictionary training declined; falling back to plain solid Zstd");
            None
        }
    }
}
