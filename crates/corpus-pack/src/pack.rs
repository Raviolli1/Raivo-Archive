//! Piece-Aligned Seekable Solid Pack (`.rpk`) builder, locality sorter, intra-frame
//! edition-delta coder, and $O(1)$ random-access reader.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use archive_schema::{CompressionFlag, MultiHasher};
use canonical_ir::{
    apply_edition_delta, cluster_work_families_with_fingerprints, compute_edition_delta,
    decode_edition_delta, decode_rbook, encode_edition_delta, encode_rbook, CanonicalBook,
    WorkFingerprint,
};
use container_index::rpk::{
    RPF_DIR_ENTRY_LEN, RPK_ENTRY_KIND_EDITION_DELTA, RPK_ENTRY_KIND_FULL_RBK,
    RPK_FLAG_EXTERNAL_CODEC_DICT, RPK_FLAG_EXTERNAL_NEURAL_MODEL, RPK_FLAG_HAS_ZSTD_DICT,
    RPK_SCHEMA_VERSION,
};
use container_index::{
    decode_rpk_frame_entry_with_custom_codec, read_rpk_dictionary, scan_rpk, RpfFrameHeader,
    RpkBookEntry, RpkDecodedEntry, RpkError, RpkFooterIndex, RpkFrameMeta, RpkHeader,
    RpkPackStats, RpkTrailer, RPF_HEADER_LEN, RPK_HEADER_LEN,
};
use neural_codec::{
    compress_chunked, compress_rns2_chunks_with_prompts, decompress_chunked, ConditioningMetadata,
    RnlmModel, DEFAULT_NEURAL_CHUNK_BYTES, MAX_NEURAL_CHUNK_BYTES, MIN_NEURAL_CHUNK_BYTES,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::codec::CodecRegistry;
use crate::dict::{train_domain_dictionary, TrainedDictionary};
use crate::error::CorpusPackError;

/// Default BitTorrent piece alignment (`512 KiB`) for `.rpk` seekable solid frames.
pub const DEFAULT_RPK_PIECE_LENGTH: u32 = 512 * 1024;
/// Default maximum books per solid frame (`16`, targeting 4–16 books per 256 KiB–2 MiB piece).
pub const DEFAULT_MAX_BOOKS_PER_FRAME: usize = 16;
/// Default inline Zstd dictionary size (`64 KiB`) stored in Piece 0 when no external dict is pinned.
pub const DEFAULT_MAX_DICT_BYTES: usize = 64 * 1024;

/// Controls whether Stage B `NeuralAns` frames automatically fall back to `ZipZstd` / `ZstdDict`
/// when a pathological solid frame (e.g., dense random or numeric tables) compresses smaller with Zstd.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeuralFallbackPolicy {
    /// Automatic: enabled for `RNLM2` (`model.version() >= 2`), disabled for legacy `RNLM1`
    /// (`model.version() == 1`) so legacy Stage B fixtures remain 100% backwards-compatible.
    #[default]
    Auto,
    /// Always compare every `NeuralAns` frame against Zstd (`ZipZstd` + optional `ZstdDict`) and
    /// emit whichever is strictly smaller.
    Always,
    /// Never fall back — always emit `CompressionFlag::NeuralAns` (useful for testing synthetic
    /// untrained `RNLM2` weights or forcing strict neural encoding).
    Never,
}

impl NeuralFallbackPolicy {
    #[inline]
    pub fn should_fallback(self, model: &RnlmModel) -> bool {
        match self {
            Self::Auto => model.version() >= 2,
            Self::Always => true,
            Self::Never => false,
        }
    }
}

/// External immutable Stage A dictionary (e.g. `raivo-dict-en-prose-v1`, `1–4 MiB`) pinned in
/// `RootManifestPayload.codec_artifacts` and referenced by `dict_sha256` with zero per-shard duplication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalCodecDict {
    pub codec_id: String,
    pub dict_bytes: Vec<u8>,
}

/// External immutable Stage B frozen integer RWKV model (`.rnlm`, e.g. `raivo-rwkv-int8-en-prose-v1`)
/// pinned in `RootManifestPayload.codec_artifacts` and referenced by `model_sha256` with zero duplication.
#[derive(Debug, Clone)]
pub struct ExternalNeuralCodec {
    pub codec_id: String,
    pub model: Arc<RnlmModel>,
    /// Independent chapter-chunk size in bytes (`8–32 KiB`, default `16 KiB`).
    pub chunk_size: usize,
}

impl ExternalNeuralCodec {
    pub fn new(codec_id: impl Into<String>, model: Arc<RnlmModel>) -> Self {
        Self {
            codec_id: codec_id.into(),
            model,
            chunk_size: DEFAULT_NEURAL_CHUNK_BYTES,
        }
    }
}

/// Configuration knobs for building a piece-aligned seekable solid `.rpk` pack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpkBuildOptions {
    /// Human-readable shard name stored inside the `.rpk` footer index.
    pub shard_name: String,
    /// BitTorrent piece length in bytes (e.g. `262_144`..`2_097_152`, or `0` to disable piece padding).
    pub piece_length: u32,
    /// Target number of BitTorrent pieces per solid frame (default `1` so every single-book slice is 1 piece!).
    pub target_frame_pieces: u32,
    /// Maximum books grouped into a single solid frame (default `16`).
    pub max_books_per_frame: usize,
    /// Zstd compression level (`1..=19`, default `6`).
    pub zstd_level: i32,
    /// Train and embed a per-shard inline `ZstdDictV1` dictionary in Piece 0 when no external codec is pinned.
    pub use_zstd_dict: bool,
    /// Maximum inline Piece 0 dictionary size in bytes (automatically clamped to `piece_length - 64`).
    pub max_dict_bytes: usize,
    /// Optional external pinned Stage A dictionary (`raivo-dict-en-prose-v1`, `1–4 MiB`).
    /// When set, frames compress with this dictionary and store its `dict_sha256` while keeping
    /// `RpkHeader.dict_len = 0` so the 1–4 MiB dictionary is never repeated across shards!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_dict: Option<ExternalCodecDict>,
    /// Optional external pinned Stage B frozen integer RWKV neural codec (`.rnlm`).
    /// When set, takes precedence over `external_dict` and encodes frames with `CompressionFlag::NeuralAns`
    /// conditioned on canonical book metadata while keeping `RpkHeader.dict_len = 0`!
    #[serde(skip)]
    pub external_neural: Option<ExternalNeuralCodec>,
    /// Enable intra-frame "Git for Books" structural `EditionDelta` coding for sibling editions.
    pub enable_edition_deltas: bool,
}

impl Default for RpkBuildOptions {
    fn default() -> Self {
        Self {
            shard_name: "raivo-shard-0001".into(),
            piece_length: DEFAULT_RPK_PIECE_LENGTH,
            target_frame_pieces: 1,
            max_books_per_frame: DEFAULT_MAX_BOOKS_PER_FRAME,
            zstd_level: 6,
            use_zstd_dict: true,
            max_dict_bytes: DEFAULT_MAX_DICT_BYTES,
            external_dict: None,
            external_neural: None,
            enable_edition_deltas: true,
        }
    }
}

/// Summary report returned after building a `.rpk` pack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpkBuildReport {
    pub index: RpkFooterIndex,
    pub dictionary_bytes: Option<Vec<u8>>,
}

struct PreparedBook {
    book: CanonicalBook,
    rbk_bytes: Vec<u8>,
    edition_id_raw: [u8; 32],
    rbk_crc32: u32,
    rbk_sha256: String,
    rbk_md5: String,
    rbk_bt2_merkle_root: Option<String>,
    simhash: u64,
    effective_family: String,
    is_family_base: bool,
    sort_lang: String,
    sort_domain: String,
    sort_author: String,
}

struct PendingFrameEntry {
    book_idx: usize,
    entry_kind: u8,
    base_entry_idx: u16,
    base_edition_id: Option<String>,
    payload: Vec<u8>,
    is_backfilled: bool,
}

/// Builds a piece-aligned seekable solid `.rpk` file on disk from a collection of [`CanonicalBook`]s
/// using [`NeuralFallbackPolicy::Auto`].
pub fn build_rpk_file(
    output_path: &Path,
    books: Vec<CanonicalBook>,
    opts: &RpkBuildOptions,
) -> Result<RpkBuildReport, CorpusPackError> {
    build_rpk_file_with_policy(output_path, books, opts, NeuralFallbackPolicy::Auto)
}

