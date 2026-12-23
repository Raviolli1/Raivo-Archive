//! **"Git for Books"** — Structural cross-edition & sub-document deduplication (`EditionDelta`).
//!
//! Instead of storing 1st/2nd/3rd/4th editions, reprints, or slightly amended translations
//! as completely separate full files, Raivo stores one canonical base [`CanonicalBook`] plus
//! tiny deterministic structural [`EditionDelta`] patches:
//! - Identical chapters collapse to [`ChapterDeltaOp::ReuseBaseChapter`] (zero block bytes).
//! - Revised chapters collapse to [`ChapterDeltaOp::PatchChapter`] storing coalesced
//!   [`BlockDeltaOp::CopyBaseRange`] slices plus only the newly inserted/edited [`Block`]s.
//! - Brand-new chapters are emitted as [`ChapterDeltaOp::FullChapter`].
//! - Reconstruction (`apply_edition_delta`) verifies the target's cryptographic `edition_id`
//!   SHA-256 digest — **100% mathematically bit-exact lossless**.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cbor::{
    decode_edition_delta_cbor, encode_block_cbor_into, encode_blocks_cbor_into,
    encode_canonical_book_cbor_into, encode_edition_delta_cbor_into,
};
use crate::error::CanonicalError;
use crate::model::{
    AssetRef, Block, BookMetadata, CanonicalBook, CanonicalChapter, FacsimilePageRef,
    ProvenanceRecord, StyleOverride, StylePreset, TocEntry, RBOOK_SCHEMA_VERSION,
};

/// Magic header for standalone framed `.rdelta` files (`"RBD1"`).
pub const RDELTA_MAGIC: &[u8; 4] = b"RBD1";
const RDELTA_HEADER_LEN: usize = 4 + 4 + 32;

/// Minimum shared-block fraction (in basis points: `3000` = 30%) required to emit a chapter patch
/// rather than a standalone [`ChapterDeltaOp::FullChapter`].
const MIN_PATCH_OVERLAP_BPS: usize = 3_000;

/// Block-level delta instruction within a patched chapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BlockDeltaOp {
    /// Copies `len` contiguous blocks starting at `start` from the referenced base chapter.
    CopyBaseRange { start: u32, len: u32 },
    /// Inserts one or more new or edited blocks verbatim.
    InsertBlocks { blocks: Vec<Block> },
}

/// Chapter-level structural delta instruction referencing the base [`CanonicalBook`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ChapterDeltaOp {
    /// Reuses an entire chapter verbatim from `base.chapters[base_chapter_index]`.
    ReuseBaseChapter {
        base_chapter_index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Reconstructs a revised chapter by patching `base.chapters[base_chapter_index]` at block granularity.
    PatchChapter {
        base_chapter_index: u32,
        id: String,
        title: String,
        block_ops: Vec<BlockDeltaOp>,
    },
    /// Stores a completely new chapter verbatim.
    FullChapter { chapter: CanonicalChapter },
}

/// Cryptographically bound structural patch transforming a base [`CanonicalBook`] into a target edition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditionDelta {
    pub schema_version: u32,
    pub work_cluster_id: String,
    pub base_edition_id: String,
    pub target_edition_id: String,
    pub metadata: BookMetadata,
    pub style_preset: StylePreset,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_overrides: Vec<StyleOverride>,
    pub provenance: ProvenanceRecord,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<AssetRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toc: Vec<TocEntry>,
    pub chapter_ops: Vec<ChapterDeltaOp>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub footnotes: BTreeMap<String, Vec<Block>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facsimile_fallbacks: Vec<FacsimilePageRef>,
}

/// Quantitative summary of a computed [`EditionDelta`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditionDeltaStats {
    pub base_cbor_bytes: usize,
    pub target_cbor_bytes: usize,
    pub delta_cbor_bytes: usize,
    pub reused_chapters: usize,
    pub patched_chapters: usize,
    pub full_chapters: usize,
    pub copied_blocks: usize,
    pub inserted_blocks: usize,
    /// Size savings relative to storing `target` in full, in basis points (`0..=10_000`, e.g. `8500` = `85.00%` saved).
    pub savings_bps: u16,
}