/// Builds a piece-aligned seekable solid `.rpk` file on disk with an explicit [`NeuralFallbackPolicy`].
pub fn build_rpk_file_with_policy(
    output_path: &Path,
    books: Vec<CanonicalBook>,
    opts: &RpkBuildOptions,
    fallback_policy: NeuralFallbackPolicy,
) -> Result<RpkBuildReport, CorpusPackError> {
    let (bytes, report) = build_rpk_bytes_with_policy(books, opts, fallback_policy)?;
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = output_path.with_extension("rpk.tmp");
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, output_path)?;
    Ok(report)
}

/// Builds a piece-aligned seekable solid `.rpk` byte buffer in memory from a collection of [`CanonicalBook`]s
/// using [`NeuralFallbackPolicy::Auto`].
pub fn build_rpk_bytes(
    books: Vec<CanonicalBook>,
    opts: &RpkBuildOptions,
) -> Result<(Vec<u8>, RpkBuildReport), CorpusPackError> {
    build_rpk_bytes_with_policy(books, opts, NeuralFallbackPolicy::Auto)
}

/// Builds a piece-aligned seekable solid `.rpk` byte buffer in memory with an explicit [`NeuralFallbackPolicy`].
pub fn build_rpk_bytes_with_policy(
    mut books: Vec<CanonicalBook>,
    opts: &RpkBuildOptions,
    fallback_policy: NeuralFallbackPolicy,
) -> Result<(Vec<u8>, RpkBuildReport), CorpusPackError> {
    if books.is_empty() {
        return Err(CorpusPackError::InvalidConfig(
            "cannot build .rpk pack from 0 books".into(),
        ));
    }
    if opts.max_books_per_frame == 0 || opts.max_books_per_frame > u16::MAX as usize {
        return Err(CorpusPackError::InvalidConfig(format!(
            "max_books_per_frame must be in 1..={}",
            u16::MAX
        )));
    }
    if opts.piece_length > 0 && opts.piece_length < 16_384 {
        return Err(CorpusPackError::InvalidConfig(format!(
            "piece_length {} is below BitTorrent 16 KiB minimum",
            opts.piece_length
        )));
    }

    // 1. Ensure every book has a finalized deterministic edition_id
    for book in &mut books {
        if book.edition_id.trim().is_empty() {
            book.finalize_edition_id()?;
        }
    }

    // 2. Compute deterministic fingerprints once and cluster work families
    let fps: Vec<WorkFingerprint> = books.iter().map(WorkFingerprint::from_book).collect();
    let mut family_by_idx: Vec<String> = books.iter().map(|b| b.work_cluster_id.clone()).collect();
    let mut is_base_by_idx: Vec<bool> = vec![true; books.len()];

    if opts.enable_edition_deltas {
        // First link by MinHash/SimHash content similarity reusing precomputed fingerprints
        let content_clusters = cluster_work_families_with_fingerprints(&books, &fps);
        for cluster in content_clusters {
            let fam_key = books[cluster.base_index].work_cluster_id.clone();
            family_by_idx[cluster.base_index] = fam_key.clone();
            for delta_idx in cluster.delta_indices {
                family_by_idx[delta_idx] = fam_key.clone();
            }
        }
        // Now elect the single best base edition within each effective family
        let mut by_family: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, fam) in family_by_idx.iter().enumerate() {
            by_family.entry(fam.clone()).or_default().push(i);
        }
        for mut members in by_family.into_values() {
            if members.len() <= 1 {
                continue;
            }
            members.sort_by(|&a, &b| {
                books[b]
                    .provenance
                    .overall_confidence
                    .cmp(&books[a].provenance.overall_confidence)
                    .then_with(|| fps[b].word_count.cmp(&fps[a].word_count))
                    .then_with(|| books[a].edition_id.cmp(&books[b].edition_id))
            });
            is_base_by_idx[members[0]] = true;
            for &m in &members[1..] {
                is_base_by_idx[m] = false;
            }
        }
    }

    // 3. Encode standalone `.rbk` bytes, compute hashes & SimHash, and sort for locality:
    //    `(language, domain, author, work_cluster_id/family, is_delta_rank, simhash, edition_id)`
    let mut prepared: Vec<PreparedBook> = Vec::with_capacity(books.len());
    for (idx, book) in books.into_iter().enumerate() {
        let rbk_bytes = encode_rbook(&book)?;
        let rbk_crc32 = crc32fast::hash(&rbk_bytes);
        let mut mh = MultiHasher::new();
        mh.update(&rbk_bytes);
        let digests = mh.finalize();
        let simhash = fps[idx].simhash;

        let mut edition_id_raw = [0u8; 32];
        if let Ok(decoded_id) = hex::decode(&book.edition_id) {
            if decoded_id.len() == 32 {
                edition_id_raw.copy_from_slice(&decoded_id);
            } else {
                edition_id_raw = digests.sha256;
            }
        } else {
            edition_id_raw = digests.sha256;
        }

        let sort_lang = book
            .metadata
            .language
            .as_deref()
            .unwrap_or("und")
            .to_ascii_lowercase();
        let sort_domain = book
            .metadata
            .domain
            .as_deref()
            .or_else(|| book.metadata.subjects.first().map(String::as_str))
            .unwrap_or(if book.metadata.is_stem { "stem" } else { "prose" })
            .to_ascii_lowercase();
        let sort_author = book
            .metadata
            .authors
            .first()
            .map(|a| a.to_ascii_lowercase())
            .unwrap_or_default();

        prepared.push(PreparedBook {
            book,
            rbk_bytes,
            edition_id_raw,
            rbk_crc32,
            rbk_sha256: digests.sha256_hex(),
            rbk_md5: digests.md5_hex(),
            rbk_bt2_merkle_root: digests.bt2_merkle_root_hex(),
            simhash,
            effective_family: family_by_idx[idx].clone(),
            is_family_base: is_base_by_idx[idx],
            sort_lang,
            sort_domain,
            sort_author,
        });
    }

    prepared.sort_by(|a, b| {
        a.sort_lang
            .cmp(&b.sort_lang)
            .then_with(|| a.sort_domain.cmp(&b.sort_domain))
            .then_with(|| a.sort_author.cmp(&b.sort_author))
            .then_with(|| a.effective_family.cmp(&b.effective_family))
            // Base edition strictly precedes sibling delta editions inside the same family
            .then_with(|| (!a.is_family_base).cmp(&(!b.is_family_base)))
            .then_with(|| a.simhash.cmp(&b.simhash))
            .then_with(|| a.book.edition_id.cmp(&b.book.edition_id))
    });

    // 4. Resolve Stage B external neural codec OR Stage A external pinned dictionary OR inline Piece 0 dict
    let external_neural = opts.external_neural.as_ref();
    if let Some(neural) = external_neural {
        if neural.codec_id.trim().is_empty() {
            return Err(CorpusPackError::InvalidConfig(
                "external_neural.codec_id cannot be empty".into(),
            ));
        }
    }

    let (trained_dict, is_external_dict, external_codec_id): (
        Option<TrainedDictionary>,
        bool,
        Option<String>,
    ) = if let Some(neural) = external_neural {
        let fallback_dict = if let Some(ref ext) = opts.external_dict {
            if ext.dict_bytes.is_empty() {
                return Err(CorpusPackError::InvalidConfig(
                    "external_dict.dict_bytes cannot be empty".into(),
                ));
            }
            if ext.codec_id.trim().is_empty() {
                return Err(CorpusPackError::InvalidConfig(
                    "external_dict.codec_id cannot be empty".into(),
                ));
            }
            let sha256: [u8; 32] = Sha256::digest(&ext.dict_bytes).into();
            let sha256_hex = hex::encode(sha256);
            Some(TrainedDictionary {
                sha256,
                sha256_hex,
                bytes: ext.dict_bytes.clone(),
            })
        } else {
            None
        };
        (fallback_dict, true, Some(neural.codec_id.clone()))
    } else if let Some(ref ext) = opts.external_dict {
        if ext.dict_bytes.is_empty() {
            return Err(CorpusPackError::InvalidConfig(
                "external_dict.dict_bytes cannot be empty".into(),
            ));
        }
        if ext.codec_id.trim().is_empty() {
            return Err(CorpusPackError::InvalidConfig(
                "external_dict.codec_id cannot be empty".into(),
            ));
        }
        let sha256: [u8; 32] = Sha256::digest(&ext.dict_bytes).into();
        let sha256_hex = hex::encode(sha256);
        (
            Some(TrainedDictionary {
                sha256,
                sha256_hex,
                bytes: ext.dict_bytes.clone(),
            }),
            true,
            Some(ext.codec_id.clone()),
        )
    } else if opts.use_zstd_dict {
        let max_dict = if opts.piece_length > 0 {
            opts.max_dict_bytes
                .min((opts.piece_length as usize).saturating_sub(RPK_HEADER_LEN))
        } else {
            opts.max_dict_bytes
        };
        let slices: Vec<&[u8]> = prepared.iter().map(|p| p.rbk_bytes.as_slice()).collect();
        (train_domain_dictionary(&slices, max_dict), false, None)
    } else {
        (None, false, None)
    };

    // 5. Write 64-byte `RPK1` header + optional Piece 0 inline dictionary + align to piece boundary
    let mut out = Vec::with_capacity(
        prepared.iter().map(|p| p.rbk_bytes.len()).sum::<usize>() / 2 + 65_536,
    );
    let (dict_len, dict_sha256, dict_sha256_hex_opt, flags, dict_offset) =
        if let Some(neural) = external_neural {
            (
                0u32,
                neural.model.sha256,
                Some(neural.model.sha256_hex.clone()),
                RPK_FLAG_EXTERNAL_NEURAL_MODEL,
                0u64,
            )
        } else {
            match &trained_dict {
                Some(d) if is_external_dict => (
                    0u32,
                    d.sha256,
                    Some(d.sha256_hex.clone()),
                    RPK_FLAG_EXTERNAL_CODEC_DICT,
                    0u64,
                ),
                Some(d) => (
                    d.bytes.len() as u32,
                    d.sha256,
                    Some(d.sha256_hex.clone()),
                    RPK_FLAG_HAS_ZSTD_DICT,
                    RPK_HEADER_LEN as u64,
                ),
                None => (0u32, [0u8; 32], None, 0u32, 0u64),
            }
        };

    let header = RpkHeader {
        schema_version: RPK_SCHEMA_VERSION,
        piece_length: opts.piece_length,
        flags,
        dict_len,
        dict_sha256,
    };
    out.extend_from_slice(&header.encode());
    if !is_external_dict {
        if let Some(ref d) = trained_dict {
            out.extend_from_slice(&d.bytes);
        }
    }

    let mut total_alignment_pad_bytes = 0u64;
    if opts.piece_length > 0 {
        total_alignment_pad_bytes += pad_to_piece_boundary(&mut out, opts.piece_length);
    }

    // 6. Pack locality-sorted books into piece-aligned seekable solid frames (with intra-frame deltas)
    let target_frame_bytes: usize = if opts.piece_length > 0 {
        (opts.piece_length as usize).saturating_mul(opts.target_frame_pieces.max(1) as usize)
    } else {
        512 * 1024
    };

    let mut frames_meta: Vec<RpkFrameMeta> = Vec::new();
    let mut books_index: Vec<RpkBookEntry> = Vec::with_capacity(prepared.len());
    let mut stats = RpkPackStats {
        book_count: prepared.len() as u32,
        dict_bytes: dict_len,
        ..Default::default()
    };

    // Precompute contiguous work-family run lengths and total family counts so multi-edition
    // families are never split or reordered by lookahead backfill.
    let mut family_total_count: HashMap<&str, usize> = HashMap::with_capacity(prepared.len());
    for p in &prepared {
        *family_total_count
            .entry(p.effective_family.as_str())
            .or_insert(0) += 1;
    }
    let is_standalone: Vec<bool> = prepared
        .iter()
        .map(|p| family_total_count.get(p.effective_family.as_str()).copied().unwrap_or(1) == 1)
        .collect();
    let mut family_run_len = vec![1usize; prepared.len()];
    for i in (0..prepared.len()).rev() {
        if i + 1 < prepared.len() && prepared[i].effective_family == prepared[i + 1].effective_family
        {
            family_run_len[i] = family_run_len[i + 1] + 1;
        }
    }

    // Reusable Zstd level-1 compressor for fast frame-fit probing plus an optional exact-level
    // tie-breaker for borderline candidates (`budget < l1_wire <= 1.25 * budget`).
    let mut probe_compressor: zstd::bulk::Compressor<'_> = match trained_dict.as_ref() {
        Some(d) if external_neural.is_none() => zstd::bulk::Compressor::with_dictionary(1, &d.bytes)?,
        _ => zstd::bulk::Compressor::new(1)?,
    };
    let exact_level = opts.zstd_level.clamp(1, 19);
    let mut exact_compressor: Option<zstd::bulk::Compressor<'_>> =
        if external_neural.is_none() && exact_level > 1 {
            Some(match trained_dict.as_ref() {
                Some(d) => zstd::bulk::Compressor::with_dictionary(exact_level, &d.bytes)?,
                None => zstd::bulk::Compressor::new(exact_level)?,
            })
        } else {
            None
        };

    let probe_frame_fit = |raw_solid: &[u8],
                           budget: usize,
                           probe_compressor: &mut zstd::bulk::Compressor<'_>,
                           exact_compressor: &mut Option<zstd::bulk::Compressor<'_>>|
     -> Result<(bool, usize), CorpusPackError> {
        let l1_wire = RPF_HEADER_LEN + probe_compressor.compress(raw_solid)?.len();
        if l1_wire <= budget {
            return Ok((true, l1_wire));
        }
        if l1_wire > budget.saturating_add(budget / 4) {
            return Ok((false, l1_wire));
        }
        if let Some(ref mut ec) = exact_compressor {
            let exact_wire = RPF_HEADER_LEN + ec.compress(raw_solid)?.len();
            return Ok((exact_wire <= budget, exact_wire));
        }
        Ok((false, l1_wire))
    };

    let estimate_cur_wire = |prepared: &[PreparedBook],
                             cur_entries: &[PendingFrameEntry],
                             probe_compressor: &mut zstd::bulk::Compressor<'_>,
                             exact_compressor: &mut Option<zstd::bulk::Compressor<'_>>,
                             target_frame_bytes: usize|
     -> Result<usize, CorpusPackError> {
        let cur_tuples: Vec<(u8, u16, usize, &[u8])> = cur_entries
            .iter()
            .map(|e| (e.entry_kind, e.base_entry_idx, e.book_idx, e.payload.as_slice()))
            .collect();
        let raw = assemble_solid_block(prepared, &cur_tuples);
        let l1_wire = RPF_HEADER_LEN + probe_compressor.compress(&raw)?.len();
        if l1_wire > target_frame_bytes {
            if let Some(ref mut ec) = exact_compressor {
                return Ok(RPF_HEADER_LEN + ec.compress(&raw)?.len());
            }
        }
        Ok(l1_wire)
    };

    let compute_effective_target = |wire_len: usize| -> usize {
        if opts.piece_length > 0 && wire_len > target_frame_bytes {
            let pl = opts.piece_length as usize;
            wire_len.div_ceil(pl).saturating_mul(pl)
        } else {
            target_frame_bytes
        }
    };

    const LOOKAHEAD_WINDOW: usize = 64;
    const MAX_BACKFILL_PROBES_PER_GAP: usize = 16;
    const MIN_BACKFILL_GAP_BYTES: usize = 4_096;

    let mut cur_entries: Vec<PendingFrameEntry> = Vec::new();
    // `(entry_idx_in_frame, prepared_book_idx)` for every FullRbk currently inside `cur_entries`
    let mut cur_frame_fulls: Vec<(u16, usize)> = Vec::new();
    let mut cur_est_wire_len = 0usize;
    let mut packed = vec![false; prepared.len()];
    let mut cursor = 0usize;

    let try_backfill = |prepared: &[PreparedBook],
                        packed: &mut [bool],
                        is_standalone: &[bool],
                        cur_entries: &mut Vec<PendingFrameEntry>,
                        probe_compressor: &mut zstd::bulk::Compressor<'_>,
                        exact_compressor: &mut Option<zstd::bulk::Compressor<'_>>,
                        cur_est_wire_len: &mut usize,
                        start_idx: usize,
                        max_books: usize,
                        effective_target: usize|
     -> Result<(), CorpusPackError> {
        if cur_entries.is_empty() || cur_entries.len() >= max_books {
            return Ok(());
        }
        let bucket_lang = prepared[cur_entries[0].book_idx].sort_lang.as_str();
        let bucket_domain = prepared[cur_entries[0].book_idx].sort_domain.as_str();

        while cur_entries.len() < max_books {
            let remaining_gap = effective_target.saturating_sub(*cur_est_wire_len);
            if remaining_gap <= MIN_BACKFILL_GAP_BYTES {
                break;
            }
            let max_raw_estimate = remaining_gap.saturating_mul(8);
            let mut candidates: Vec<(usize, usize)> = Vec::new();
            let mut scanned = 0usize;
            for j in (start_idx + 1)..prepared.len() {
                // Strictly remain inside the same (lang, domain) locality bucket.
                if prepared[j].sort_lang != bucket_lang || prepared[j].sort_domain != bucket_domain {
                    break;
                }
                if packed[j] {
                    continue;
                }
                scanned += 1;
                if scanned > LOOKAHEAD_WINDOW {
                    break;
                }
                if !is_standalone[j] {
                    continue;
                }
                let raw_len = prepared[j].rbk_bytes.len();
                if raw_len <= max_raw_estimate {
                    candidates.push((raw_len, j));
                }
            }
            if candidates.is_empty() {
                break;
            }
            // Prefer larger standalone books that plausibly fit to minimize alignment padding quickly.
            candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

            let mut backfilled_one = false;
            for (_, cand_idx) in candidates.into_iter().take(MAX_BACKFILL_PROBES_PER_GAP) {
                let mut probe = Vec::with_capacity(cur_entries.len() + 1);
                for e in cur_entries.iter() {
                    probe.push((e.entry_kind, e.base_entry_idx, e.book_idx, e.payload.as_slice()));
                }
                probe.push((
                    RPK_ENTRY_KIND_FULL_RBK,
                    u16::MAX,
                    cand_idx,
                    prepared[cand_idx].rbk_bytes.as_slice(),
                ));
                let raw_solid = assemble_solid_block(prepared, &probe);
                let (fits, est_wire) = probe_frame_fit(
                    &raw_solid,
                    effective_target,
                    probe_compressor,
                    exact_compressor,
                )?;
                if fits {
                    cur_entries.push(PendingFrameEntry {
                        book_idx: cand_idx,
                        entry_kind: RPK_ENTRY_KIND_FULL_RBK,
                        base_entry_idx: u16::MAX,
                        base_edition_id: None,
                        payload: prepared[cand_idx].rbk_bytes.clone(),
                        is_backfilled: true,
                    });
                    packed[cand_idx] = true;
                    *cur_est_wire_len = est_wire;
                    backfilled_one = true;
                    break;
                }
            }
            if !backfilled_one {
                break;
            }
        }
        Ok(())
    };

    while cursor < prepared.len() {
        if packed[cursor] {
            cursor += 1;
            continue;
        }
        let book_idx = cursor;

        // Family-aware flush: if starting a new multi-edition family that fits in one frame
        // but would be split by remaining slots in the current frame, backfill same-bucket gaps
        // and flush cleanly first.
        let is_start_of_family = cur_entries
            .last()
            .map(|e| prepared[e.book_idx].effective_family != prepared[book_idx].effective_family)
            .unwrap_or(true);
        let run_len = family_run_len[book_idx];
        let same_bucket_as_frame = cur_entries
            .first()
            .map(|e| {
                prepared[e.book_idx].sort_lang == prepared[book_idx].sort_lang
                    && prepared[e.book_idx].sort_domain == prepared[book_idx].sort_domain
            })
            .unwrap_or(false);

        if !cur_entries.is_empty()
            && is_start_of_family
            && run_len > 1
            && run_len <= opts.max_books_per_frame
            && cur_entries.len() + run_len > opts.max_books_per_frame
        {
            if cur_est_wire_len == 0 {
                cur_est_wire_len = estimate_cur_wire(
                    &prepared,
                    &cur_entries,
                    &mut probe_compressor,
                    &mut exact_compressor,
                    target_frame_bytes,
                )?;
            }
            let effective_target = compute_effective_target(cur_est_wire_len);
            if same_bucket_as_frame {
                try_backfill(
                    &prepared,
                    &mut packed,
                    &is_standalone,
                    &mut cur_entries,
                    &mut probe_compressor,
                    &mut exact_compressor,
                    &mut cur_est_wire_len,
                    book_idx,
                    opts.max_books_per_frame,
                    effective_target,
                )?;
            }
            let popped = flush_solid_frame(
                &mut out,
                &prepared,
                &mut cur_entries,
                &mut cur_frame_fulls,
                trained_dict.as_ref(),
                external_neural,
                fallback_policy,
                opts.zstd_level,
                effective_target,
                &mut frames_meta,
                &mut books_index,
                &mut stats,
            )?;
            for idx in popped {
                packed[idx] = false;
                cursor = cursor.min(idx);
            }
            cur_est_wire_len = 0;
            if opts.piece_length > 0 {
                total_alignment_pad_bytes += pad_to_piece_boundary(&mut out, opts.piece_length);
            }
        }

        let candidate = build_candidate_entry(
            &prepared,
            book_idx,
            &cur_frame_fulls,
            opts.enable_edition_deltas,
        )?;

        if !cur_entries.is_empty() {
            if cur_est_wire_len == 0 {
                cur_est_wire_len = estimate_cur_wire(
                    &prepared,
                    &cur_entries,
                    &mut probe_compressor,
                    &mut exact_compressor,
                    target_frame_bytes,
                )?;
            }
            let effective_target = compute_effective_target(cur_est_wire_len);
            let over_count = cur_entries.len() >= opts.max_books_per_frame;
            let (fits_budget, probe_wire_len) = if !over_count {
                let mut probe = Vec::with_capacity(cur_entries.len() + 1);
                for e in &cur_entries {
                    probe.push((
                        e.entry_kind,
                        e.base_entry_idx,
                        e.book_idx,
                        e.payload.as_slice(),
                    ));
                }
                probe.push((
                    candidate.entry_kind,
                    candidate.base_entry_idx,
                    candidate.book_idx,
                    candidate.payload.as_slice(),
                ));
                let raw_solid = assemble_solid_block(&prepared, &probe);
                probe_frame_fit(
                    &raw_solid,
                    effective_target,
                    &mut probe_compressor,
                    &mut exact_compressor,
                )?
            } else {
                (false, cur_est_wire_len)
            };

            if over_count || !fits_budget {
                if !over_count && is_start_of_family && same_bucket_as_frame {
                    try_backfill(
                        &prepared,
                        &mut packed,
                        &is_standalone,
                        &mut cur_entries,
                        &mut probe_compressor,
                        &mut exact_compressor,
                        &mut cur_est_wire_len,
                        book_idx,
                        opts.max_books_per_frame,
                        effective_target,
                    )?;
                }
                let popped = flush_solid_frame(
                    &mut out,
                    &prepared,
                    &mut cur_entries,
                    &mut cur_frame_fulls,
                    trained_dict.as_ref(),
                    external_neural,
                    fallback_policy,
                    opts.zstd_level,
                    effective_target,
                    &mut frames_meta,
                    &mut books_index,
                    &mut stats,
                )?;
                for idx in popped {
                    packed[idx] = false;
                    cursor = cursor.min(idx);
                }
                cur_est_wire_len = 0;
                if opts.piece_length > 0 {
                    total_alignment_pad_bytes += pad_to_piece_boundary(&mut out, opts.piece_length);
                }
            } else {
                cur_est_wire_len = probe_wire_len;
            }
        }

        // Recompute candidate if we just started a fresh frame so it becomes a self-contained FullRbk base
        let final_entry = if cur_entries.is_empty() {
            cur_est_wire_len = 0;
            build_candidate_entry(
                &prepared,
                book_idx,
                &cur_frame_fulls,
                opts.enable_edition_deltas,
            )?
        } else {
            candidate
        };
        let entry_idx = cur_entries.len() as u16;
        if final_entry.entry_kind == RPK_ENTRY_KIND_FULL_RBK {
            cur_frame_fulls.push((entry_idx, book_idx));
        }
        cur_entries.push(final_entry);
        packed[book_idx] = true;
        cursor += 1;
    }

    if !cur_entries.is_empty() {
        let mut spilled = flush_solid_frame(
            &mut out,
            &prepared,
            &mut cur_entries,
            &mut cur_frame_fulls,
            trained_dict.as_ref(),
            external_neural,
            fallback_policy,
            opts.zstd_level,
            target_frame_bytes,
            &mut frames_meta,
            &mut books_index,
            &mut stats,
        )?;
        // Any popped backfilled entries get flushed in follow-up frame(s) so zero books are dropped.
        while !spilled.is_empty() {
            if opts.piece_length > 0 {
                total_alignment_pad_bytes += pad_to_piece_boundary(&mut out, opts.piece_length);
            }
            for idx in spilled.drain(..) {
                cur_entries.push(PendingFrameEntry {
                    book_idx: idx,
                    entry_kind: RPK_ENTRY_KIND_FULL_RBK,
                    base_entry_idx: u16::MAX,
                    base_edition_id: None,
                    payload: prepared[idx].rbk_bytes.clone(),
                    is_backfilled: false,
                });
            }
            spilled = flush_solid_frame(
                &mut out,
                &prepared,
                &mut cur_entries,
                &mut cur_frame_fulls,
                trained_dict.as_ref(),
                external_neural,
                fallback_policy,
                opts.zstd_level,
                target_frame_bytes,
                &mut frames_meta,
                &mut books_index,
                &mut stats,
            )?;
        }
    }

    // 7. Write compact Zstd-compressed Footer Index (single pass) + fixed 48-byte EOF trailer.
    //    `final_rpk_bytes` is stored as 0 inside the JSON payload and derived from the trailer
    //    bounds on read by `scan_rpk`, avoiding a second full footer JSON compression pass.
    stats.frame_count = frames_meta.len() as u32;
    stats.total_alignment_pad_bytes = total_alignment_pad_bytes;
    stats.final_rpk_bytes = 0;

    let footer_offset = out.len() as u64;
    let mut footer_index = RpkFooterIndex {
        schema_version: RPK_SCHEMA_VERSION,
        shard_name: opts.shard_name.clone(),
        piece_length: opts.piece_length,
        codec_id: external_codec_id,
        dict_sha256: dict_sha256_hex_opt,
        dict_offset,
        dict_len,
        frames: frames_meta,
        books: books_index,
        stats,
    };

    let footer_json = serde_json::to_vec(&footer_index)?;
    let footer_crc32 = crc32fast::hash(&footer_json);
    let footer_compressed = zstd::bulk::compress(&footer_json, opts.zstd_level.clamp(1, 19))?;
    out.extend_from_slice(&footer_compressed);

    let trailer = RpkTrailer {
        footer_offset,
        footer_len: footer_compressed.len() as u64,
        footer_uncompressed_len: footer_json.len() as u32,
        footer_crc32,
        dict_offset,
        dict_len,
        piece_length: opts.piece_length,
        flags,
    };
    out.extend_from_slice(&trailer.encode());
    footer_index.stats.final_rpk_bytes = out.len() as u64;

    debug!(
        shard = %opts.shard_name,
        books = footer_index.stats.book_count,
        deltas = footer_index.stats.delta_book_count,
        frames = footer_index.stats.frame_count,
        neural_frames = footer_index.stats.neural_frame_count,
        neural_fallback_frames = footer_index.stats.neural_fallback_frame_count,
        raw_rbk_bytes = footer_index.stats.total_raw_rbk_bytes,
        rpk_bytes = out.len(),
        "built piece-aligned seekable solid .rpk pack"
    );

    Ok((
        out,
        RpkBuildReport {
            index: footer_index,
            dictionary_bytes: if is_external_dict {
                None
            } else {
                trained_dict.map(|d| d.bytes)
            },
        },
    ))
}