/// Computes a deterministic structural [`EditionDelta`] transforming `base` into `target`.
pub fn compute_edition_delta(
    base: &CanonicalBook,
    target: &CanonicalBook,
) -> Result<EditionDelta, CanonicalError> {
    let base_id = resolve_edition_id(base)?;
    let target_id = resolve_edition_id(target)?;

    // Precompute exact canonical CBOR SHA-256 digests for every base chapter and every base block
    let mut scratch: Vec<u8> = Vec::with_capacity(4096);
    let mut base_chapter_exact: HashMap<[u8; 32], usize> = HashMap::new();
    let mut base_block_hashes: Vec<Vec<[u8; 32]>> = Vec::with_capacity(base.chapters.len());
    let mut block_to_chapters: HashMap<[u8; 32], Vec<usize>> = HashMap::new();

    for (ch_idx, ch) in base.chapters.iter().enumerate() {
        let ch_blocks_digest = hash_blocks_with_scratch(&ch.blocks, &mut scratch)?;
        base_chapter_exact.entry(ch_blocks_digest).or_insert(ch_idx);

        let mut hashes = Vec::with_capacity(ch.blocks.len());
        for blk in &ch.blocks {
            let bh = hash_block_with_scratch(blk, &mut scratch)?;
            hashes.push(bh);
            let list = block_to_chapters.entry(bh).or_default();
            if list.last().copied() != Some(ch_idx) {
                list.push(ch_idx);
            }
        }
        base_block_hashes.push(hashes);
    }

    let mut chapter_ops = Vec::with_capacity(target.chapters.len());

    for tgt_ch in &target.chapters {
        // 1. Exact whole-chapter reuse?
        let tgt_blocks_digest = hash_blocks_with_scratch(&tgt_ch.blocks, &mut scratch)?;
        if let Some(&base_idx) = base_chapter_exact.get(&tgt_blocks_digest) {
            let base_ch = &base.chapters[base_idx];
            chapter_ops.push(ChapterDeltaOp::ReuseBaseChapter {
                base_chapter_index: base_idx as u32,
                id: (tgt_ch.id != base_ch.id).then(|| tgt_ch.id.clone()),
                title: (tgt_ch.title != base_ch.title).then(|| tgt_ch.title.clone()),
            });
            continue;
        }

        // 2. Find best-matching base chapter by shared block hashes
        let mut tgt_hashes = Vec::with_capacity(tgt_ch.blocks.len());
        let mut candidate_votes: HashMap<usize, usize> = HashMap::new();
        for blk in &tgt_ch.blocks {
            let bh = hash_block_with_scratch(blk, &mut scratch)?;
            tgt_hashes.push(bh);
            if let Some(ch_list) = block_to_chapters.get(&bh) {
                for &ci in ch_list {
                    *candidate_votes.entry(ci).or_insert(0) += 1;
                }
            }
        }

        let best_candidate = candidate_votes
            .into_iter()
            .max_by(|(idx_a, votes_a), (idx_b, votes_b)| {
                votes_a.cmp(votes_b).then_with(|| idx_b.cmp(idx_a))
            });

        if let Some((best_base_idx, shared_hits)) = best_candidate {
            let denom = tgt_ch.blocks.len().max(1);
            let overlap_bps = (shared_hits * 10_000) / denom;
            if overlap_bps >= MIN_PATCH_OVERLAP_BPS {
                let block_ops = diff_chapter_blocks(
                    &base_block_hashes[best_base_idx],
                    &tgt_hashes,
                    &tgt_ch.blocks,
                );
                chapter_ops.push(ChapterDeltaOp::PatchChapter {
                    base_chapter_index: best_base_idx as u32,
                    id: tgt_ch.id.clone(),
                    title: tgt_ch.title.clone(),
                    block_ops,
                });
                continue;
            }
        }

        // 3. Fallback: brand-new chapter stored verbatim
        chapter_ops.push(ChapterDeltaOp::FullChapter {
            chapter: tgt_ch.clone(),
        });
    }

    Ok(EditionDelta {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: target.work_cluster_id.clone(),
        base_edition_id: base_id,
        target_edition_id: target_id,
        metadata: target.metadata.clone(),
        style_preset: target.style_preset,
        style_overrides: target.style_overrides.clone(),
        provenance: target.provenance.clone(),
        assets: target.assets.clone(),
        toc: target.toc.clone(),
        chapter_ops,
        footnotes: target.footnotes.clone(),
        facsimile_fallbacks: target.facsimile_fallbacks.clone(),
    })
}