fn build_candidate_entry(
    prepared: &[PreparedBook],
    book_idx: usize,
    cur_frame_fulls: &[(u16, usize)],
    enable_deltas: bool,
) -> Result<PendingFrameEntry, CorpusPackError> {
    let target = &prepared[book_idx];
    if enable_deltas {
        let mut best_delta: Option<PendingFrameEntry> = None;
        for &(base_entry_idx, base_p_idx) in cur_frame_fulls {
            let base_prep = &prepared[base_p_idx];
            if base_prep.book.edition_id == target.book.edition_id {
                continue;
            }
            let same_family = base_prep.book.work_cluster_id == target.book.work_cluster_id
                || base_prep.effective_family == target.effective_family;
            if !same_family {
                continue;
            }
            if let Ok(delta) = compute_edition_delta(&base_prep.book, &target.book) {
                if let Ok(delta_bytes) = encode_edition_delta(&delta) {
                    let is_smaller = delta_bytes.len() < target.rbk_bytes.len()
                        && best_delta
                            .as_ref()
                            .map(|b| delta_bytes.len() < b.payload.len())
                            .unwrap_or(true);
                    if is_smaller {
                        best_delta = Some(PendingFrameEntry {
                            book_idx,
                            entry_kind: RPK_ENTRY_KIND_EDITION_DELTA,
                            base_entry_idx,
                            base_edition_id: Some(base_prep.book.edition_id.clone()),
                            payload: delta_bytes,
                            is_backfilled: false,
                        });
                    }
                }
            }
        }
        if let Some(best) = best_delta {
            return Ok(best);
        }
    }

    Ok(PendingFrameEntry {
        book_idx,
        entry_kind: RPK_ENTRY_KIND_FULL_RBK,
        base_entry_idx: u16::MAX,
        base_edition_id: None,
        payload: target.rbk_bytes.clone(),
        is_backfilled: false,
    })
}

/// Flushes `cur_entries` as one compressed `RPF1` solid frame, rolling back trailing backfilled
/// entries if the final compressed wire length exceeds `target_frame_bytes`. Returns any popped
/// `book_idx` values so the caller can repack them in a subsequent frame.
#[allow(clippy::too_many_arguments)]
fn flush_solid_frame(
    out: &mut Vec<u8>,
    prepared: &[PreparedBook],
    cur_entries: &mut Vec<PendingFrameEntry>,
    cur_frame_fulls: &mut Vec<(u16, usize)>,
    dict: Option<&TrainedDictionary>,
    neural: Option<&ExternalNeuralCodec>,
    fallback_policy: NeuralFallbackPolicy,
    zstd_level: i32,
    target_frame_bytes: usize,
    frames_meta: &mut Vec<RpkFrameMeta>,
    books_index: &mut Vec<RpkBookEntry>,
    stats: &mut RpkPackStats,
) -> Result<Vec<usize>, CorpusPackError> {
    let mut checked_entries: Vec<PendingFrameEntry> = std::mem::take(cur_entries);
    let mut popped_backfilled: Vec<usize> = Vec::new();

    let (
        solid_block,
        uncompressed_crc32,
        compressed,
        compression_flag,
        dict_sha256,
        fallback_from_neural_bytes,
    ) = loop {
        let tuples: Vec<(u8, u16, usize, &[u8])> = checked_entries
            .iter()
            .map(|e| {
                (
                    e.entry_kind,
                    e.base_entry_idx,
                    e.book_idx,
                    e.payload.as_slice(),
                )
            })
            .collect();
        let solid_block = assemble_solid_block(prepared, &tuples);
        let uncompressed_crc32 = crc32fast::hash(&solid_block);

        let (compressed, compression_flag, dict_sha256, fallback_from_neural_bytes) =
            if let Some(nc) = neural {
                let neural_compressed = if let Some(rwkv7) = nc.model.as_v2() {
                    let cs = nc
                        .chunk_size
                        .clamp(MIN_NEURAL_CHUNK_BYTES, MAX_NEURAL_CHUNK_BYTES);
                    let dir_len = 2 + checked_entries.len() * RPF_DIR_ENTRY_LEN;
                    let book_metas: Vec<ConditioningMetadata> = checked_entries
                        .iter()
                        .map(|e| {
                            ConditioningMetadata::from_canonical_book(
                                &prepared[e.book_idx].book,
                            )
                        })
                        .collect();
                    let mut chunk_specs: Vec<(&[u8], Option<&ConditioningMetadata>)> =
                        Vec::new();
                    for sub in solid_block[..dir_len].chunks(cs) {
                        chunk_specs.push((sub, None));
                    }
                    let mut offset = dir_len;
                    for (entry_i, entry) in checked_entries.iter().enumerate() {
                        let end = offset + entry.payload.len();
                        for sub in solid_block[offset..end].chunks(cs) {
                            chunk_specs.push((sub, Some(&book_metas[entry_i])));
                        }
                        offset = end;
                    }
                    debug_assert_eq!(offset, solid_block.len());
                    compress_rns2_chunks_with_prompts(rwkv7, &chunk_specs, true)?
                } else {
                    let cond_meta = ConditioningMetadata::from_canonical_book(
                        &prepared[checked_entries[0].book_idx].book,
                    );
                    compress_chunked(
                        &nc.model,
                        &solid_block,
                        nc.chunk_size,
                        Some(&cond_meta),
                        true,
                    )?
                };

                let neural_len = neural_compressed.len();
                if fallback_policy.should_fallback(&nc.model) {
                    let (mut best_fb, _) =
                        compress_solid_block(&solid_block, None, zstd_level)?;
                    let mut best_fb_flag = CompressionFlag::ZipZstd;
                    let mut best_fb_sha = [0u8; 32];
                    if let Some(d) = dict {
                        let (zdict_bytes, _) =
                            compress_solid_block(&solid_block, Some(d), zstd_level)?;
                        if zdict_bytes.len() < best_fb.len() {
                            best_fb = zdict_bytes;
                            best_fb_flag = CompressionFlag::ZstdDict;
                            best_fb_sha = d.sha256;
                        }
                    }
                    if best_fb.len() < neural_len {
                        (best_fb, best_fb_flag, best_fb_sha, Some(neural_len))
                    } else {
                        (
                            neural_compressed,
                            CompressionFlag::NeuralAns,
                            nc.model.sha256,
                            None,
                        )
                    }
                } else {
                    (
                        neural_compressed,
                        CompressionFlag::NeuralAns,
                        nc.model.sha256,
                        None,
                    )
                }
            } else {
                let (c, _) = compress_solid_block(&solid_block, dict, zstd_level)?;
                let (flag, sha) = match dict {
                    Some(d) => (CompressionFlag::ZstdDict, d.sha256),
                    None => (CompressionFlag::ZipZstd, [0u8; 32]),
                };
                (c, flag, sha, None)
            };

        let wire_len = RPF_HEADER_LEN + compressed.len();
        if wire_len > target_frame_bytes
            && checked_entries.len() > 1
            && checked_entries.last().is_some_and(|e| e.is_backfilled)
        {
            let popped = checked_entries.pop().unwrap();
            popped_backfilled.push(popped.book_idx);
            continue;
        }
        break (
            solid_block,
            uncompressed_crc32,
            compressed,
            compression_flag,
            dict_sha256,
            fallback_from_neural_bytes,
        );
    };

    let frame_index = frames_meta.len() as u32;
    if neural.is_some() {
        if compression_flag == CompressionFlag::NeuralAns {
            stats.neural_frame_count += 1;
        } else {
            stats.neural_fallback_frame_count += 1;
            debug!(
                frame_index,
                neural_bytes = fallback_from_neural_bytes.unwrap_or(0),
                fallback_bytes = compressed.len(),
                fallback_flag = ?compression_flag,
                "neural solid frame fell back to zstd"
            );
        }
    }
    let file_offset = out.len() as u64;
    let frame_hdr = RpfFrameHeader {
        compression_flag,
        flags: 0,
        entry_count: checked_entries.len() as u16,
        uncompressed_len: solid_block.len() as u32,
        compressed_len: compressed.len() as u32,
        uncompressed_crc32,
        dict_sha256,
    };

    out.extend_from_slice(&frame_hdr.encode());
    out.extend_from_slice(&compressed);

    let wire_len = (RPF_HEADER_LEN + compressed.len()) as u64;
    frames_meta.push(RpkFrameMeta {
        frame_index,
        file_offset,
        wire_len,
        uncompressed_len: solid_block.len() as u32,
        entry_count: checked_entries.len() as u16,
        compression_flag: compression_flag.as_u8(),
    });

    stats.total_solid_uncompressed_bytes += solid_block.len() as u64;
    stats.total_solid_compressed_bytes += wire_len;

    for (entry_idx, entry) in checked_entries.into_iter().enumerate() {
        let p = &prepared[entry.book_idx];
        let is_delta = entry.entry_kind == RPK_ENTRY_KIND_EDITION_DELTA;
        if is_delta {
            stats.delta_book_count += 1;
        } else {
            stats.base_book_count += 1;
        }
        stats.total_source_bytes += p.book.provenance.source_byte_len;
        stats.total_raw_rbk_bytes += p.rbk_bytes.len() as u64;

        books_index.push(RpkBookEntry {
            edition_id: p.book.edition_id.clone(),
            work_cluster_id: p.book.work_cluster_id.clone(),
            title: p.book.metadata.title.clone(),
            author: p.book.metadata.authors.first().cloned(),
            language: p.book.metadata.language.clone(),
            domain: p.book.metadata.domain.clone(),
            simhash: p.simhash,
            frame_index,
            entry_index: entry_idx as u16,
            is_delta,
            base_edition_id: entry.base_edition_id,
            rbk_byte_len: p.rbk_bytes.len() as u64,
            rbk_crc32: p.rbk_crc32,
            rbk_sha256: p.rbk_sha256.clone(),
            rbk_md5: p.rbk_md5.clone(),
            rbk_bt2_merkle_root: p.rbk_bt2_merkle_root.clone(),
            source_byte_len: p.book.provenance.source_byte_len,
            asset_sha256s: p.book.assets.iter().map(|a| a.sha256.clone()).collect(),
        });
    }

    cur_frame_fulls.clear();
    Ok(popped_backfilled)
}