/// Maximum allowed chapter count produced by [`apply_edition_delta`].
pub const MAX_DELTA_CHAPTERS: usize = 8_192;
/// Maximum allowed total block count produced by [`apply_edition_delta`].
pub const MAX_DELTA_TOTAL_BLOCKS: usize = 250_000;
/// Maximum allowed estimated memory footprint (`64 MiB`) reconstructed by [`apply_edition_delta`].
pub const MAX_DELTA_RECONSTRUCTED_BYTES: usize = 64 * 1024 * 1024;

fn estimate_inline_bytes(inline: &crate::model::Inline) -> usize {
    use crate::model::Inline;
    let base = 32usize;
    match inline {
        Inline::Text { v } | Inline::Code { v } => base.saturating_add(v.len()),
        Inline::Emphasis { c }
        | Inline::Strong { c }
        | Inline::Superscript { c }
        | Inline::Subscript { c } => c
            .iter()
            .fold(base, |acc, x| acc.saturating_add(estimate_inline_bytes(x))),
        Inline::MathInline { source, .. } => base.saturating_add(source.len()),
        Inline::FootnoteRef { id } => base.saturating_add(id.len()),
        Inline::Link { href, c } => c.iter().fold(base.saturating_add(href.len()), |acc, x| {
            acc.saturating_add(estimate_inline_bytes(x))
        }),
        Inline::InlineImage { asset_sha256, alt } => base
            .saturating_add(asset_sha256.len())
            .saturating_add(alt.len()),
        Inline::SoftBreak => base,
    }
}

fn estimate_inlines_bytes(inlines: &[crate::model::Inline]) -> usize {
    inlines
        .iter()
        .fold(0usize, |acc, x| acc.saturating_add(estimate_inline_bytes(x)))
}

fn estimate_block_bytes(block: &Block) -> usize {
    let base = 64usize;
    match block {
        Block::Heading { id, c, .. } => base
            .saturating_add(id.as_deref().map_or(0, str::len))
            .saturating_add(estimate_inlines_bytes(c)),
        Block::Paragraph { c, .. } => base.saturating_add(estimate_inlines_bytes(c)),
        Block::BlockQuote { blocks } => blocks
            .iter()
            .fold(base, |acc, b| acc.saturating_add(estimate_block_bytes(b))),
        Block::Poem { title, stanzas } => {
            let mut sum = base.saturating_add(title.as_deref().map_or(0, estimate_inlines_bytes));
            for stanza in stanzas {
                for line in stanza {
                    sum = sum.saturating_add(estimate_inlines_bytes(line));
                }
            }
            sum
        }
        Block::CodeBlock { language, code } => base
            .saturating_add(language.as_deref().map_or(0, str::len))
            .saturating_add(code.len()),
        Block::MathBlock { source, label, .. } => base
            .saturating_add(source.len())
            .saturating_add(label.as_deref().map_or(0, str::len)),
        Block::Table {
            caption,
            headers,
            rows,
        } => {
            let mut sum =
                base.saturating_add(caption.as_deref().map_or(0, estimate_inlines_bytes));
            for row in headers.iter().chain(rows.iter()) {
                for cell in row {
                    sum = sum.saturating_add(estimate_inlines_bytes(cell));
                }
            }
            sum
        }
        Block::List { items, .. } => {
            let mut sum = base;
            for item in items {
                for b in item {
                    sum = sum.saturating_add(estimate_block_bytes(b));
                }
            }
            sum
        }
        Block::Figure {
            asset_sha256,
            alt,
            caption,
            ..
        } => base
            .saturating_add(asset_sha256.len())
            .saturating_add(alt.len())
            .saturating_add(caption.as_deref().map_or(0, estimate_inlines_bytes)),
        Block::PageBreak { print_label, .. } => base.saturating_add(print_label.len()),
        Block::ThematicBreak => base,
    }
}