fn assemble_solid_block(
    prepared: &[PreparedBook],
    entries: &[(u8, u16, usize, &[u8])],
) -> Vec<u8> {
    let dir_len = 2 + entries.len() * RPF_DIR_ENTRY_LEN;
    let arena_len: usize = entries.iter().map(|e| e.3.len()).sum();
    let mut block = Vec::with_capacity(dir_len + arena_len);
    block.extend_from_slice(&(entries.len() as u16).to_le_bytes());

    let mut payload_offset = 0u32;
    for &(kind, base_idx, book_idx, payload) in entries {
        block.push(kind);
        block.extend_from_slice(&base_idx.to_le_bytes());
        block.extend_from_slice(&prepared[book_idx].edition_id_raw);
        block.extend_from_slice(&payload_offset.to_le_bytes());
        block.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        payload_offset += payload.len() as u32;
    }
    for &(_, _, _, payload) in entries {
        block.extend_from_slice(payload);
    }
    block
}

fn compress_solid_block(
    raw: &[u8],
    dict: Option<&TrainedDictionary>,
    level: i32,
) -> Result<(Vec<u8>, usize), CorpusPackError> {
    let lvl = level.clamp(1, 19);
    let compressed = match dict {
        Some(d) => {
            let mut compressor = zstd::bulk::Compressor::with_dictionary(lvl, &d.bytes)?;
            compressor.compress(raw)?
        }
        None => zstd::bulk::compress(raw, lvl)?,
    };
    let len = compressed.len();
    Ok((compressed, len))
}

fn pad_to_piece_boundary(buf: &mut Vec<u8>, piece_length: u32) -> u64 {
    let pl = piece_length as usize;
    let rem = buf.len() % pl;
    if rem == 0 {
        return 0;
    }
    let pad = pl - rem;
    buf.resize(buf.len() + pad, 0u8);
    pad as u64
}

// ============================================================================
// Single-Frame Reconstructor (for `bt-slicer` 1-piece slicing) & `RpkReader`
// ============================================================================

/// Reconstructs the exact standalone `.rbk` bytes (`RBK1...`) for entry `entry_index`
/// directly from a sliced `RPF1` solid frame buffer (resolving both full `.rbk` entries
/// and intra-frame structural `EditionDelta` entries with zero extra I/O!).
pub fn reconstruct_rbk_from_rpk_frame(
    frame_wire_bytes: &[u8],
    entry_index: u16,
    dict_bytes: Option<&[u8]>,
) -> Result<Vec<u8>, CorpusPackError> {
    reconstruct_rbk_from_rpk_frame_with_codecs(frame_wire_bytes, entry_index, dict_bytes, None)
}

/// Same as [`reconstruct_rbk_from_rpk_frame`], additionally supporting Stage B
/// `CompressionFlag::NeuralAns` solid frames decoded by a frozen integer [`RnlmModel`].
pub fn reconstruct_rbk_from_rpk_frame_with_codecs(
    frame_wire_bytes: &[u8],
    entry_index: u16,
    dict_bytes: Option<&[u8]>,
    neural_model: Option<&RnlmModel>,
) -> Result<Vec<u8>, CorpusPackError> {
    let decoded = decode_rpk_frame_entry_with_custom_codec(
        frame_wire_bytes,
        entry_index,
        dict_bytes,
        |flag, artifact_sha256, compressed, expected_len| match flag {
            CompressionFlag::NeuralAns => {
                let model = neural_model.ok_or_else(|| RpkError::MissingDictionary {
                    dict_sha256: hex::encode(artifact_sha256),
                })?;
                if *artifact_sha256 != [0u8; 32] && model.sha256 != *artifact_sha256 {
                    return Err(RpkError::DictionaryMismatch {
                        expected: hex::encode(artifact_sha256),
                        actual: model.sha256_hex.clone(),
                    });
                }
                decompress_chunked(model, compressed, None, Some(expected_len))
                    .map_err(|e| RpkError::InvalidFrame(format!("NeuralAns decompress failed: {e}")))
            }
            other => Err(RpkError::UnsupportedCodec(other)),
        },
    )?;

    match decoded {
        RpkDecodedEntry::FullRbk(bytes) => Ok(bytes),
        RpkDecodedEntry::EditionDelta {
            base_rbk_bytes,
            delta_bytes,
        } => {
            let base_book = decode_rbook(&base_rbk_bytes)?;
            let delta = decode_edition_delta(&delta_bytes)?;
            let target_book = apply_edition_delta(&base_book, &delta)?;
            Ok(encode_rbook(&target_book)?)
        }
    }
}