/// Reconstructs the target [`CanonicalBook`] from `base` + `delta`, strictly verifying both
/// `base.edition_id`, reconstruction resource budgets, and the target `edition_id` SHA-256 hash.
pub fn apply_edition_delta(
    base: &CanonicalBook,
    delta: &EditionDelta,
) -> Result<CanonicalBook, CanonicalError> {
    if delta.schema_version != RBOOK_SCHEMA_VERSION {
        return Err(CanonicalError::Delta(format!(
            "unsupported delta schema version {}",
            delta.schema_version
        )));
    }
    if delta.chapter_ops.len() > MAX_DELTA_CHAPTERS {
        return Err(CanonicalError::Delta(format!(
            "delta chapter_ops count {} exceeds safety limit {MAX_DELTA_CHAPTERS}",
            delta.chapter_ops.len()
        )));
    }
    let actual_base_id = resolve_edition_id(base)?;
    if actual_base_id != delta.base_edition_id {
        return Err(CanonicalError::IntegrityMismatch {
            expected: delta.base_edition_id.clone(),
            actual: actual_base_id,
        });
    }

    // Precompute O(1) prefix sums of estimated block sizes per base chapter so repeated
    // ReuseBaseChapter / CopyBaseRange ops are charged before any cloning occurs.
    let mut base_block_prefix: Vec<Vec<usize>> = Vec::with_capacity(base.chapters.len());
    for ch in &base.chapters {
        let mut prefix = Vec::with_capacity(ch.blocks.len() + 1);
        prefix.push(0usize);
        let mut acc = 0usize;
        for b in &ch.blocks {
            acc = acc.saturating_add(estimate_block_bytes(b));
            prefix.push(acc);
        }
        base_block_prefix.push(prefix);
    }

    let mut total_blocks = 0usize;
    let mut total_est_bytes = 0usize;
    let mut charge_budget = |add_blocks: usize, add_bytes: usize| -> Result<(), CanonicalError> {
        let next_blocks = total_blocks.saturating_add(add_blocks);
        if next_blocks > MAX_DELTA_TOTAL_BLOCKS {
            return Err(CanonicalError::Delta(format!(
                "delta reconstructed block count {next_blocks} exceeds safety limit {MAX_DELTA_TOTAL_BLOCKS}"
            )));
        }
        let next_bytes = total_est_bytes.saturating_add(add_bytes);
        if next_bytes > MAX_DELTA_RECONSTRUCTED_BYTES {
            return Err(CanonicalError::Delta(format!(
                "delta reconstructed size {next_bytes} exceeds safety limit {MAX_DELTA_RECONSTRUCTED_BYTES}"
            )));
        }
        total_blocks = next_blocks;
        total_est_bytes = next_bytes;
        Ok(())
    };

    let mut chapters = Vec::with_capacity(delta.chapter_ops.len().min(1024));
    for op in &delta.chapter_ops {
        match op {
            ChapterDeltaOp::ReuseBaseChapter {
                base_chapter_index,
                id,
                title,
            } => {
                let idx = *base_chapter_index as usize;
                let base_ch = base.chapters.get(idx).ok_or_else(|| {
                    CanonicalError::Delta(format!(
                        "base_chapter_index {base_chapter_index} out of bounds (len {})",
                        base.chapters.len()
                    ))
                })?;
                let id_len = id.as_deref().unwrap_or(&base_ch.id).len();
                let title_len = title.as_deref().unwrap_or(&base_ch.title).len();
                let ch_bytes = base_block_prefix[idx]
                    .last()
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(id_len)
                    .saturating_add(title_len)
                    .saturating_add(64);
                charge_budget(base_ch.blocks.len(), ch_bytes)?;
                chapters.push(CanonicalChapter {
                    id: id.clone().unwrap_or_else(|| base_ch.id.clone()),
                    title: title.clone().unwrap_or_else(|| base_ch.title.clone()),
                    blocks: base_ch.blocks.clone(),
                });
            }
            ChapterDeltaOp::PatchChapter {
                base_chapter_index,
                id,
                title,
                block_ops,
            } => {
                let idx = *base_chapter_index as usize;
                let base_ch = base.chapters.get(idx).ok_or_else(|| {
                    CanonicalError::Delta(format!(
                        "base_chapter_index {base_chapter_index} out of bounds (len {})",
                        base.chapters.len()
                    ))
                })?;
                let prefix = &base_block_prefix[idx];
                charge_budget(0, id.len().saturating_add(title.len()).saturating_add(64))?;
                let mut blocks = Vec::new();
                for bop in block_ops {
                    match bop {
                        BlockDeltaOp::CopyBaseRange { start, len } => {
                            let s = *start as usize;
                            let e = s.checked_add(*len as usize).ok_or_else(|| {
                                CanonicalError::Delta("CopyBaseRange index overflow".into())
                            })?;
                            if e > base_ch.blocks.len() {
                                return Err(CanonicalError::Delta(format!(
                                    "CopyBaseRange {s}..{e} exceeds base chapter block count {}",
                                    base_ch.blocks.len()
                                )));
                            }
                            let range_bytes = prefix[e].saturating_sub(prefix[s]);
                            charge_budget(*len as usize, range_bytes)?;
                            blocks.extend_from_slice(&base_ch.blocks[s..e]);
                        }
                        BlockDeltaOp::InsertBlocks { blocks: inserted } => {
                            let ins_bytes = inserted
                                .iter()
                                .fold(0usize, |acc, b| acc.saturating_add(estimate_block_bytes(b)));
                            charge_budget(inserted.len(), ins_bytes)?;
                            blocks.extend_from_slice(inserted);
                        }
                    }
                }
                chapters.push(CanonicalChapter {
                    id: id.clone(),
                    title: title.clone(),
                    blocks,
                });
            }
            ChapterDeltaOp::FullChapter { chapter } => {
                let ch_bytes = chapter
                    .blocks
                    .iter()
                    .fold(
                        chapter
                            .id
                            .len()
                            .saturating_add(chapter.title.len())
                            .saturating_add(64),
                        |acc, b| acc.saturating_add(estimate_block_bytes(b)),
                    );
                charge_budget(chapter.blocks.len(), ch_bytes)?;
                chapters.push(chapter.clone());
            }
        }
    }

    let reconstructed = CanonicalBook {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: delta.work_cluster_id.clone(),
        edition_id: delta.target_edition_id.clone(),
        metadata: delta.metadata.clone(),
        style_preset: delta.style_preset,
        style_overrides: delta.style_overrides.clone(),
        provenance: delta.provenance.clone(),
        assets: delta.assets.clone(),
        toc: delta.toc.clone(),
        chapters,
        footnotes: delta.footnotes.clone(),
        facsimile_fallbacks: delta.facsimile_fallbacks.clone(),
    };

    reconstructed.verify_edition_id()?;
    // Ensure edition_id matches the delta's declared target_edition_id
    if reconstructed.edition_id != delta.target_edition_id {
        return Err(CanonicalError::IntegrityMismatch {
            expected: delta.target_edition_id.clone(),
            actual: reconstructed.edition_id,
        });
    }
    Ok(reconstructed)
}