/// Random-access reader for `.rpk` piece-aligned seekable solid packs on disk or in memory.
pub struct RpkReader<R: Read + Seek> {
    reader: R,
    trailer: RpkTrailer,
    index: RpkFooterIndex,
    dictionary: Option<Vec<u8>>,
    fallback_dicts: HashMap<[u8; 32], Vec<u8>>,
    neural_model: Option<Arc<RnlmModel>>,
    by_edition_id: HashMap<String, usize>,
}

impl RpkReader<File> {
    /// Opens a `.rpk` pack file from disk in $O(1)$ tail seeks.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CorpusPackError> {
        Self::open_with_dict(path, None)
    }

    /// Opens a `.rpk` pack file from disk, supplying an optional external pinned Stage A dictionary
    /// (verified against `index.dict_sha256` when no inline Piece 0 dictionary is embedded).
    pub fn open_with_dict(
        path: impl AsRef<Path>,
        external_dict: Option<Vec<u8>>,
    ) -> Result<Self, CorpusPackError> {
        let file = File::open(path)?;
        Self::from_reader_with_dict(file, external_dict)
    }

    /// Opens a `.rpk` pack file from disk, supplying a Stage B frozen integer [`RnlmModel`]
    /// verified against `index.dict_sha256`.
    pub fn open_with_neural_model(
        path: impl AsRef<Path>,
        model: Arc<RnlmModel>,
    ) -> Result<Self, CorpusPackError> {
        let file = File::open(path)?;
        Self::from_reader_with_neural_model(file, model)
    }

    /// Opens a `.rpk` pack file from disk, supplying optional external Stage A dictionary and Stage B neural model.
    pub fn open_with_codecs(
        path: impl AsRef<Path>,
        external_dict: Option<Vec<u8>>,
        neural_model: Option<Arc<RnlmModel>>,
    ) -> Result<Self, CorpusPackError> {
        let file = File::open(path)?;
        Self::from_reader_with_codecs(file, external_dict, neural_model)
    }

    /// Opens a `.rpk` pack file from disk, automatically resolving any external pinned Stage A
    /// dictionary OR Stage B neural model by `dict_sha256` from `registry`.
    pub fn open_with_registry(
        path: impl AsRef<Path>,
        registry: &CodecRegistry,
    ) -> Result<Self, CorpusPackError> {
        let file = File::open(path)?;
        Self::from_reader_with_registry(file, registry)
    }
}

impl RpkReader<Cursor<Vec<u8>>> {
    /// Opens an in-memory `.rpk` byte buffer.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, CorpusPackError> {
        Self::from_reader_with_dict(Cursor::new(bytes), None)
    }

    /// Opens an in-memory `.rpk` byte buffer with an optional external pinned dictionary.
    pub fn from_bytes_with_dict(
        bytes: Vec<u8>,
        external_dict: Option<Vec<u8>>,
    ) -> Result<Self, CorpusPackError> {
        Self::from_reader_with_dict(Cursor::new(bytes), external_dict)
    }

    /// Opens an in-memory `.rpk` byte buffer with a Stage B frozen integer [`RnlmModel`].
    pub fn from_bytes_with_neural_model(
        bytes: Vec<u8>,
        model: Arc<RnlmModel>,
    ) -> Result<Self, CorpusPackError> {
        Self::from_reader_with_neural_model(Cursor::new(bytes), model)
    }

    /// Opens an in-memory `.rpk` byte buffer with optional external Stage A dictionary and Stage B neural model.
    pub fn from_bytes_with_codecs(
        bytes: Vec<u8>,
        external_dict: Option<Vec<u8>>,
        neural_model: Option<Arc<RnlmModel>>,
    ) -> Result<Self, CorpusPackError> {
        Self::from_reader_with_codecs(Cursor::new(bytes), external_dict, neural_model)
    }

    /// Opens an in-memory `.rpk` byte buffer resolving any external pinned codec via `registry`.
    pub fn from_bytes_with_registry(
        bytes: Vec<u8>,
        registry: &CodecRegistry,
    ) -> Result<Self, CorpusPackError> {
        Self::from_reader_with_registry(Cursor::new(bytes), registry)
    }
}

impl<R: Read + Seek> RpkReader<R> {
    pub fn from_reader(reader: R) -> Result<Self, CorpusPackError> {
        Self::from_reader_with_dict(reader, None)
    }

    pub fn from_reader_with_dict(
        mut reader: R,
        external_dict: Option<Vec<u8>>,
    ) -> Result<Self, CorpusPackError> {
        let (trailer, index) = scan_rpk(&mut reader)?;
        let inline_dict = read_rpk_dictionary(&mut reader)?.map(|(_, d)| d);
        let dictionary = match (inline_dict, external_dict) {
            (Some(d), _) => Some(d),
            (None, Some(ext)) => {
                if let Some(ref expected) = index.dict_sha256 {
                    let actual = hex::encode(Sha256::digest(&ext));
                    if !actual.eq_ignore_ascii_case(expected) {
                        return Err(CorpusPackError::IntegrityMismatch {
                            expected: expected.to_ascii_lowercase(),
                            actual,
                        });
                    }
                }
                Some(ext)
            }
            (None, None) => None,
        };
        let mut by_edition_id = HashMap::with_capacity(index.books.len());
        for (idx, b) in index.books.iter().enumerate() {
            by_edition_id.insert(b.edition_id.clone(), idx);
        }
        Ok(Self {
            reader,
            trailer,
            index,
            dictionary,
            fallback_dicts: HashMap::new(),
            neural_model: None,
            by_edition_id,
        })
    }

    pub fn from_reader_with_neural_model(
        mut reader: R,
        model: Arc<RnlmModel>,
    ) -> Result<Self, CorpusPackError> {
        let (trailer, index) = scan_rpk(&mut reader)?;
        if let Some(ref expected) = index.dict_sha256 {
            if !model.sha256_hex.eq_ignore_ascii_case(expected) {
                return Err(CorpusPackError::IntegrityMismatch {
                    expected: expected.to_ascii_lowercase(),
                    actual: model.sha256_hex.clone(),
                });
            }
        }
        let mut by_edition_id = HashMap::with_capacity(index.books.len());
        for (idx, b) in index.books.iter().enumerate() {
            by_edition_id.insert(b.edition_id.clone(), idx);
        }
        Ok(Self {
            reader,
            trailer,
            index,
            dictionary: None,
            fallback_dicts: HashMap::new(),
            neural_model: Some(model),
            by_edition_id,
        })
    }