/// Computes compression/deduplication statistics for an [`EditionDelta`].
pub fn compute_delta_stats(
    base: &CanonicalBook,
    target: &CanonicalBook,
    delta: &EditionDelta,
) -> Result<EditionDeltaStats, CanonicalError> {
    let mut buf = Vec::with_capacity(4096);
    encode_canonical_book_cbor_into(base, true, &mut buf)?;
    let base_cbor_bytes = buf.len();
    buf.clear();
    encode_canonical_book_cbor_into(target, true, &mut buf)?;
    let target_cbor_bytes = buf.len();
    buf.clear();
    encode_edition_delta_cbor_into(delta, &mut buf)?;
    let delta_cbor_bytes = buf.len();

    let mut reused_chapters = 0usize;
    let mut patched_chapters = 0usize;
    let mut full_chapters = 0usize;
    let mut copied_blocks = 0usize;
    let mut inserted_blocks = 0usize;

    for op in &delta.chapter_ops {
        match op {
            ChapterDeltaOp::ReuseBaseChapter {
                base_chapter_index, ..
            } => {
                reused_chapters += 1;
                if let Some(ch) = base.chapters.get(*base_chapter_index as usize) {
                    copied_blocks += ch.blocks.len();
                }
            }
            ChapterDeltaOp::PatchChapter { block_ops, .. } => {
                patched_chapters += 1;
                for bop in block_ops {
                    match bop {
                        BlockDeltaOp::CopyBaseRange { len, .. } => copied_blocks += *len as usize,
                        BlockDeltaOp::InsertBlocks { blocks } => inserted_blocks += blocks.len(),
                    }
                }
            }
            ChapterDeltaOp::FullChapter { chapter } => {
                full_chapters += 1;
                inserted_blocks += chapter.blocks.len();
            }
        }
    }

    let savings_bps = if target_cbor_bytes == 0 || delta_cbor_bytes >= target_cbor_bytes {
        0
    } else {
        (((target_cbor_bytes - delta_cbor_bytes) * 10_000) / target_cbor_bytes) as u16
    };

    Ok(EditionDeltaStats {
        base_cbor_bytes,
        target_cbor_bytes,
        delta_cbor_bytes,
        reused_chapters,
        patched_chapters,
        full_chapters,
        copied_blocks,
        inserted_blocks,
        savings_bps,
    })
}

/// Encodes an [`EditionDelta`] into an integrity-verified `.rdelta` frame (`"RBD1"`).
pub fn encode_edition_delta(delta: &EditionDelta) -> Result<Vec<u8>, CanonicalError> {
    let mut frame = Vec::with_capacity(RDELTA_HEADER_LEN + 1024);
    frame.extend_from_slice(RDELTA_MAGIC);
    frame.extend_from_slice(&delta.schema_version.to_le_bytes());
    frame.extend_from_slice(&[0u8; 32]);
    encode_edition_delta_cbor_into(delta, &mut frame)?;
    let digest: [u8; 32] = Sha256::digest(&frame[RDELTA_HEADER_LEN..]).into();
    frame[8..40].copy_from_slice(&digest);
    Ok(frame)
}

/// Decodes and integrity-verifies a standalone `.rdelta` frame (`"RBD1"`).
pub fn decode_edition_delta(bytes: &[u8]) -> Result<EditionDelta, CanonicalError> {
    if bytes.len() < RDELTA_HEADER_LEN {
        return Err(CanonicalError::InvalidFrame(format!(
            ".rdelta buffer too small ({} bytes < {RDELTA_HEADER_LEN})",
            bytes.len()
        )));
    }
    if &bytes[0..4] != RDELTA_MAGIC {
        return Err(CanonicalError::InvalidFrame(
            "missing 'RBD1' magic header".into(),
        ));
    }
    let schema_ver = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if schema_ver != RBOOK_SCHEMA_VERSION {
        return Err(CanonicalError::InvalidFrame(format!(
            "unsupported .rdelta schema version {schema_ver}"
        )));
    }
    let expected_sha = hex::encode(&bytes[8..40]);
    let payload = &bytes[40..];
    let actual_sha = hex::encode(Sha256::digest(payload));
    if actual_sha != expected_sha {
        return Err(CanonicalError::IntegrityMismatch {
            expected: expected_sha,
            actual: actual_sha,
        });
    }
    decode_edition_delta_cbor(payload)
}