    pub fn from_reader_with_codecs(
        mut reader: R,
        external_dict: Option<Vec<u8>>,
        neural_model: Option<Arc<RnlmModel>>,
    ) -> Result<Self, CorpusPackError> {
        let (trailer, index) = scan_rpk(&mut reader)?;
        let inline_dict = read_rpk_dictionary(&mut reader)?.map(|(_, d)| d);
        let mut dictionary = inline_dict.clone();
        let mut fallback_dicts = HashMap::new();

        if let Some(ext) = external_dict {
            let ext_sha: [u8; 32] = Sha256::digest(&ext).into();
            if inline_dict.is_none() && (trailer.flags & RPK_FLAG_EXTERNAL_NEURAL_MODEL) == 0 {
                if let Some(ref expected) = index.dict_sha256 {
                    let actual = hex::encode(ext_sha);
                    if !actual.eq_ignore_ascii_case(expected) {
                        return Err(CorpusPackError::IntegrityMismatch {
                            expected: expected.to_ascii_lowercase(),
                            actual,
                        });
                    }
                }
                dictionary = Some(ext.clone());
            }
            fallback_dicts.insert(ext_sha, ext);
        }

        if let Some(ref model) = neural_model {
            if (trailer.flags & RPK_FLAG_EXTERNAL_NEURAL_MODEL) != 0 {
                if let Some(ref expected) = index.dict_sha256 {
                    if !model.sha256_hex.eq_ignore_ascii_case(expected) {
                        return Err(CorpusPackError::IntegrityMismatch {
                            expected: expected.to_ascii_lowercase(),
                            actual: model.sha256_hex.clone(),
                        });
                    }
                }
            }
        }

        let mut by_edition_id = HashMap::with_capacity(index.books.len());
        for (idx, b) in index.books.iter().enumerate() {
            by_edition_id.insert(b.edition_id.clone(), idx);
        }
        Ok(Self {
            reader,
            trailer,
            index,
            dictionary,
            fallback_dicts,
            neural_model,
            by_edition_id,
        })
    }

    pub fn from_reader_with_registry(
        mut reader: R,
        registry: &CodecRegistry,
    ) -> Result<Self, CorpusPackError> {
        let (trailer, index) = scan_rpk(&mut reader)?;
        let inline_dict = read_rpk_dictionary(&mut reader)?.map(|(_, d)| d);
        let mut dictionary = None;
        let mut fallback_dicts = HashMap::new();
        let mut neural_model = None;

        let needs_neural = index
            .frames
            .iter()
            .any(|f| f.compression_flag == CompressionFlag::NeuralAns.as_u8());
        let needs_zdict = index
            .frames
            .iter()
            .any(|f| f.compression_flag == CompressionFlag::ZstdDict.as_u8());

        if let Some(d) = inline_dict {
            dictionary = Some(d);
        } else if let Some(ref sha) = index.dict_sha256 {
            if (trailer.flags & RPK_FLAG_EXTERNAL_NEURAL_MODEL) != 0 {
                if let Some(nc) = registry.get_neural_by_sha256(sha) {
                    neural_model = Some(Arc::clone(&nc.model));
                } else if needs_neural {
                    return Err(CorpusPackError::CodecNotInstalled {
                        codec: index
                            .codec_id
                            .clone()
                            .unwrap_or_else(|| "neural_ans".into()),
                        artifact_sha256: sha.clone(),
                    });
                }
            } else if let Some(dc) = registry.get_by_sha256(sha) {
                dictionary = Some(dc.dict_bytes.clone());
            } else if let Some(nc) = registry.get_neural_by_sha256(sha) {
                neural_model = Some(Arc::clone(&nc.model));
            } else if needs_zdict || needs_neural {
                return Err(CorpusPackError::CodecNotInstalled {
                    codec: index
                        .codec_id
                        .clone()
                        .unwrap_or_else(|| "zstd_dict".into()),
                    artifact_sha256: sha.clone(),
                });
            }
        }

        if needs_zdict && dictionary.is_none() {
            for (dict_sha, dict_bytes) in registry.zstd_dicts() {
                fallback_dicts.insert(dict_sha, dict_bytes.to_vec());
            }
        }

        let mut by_edition_id = HashMap::with_capacity(index.books.len());
        for (idx, b) in index.books.iter().enumerate() {
            by_edition_id.insert(b.edition_id.clone(), idx);
        }
        Ok(Self {
            reader,
            trailer,
            index,
            dictionary,
            fallback_dicts,
            neural_model,
            by_edition_id,
        })
    }

    pub fn trailer(&self) -> &RpkTrailer {
        &self.trailer
    }

    pub fn index(&self) -> &RpkFooterIndex {
        &self.index
    }

    pub fn dictionary(&self) -> Option<&[u8]> {
        self.dictionary.as_deref()
    }

    pub fn neural_model(&self) -> Option<&RnlmModel> {
        self.neural_model.as_deref()
    }

    /// Reads and verifies raw standalone `.rbk` bytes for book `book_index` in a single frame seek.
    pub fn read_rbk_bytes_by_index(&mut self, book_index: usize) -> Result<Vec<u8>, CorpusPackError> {
        let entry = self
            .index
            .books
            .get(book_index)
            .ok_or_else(|| CorpusPackError::BookNotFound(format!("index:{book_index}")))?
            .clone();
        let frame = self
            .index
            .frames
            .get(entry.frame_index as usize)
            .ok_or_else(|| {
                CorpusPackError::BookNotFound(format!("frame:{}", entry.frame_index))
            })?
            .clone();

        self.reader.seek(SeekFrom::Start(frame.file_offset))?;
        let mut wire = vec![0u8; frame.wire_len as usize];
        self.reader.read_exact(&mut wire)?;

        let frame_dict = if let Ok(hdr) = RpfFrameHeader::decode(&wire) {
            if hdr.compression_flag == CompressionFlag::ZstdDict {
                self.fallback_dicts
                    .get(&hdr.dict_sha256)
                    .map(Vec::as_slice)
                    .or(self.dictionary.as_deref())
            } else {
                self.dictionary.as_deref()
            }
        } else {
            self.dictionary.as_deref()
        };

        let rbk_bytes = reconstruct_rbk_from_rpk_frame_with_codecs(
            &wire,
            entry.entry_index,
            frame_dict,
            self.neural_model.as_deref(),
        )?;

        let actual_crc = crc32fast::hash(&rbk_bytes);
        if actual_crc != entry.rbk_crc32 {
            return Err(CorpusPackError::IntegrityMismatch {
                expected: format!("{:#010x}", entry.rbk_crc32),
                actual: format!("{actual_crc:#010x}"),
            });
        }
        Ok(rbk_bytes)
    }

    /// Reads and decodes a [`CanonicalBook`] by 0-based index inside the `.rpk`.
    pub fn read_book_by_index(&mut self, book_index: usize) -> Result<CanonicalBook, CorpusPackError> {
        let rbk_bytes = self.read_rbk_bytes_by_index(book_index)?;
        Ok(decode_rbook(&rbk_bytes)?)
    }

    /// Reads and decodes a [`CanonicalBook`] by its deterministic SHA-256 `edition_id`.
    pub fn read_book_by_edition_id(
        &mut self,
        edition_id: &str,
    ) -> Result<CanonicalBook, CorpusPackError> {
        let &idx = self
            .by_edition_id
            .get(edition_id)
            .ok_or_else(|| CorpusPackError::BookNotFound(edition_id.to_owned()))?;
        self.read_book_by_index(idx)
    }
}

/// Convenience helper for streaming piece extraction when verifying a `ContainerOffsetRecord`
/// locally on disk (`VirtualTorrentStream`) for BOTH `FullRbk` and `EditionDelta` entries!
pub fn write_dictionary_file(path: &Path, dict_bytes: &[u8]) -> Result<(), CorpusPackError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut f = File::create(path)?;
    f.write_all(dict_bytes)?;
    Ok(())
}