/// Greedy-anchored block diff producing minimal coalesced `CopyBaseRange` & `InsertBlocks` ops.
///
/// Runs in $O(N + M)$ average time even on huge chapters with thousands of paragraphs,
/// preferring contiguous forward runs to keep delta metadata tiny.
fn diff_chapter_blocks(
    base_hashes: &[[u8; 32]],
    target_hashes: &[[u8; 32]],
    target_blocks: &[Block],
) -> Vec<BlockDeltaOp> {
    let mut base_positions: HashMap<[u8; 32], Vec<usize>> = HashMap::new();
    for (idx, &h) in base_hashes.iter().enumerate() {
        base_positions.entry(h).or_default().push(idx);
    }

    let mut ops: Vec<BlockDeltaOp> = Vec::new();
    let mut pending_inserts: Vec<Block> = Vec::new();
    let mut t_idx = 0usize;
    let mut base_cursor = 0usize;

    let flush_inserts = |pending: &mut Vec<Block>, ops: &mut Vec<BlockDeltaOp>| {
        if !pending.is_empty() {
            ops.push(BlockDeltaOp::InsertBlocks {
                blocks: std::mem::take(pending),
            });
        }
    };

    while t_idx < target_hashes.len() {
        let h = target_hashes[t_idx];
        if let Some(positions) = base_positions.get(&h) {
            // Choose the match yielding the longest contiguous run (preferring >= base_cursor)
            let mut best_pos = positions[0];
            let mut best_run = 0usize;
            for &pos in positions {
                let mut run = 0usize;
                while pos + run < base_hashes.len()
                    && t_idx + run < target_hashes.len()
                    && base_hashes[pos + run] == target_hashes[t_idx + run]
                {
                    run += 1;
                }
                let better = run > best_run
                    || (run == best_run && pos >= base_cursor && best_pos < base_cursor);
                if better {
                    best_run = run;
                    best_pos = pos;
                }
            }

            if best_run > 0 {
                flush_inserts(&mut pending_inserts, &mut ops);
                // Coalesce adjacent CopyBaseRange if contiguous
                let merged = if let Some(BlockDeltaOp::CopyBaseRange { start, len }) = ops.last_mut()
                {
                    if (*start as usize) + (*len as usize) == best_pos {
                        *len += best_run as u32;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !merged {
                    ops.push(BlockDeltaOp::CopyBaseRange {
                        start: best_pos as u32,
                        len: best_run as u32,
                    });
                }
                t_idx += best_run;
                base_cursor = best_pos + best_run;
                continue;
            }
        }

        pending_inserts.push(target_blocks[t_idx].clone());
        t_idx += 1;
    }

    flush_inserts(&mut pending_inserts, &mut ops);
    ops
}

fn hash_block_with_scratch(block: &Block, scratch: &mut Vec<u8>) -> Result<[u8; 32], CanonicalError> {
    scratch.clear();
    encode_block_cbor_into(block, scratch)?;
    Ok(Sha256::digest(&*scratch).into())
}

fn hash_blocks_with_scratch(
    blocks: &[Block],
    scratch: &mut Vec<u8>,
) -> Result<[u8; 32], CanonicalError> {
    scratch.clear();
    encode_blocks_cbor_into(blocks, scratch)?;
    Ok(Sha256::digest(&*scratch).into())
}

fn resolve_edition_id(book: &CanonicalBook) -> Result<String, CanonicalError> {
    if !book.edition_id.trim().is_empty() {
        return Ok(book.edition_id.clone());
    }
    let mut buf = Vec::with_capacity(1024);
    encode_canonical_book_cbor_into(book, false, &mut buf)?;
    Ok(hex::encode(Sha256::digest(&buf)))
}
