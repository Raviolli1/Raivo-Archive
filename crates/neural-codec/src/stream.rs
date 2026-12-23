//! `RNS1` — Seekable Chapter-Chunked Metadata-Conditioned `NeuralAns` Bitstream Format.
//!
//! Wire layout:
//! ```text
//! [0..4)     Magic: "RNS1"
//! [4]        Version: 1
//! [5]        Flags: bit 0 = inline conditioning prompt present (self-contained for bt-slicer)
//! [6..8)     Chunk count (u16 LE)
//! [8..12)    Total uncompressed bytes (u32 LE)
//! [12..14)   Inline prompt length in bytes (u16 LE, 0 when external CatalogDocument prompt is used)
//! [14..14+P] UTF-8 canonical conditioning prompt (when inline flag set)
//! [table]    For each chunk i in 0..chunk_count:
//!              uncompressed_len: u32 LE
//!              compressed_len:   u32 LE
//! [payloads] Concatenated independent 32-bit rANS bitstreams (parallel-decodable!)
//! ```
//!
//! Each chapter-sized chunk (`8–32 KiB`, default `16 KiB`) resets the Int8 RWKV state, feeds the
//! exact same free metadata conditioning prefix (`[lang=...][year=...][is_stem=...][author=...][title=...]`),
//! and encodes/decodes independently in parallel via `rayon`, allowing millisecond random access
//! to any chapter without decoding preceding chapters.

use canonical_ir::CanonicalBook;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::error::NeuralCodecError;
use crate::model::RnlmModel;
use crate::rans::{encode_rans_symbols, RansDecoder, RansSymbol};

/// 4-byte magic identifying a seekable `NeuralAns` bitstream.
pub const RNS1_MAGIC: &[u8; 4] = b"RNS1";
pub const RNS1_VERSION: u8 = 1;
/// Header flag: UTF-8 conditioning prompt is embedded inline so `bt-slicer` can decode standalone.
pub const RNS1_FLAG_INLINE_PROMPT: u8 = 1 << 0;
/// Fixed prefix length before inline prompt + chunk table.
pub const RNS1_FIXED_HEADER_LEN: usize = 14;
/// Default independent chapter-chunk size (`16 KiB`, right in the `8–32 KiB` sweet spot).
pub const DEFAULT_NEURAL_CHUNK_BYTES: usize = 16 * 1024;
/// Minimum allowed chunk size (`1 KiB`).
pub const MIN_NEURAL_CHUNK_BYTES: usize = 1_024;
/// Maximum allowed chunk size (`128 KiB`).
pub const MAX_NEURAL_CHUNK_BYTES: usize = 128 * 1024;
/// Maximum allowed conditioning prompt size (`1 KiB`) to stop CPU amplification across chunks.
pub const MAX_RNS1_PROMPT_BYTES: usize = 1_024;
/// Maximum allowed chunks per `RNS1` stream (`4,096`).
pub const MAX_RNS1_CHUNKS: usize = 4_096;
/// Maximum allowed total uncompressed bytes per `RNS1` stream (`64 MiB`).
pub const MAX_RNS1_TOTAL_UNCOMPRESSED: usize = 64 * 1024 * 1024;

/// Cheap metadata extracted from `CatalogDocument` or `CanonicalBook` prepended as a free
/// conditioning prompt before coding every independent chapter chunk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConditioningMetadata {
    pub language: Option<String>,
    pub year: Option<i64>,
    pub is_stem: bool,
    pub domain: Option<String>,
    pub author: Option<String>,
    pub title: Option<String>,
}

impl ConditioningMetadata {
    /// Extracts deterministic conditioning metadata from a [`CanonicalBook`].
    pub fn from_canonical_book(book: &CanonicalBook) -> Self {
        Self {
            language: book.metadata.language.clone(),
            year: book.metadata.year,
            is_stem: book.metadata.is_stem,
            domain: book
                .metadata
                .domain
                .clone()
                .or_else(|| book.metadata.subjects.first().cloned()),
            author: book.metadata.authors.first().cloned(),
            title: (!book.metadata.title.trim().is_empty()).then(|| book.metadata.title.clone()),
        }
    }

    /// Formats the canonical, deterministic UTF-8 conditioning prompt bytes fed to the Int8 RWKV
    /// predictor before coding byte 0 of every independent chunk.
    ///
    /// Example: `[lang=en][year=1962][is_stem=true][domain=physics][author=R. Feynman][title=Statistical Mechanics]\n`
    pub fn format_prompt(&self) -> Vec<u8> {
        let mut s = String::with_capacity(96);
        let lang = self
            .language
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("und");
        s.push_str("[lang=");
        push_sanitized(&mut s, lang, 16);
        s.push(']');

        if let Some(y) = self.year {
            s.push_str("[year=");
            s.push_str(&y.to_string());
            s.push(']');
        }

        s.push_str("[is_stem=");
        s.push_str(if self.is_stem { "true" } else { "false" });
        s.push(']');

        if let Some(dom) = self
            .domain
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            s.push_str("[domain=");
            push_sanitized(&mut s, dom, 32);
            s.push(']');
        }

        if let Some(author) = self
            .author
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            s.push_str("[author=");
            push_sanitized(&mut s, author, 64);
            s.push(']');
        }

        if let Some(title) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            s.push_str("[title=");
            push_sanitized(&mut s, title, 96);
            s.push(']');
        }

        s.push('\n');
        s.into_bytes()
    }
}

fn push_sanitized(out: &mut String, input: &str, max_chars: usize) {
    for ch in input.chars().take(max_chars) {
        if matches!(ch, '[' | ']' | '\r' | '\n' | '\0') {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
}

/// Chunk directory entry inside an `RNS1` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rns1ChunkEntry {
    pub uncompressed_len: u32,
    pub compressed_len: u32,
    pub payload_offset: usize,
}

/// Parsed seekable `RNS1` header + chunk offset table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rns1Header {
    pub flags: u8,
    pub total_uncompressed_len: u32,
    pub inline_prompt: Option<Vec<u8>>,
    pub chunks: Vec<Rns1ChunkEntry>,
}

/// Inspects an `RNS1` bitstream header and seek table in $O(\text{chunk\_count})$ without decoding payloads.
pub fn inspect_rns1_header(stream: &[u8]) -> Result<Rns1Header, NeuralCodecError> {
    if stream.len() < RNS1_FIXED_HEADER_LEN {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "RNS1 buffer too small ({} < {RNS1_FIXED_HEADER_LEN})",
            stream.len()
        )));
    }
    if &stream[0..4] != RNS1_MAGIC {
        return Err(NeuralCodecError::InvalidBitstream(
            "missing RNS1 bitstream magic".into(),
        ));
    }
    let version = stream[4];
    if version != RNS1_VERSION {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "unsupported RNS1 version {version}"
        )));
    }
    let flags = stream[5];
    let chunk_count = u16::from_le_bytes([stream[6], stream[7]]) as usize;
    let total_uncompressed_len = u32::from_le_bytes(stream[8..12].try_into().unwrap());
    let prompt_len = u16::from_le_bytes([stream[12], stream[13]]) as usize;

    if chunk_count > MAX_RNS1_CHUNKS {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "RNS1 chunk_count {chunk_count} exceeds safety limit {MAX_RNS1_CHUNKS}"
        )));
    }
    if total_uncompressed_len as usize > MAX_RNS1_TOTAL_UNCOMPRESSED {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "RNS1 total_uncompressed_len {total_uncompressed_len} exceeds safety limit {MAX_RNS1_TOTAL_UNCOMPRESSED}"
        )));
    }
    if prompt_len > MAX_RNS1_PROMPT_BYTES {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "RNS1 prompt_len {prompt_len} exceeds safety limit {MAX_RNS1_PROMPT_BYTES}"
        )));
    }

    let mut cursor = RNS1_FIXED_HEADER_LEN;
    let prompt_end = cursor
        .checked_add(prompt_len)
        .ok_or_else(|| NeuralCodecError::InvalidBitstream("RNS1 prompt offset overflow".into()))?;
    if prompt_end > stream.len() {
        return Err(NeuralCodecError::InvalidBitstream(
            "truncated RNS1 inline prompt".into(),
        ));
    }
    let inline_prompt = if (flags & RNS1_FLAG_INLINE_PROMPT) != 0 {
        let p = stream[cursor..prompt_end].to_vec();
        cursor = prompt_end;
        Some(p)
    } else if prompt_len == 0 {
        None
    } else {
        return Err(NeuralCodecError::InvalidBitstream(
            "non-zero prompt_len without inline flag".into(),
        ));
    };

    let table_bytes = chunk_count
        .checked_mul(8)
        .ok_or_else(|| NeuralCodecError::InvalidBitstream("RNS1 chunk table overflow".into()))?;
    let mut payload_offset = cursor
        .checked_add(table_bytes)
        .ok_or_else(|| NeuralCodecError::InvalidBitstream("RNS1 table offset overflow".into()))?;
    if payload_offset > stream.len() {
        return Err(NeuralCodecError::InvalidBitstream(
            "truncated RNS1 chunk table".into(),
        ));
    }
    let mut chunks = Vec::with_capacity(chunk_count.min(1024));
    let mut sum_uncomp = 0u64;
    for _ in 0..chunk_count {
        let uncompressed_len = u32::from_le_bytes(stream[cursor..cursor + 4].try_into().unwrap());
        let compressed_len = u32::from_le_bytes(stream[cursor + 4..cursor + 8].try_into().unwrap());
        cursor += 8;
        if uncompressed_len == 0 || uncompressed_len as usize > MAX_NEURAL_CHUNK_BYTES {
            return Err(NeuralCodecError::InvalidBitstream(format!(
                "RNS1 chunk uncompressed_len {uncompressed_len} out of bounds (1..={MAX_NEURAL_CHUNK_BYTES})"
            )));
        }
        if compressed_len < 4 {
            return Err(NeuralCodecError::InvalidBitstream(format!(
                "RNS1 chunk compressed_len {compressed_len} smaller than 4-byte rANS state"
            )));
        }
        let end = payload_offset
            .checked_add(compressed_len as usize)
            .ok_or_else(|| {
                NeuralCodecError::InvalidBitstream("chunk payload offset overflow".into())
            })?;
        if end > stream.len() {
            return Err(NeuralCodecError::InvalidBitstream(
                "RNS1 chunk payload extends beyond buffer".into(),
            ));
        }
        chunks.push(Rns1ChunkEntry {
            uncompressed_len,
            compressed_len,
            payload_offset,
        });
        payload_offset = end;
        sum_uncomp = sum_uncomp
            .checked_add(uncompressed_len as u64)
            .ok_or_else(|| {
                NeuralCodecError::InvalidBitstream("RNS1 uncompressed sum overflow".into())
            })?;
        if sum_uncomp > MAX_RNS1_TOTAL_UNCOMPRESSED as u64 {
            return Err(NeuralCodecError::InvalidBitstream(format!(
                "RNS1 cumulative uncompressed size {sum_uncomp} exceeds safety limit {MAX_RNS1_TOTAL_UNCOMPRESSED}"
            )));
        }
    }

    if sum_uncomp != total_uncompressed_len as u64 {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "chunk lengths sum to {sum_uncomp} != header total {total_uncompressed_len}"
        )));
    }
    if payload_offset != stream.len() {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "trailing {} unexpected bytes in RNS1 stream",
            stream.len() - payload_offset
        )));
    }

    Ok(Rns1Header {
        flags,
        total_uncompressed_len,
        inline_prompt,
        chunks,
    })
}

/// Compresses `raw` into a seekable, parallel-decodable `RNS1` bitstream split into independent
/// `chunk_size`-byte chunks conditioned on optional `metadata`.
///
/// - `embed_prompt = true`: embeds the tiny (~60 B) UTF-8 conditioning prompt inline so `bt-slicer`
///   can decode standalone from any single BitTorrent piece.
/// - `embed_prompt = false`: omits the prompt from the stream (0 overhead!) — caller supplies the
///   exact same `CatalogDocument` [`ConditioningMetadata`] on decode.
pub fn compress_chunked(
    model: &RnlmModel,
    raw: &[u8],
    chunk_size: usize,
    metadata: Option<&ConditioningMetadata>,
    embed_prompt: bool,
) -> Result<Vec<u8>, NeuralCodecError> {
    let cs = chunk_size.clamp(MIN_NEURAL_CHUNK_BYTES, MAX_NEURAL_CHUNK_BYTES);
    let prompt_bytes = metadata.map(ConditioningMetadata::format_prompt).unwrap_or_default();
    if prompt_bytes.len() > MAX_RNS1_PROMPT_BYTES {
        return Err(NeuralCodecError::InvalidConfig(format!(
            "conditioning prompt exceeds {MAX_RNS1_PROMPT_BYTES} bytes"
        )));
    }
    if raw.len() > MAX_RNS1_TOTAL_UNCOMPRESSED {
        return Err(NeuralCodecError::InvalidConfig(format!(
            "payload length {} exceeds safety limit {MAX_RNS1_TOTAL_UNCOMPRESSED}",
            raw.len()
        )));
    }

    let raw_chunks: Vec<&[u8]> = if raw.is_empty() {
        Vec::new()
    } else {
        raw.chunks(cs).collect()
    };
    if raw_chunks.len() > MAX_RNS1_CHUNKS {
        return Err(NeuralCodecError::InvalidConfig(format!(
            "payload requires {} chunks (max {MAX_RNS1_CHUNKS})",
            raw_chunks.len()
        )));
    }

    // Encode independent chapter chunks in parallel across CPU cores!
    let encoded_chunks: Vec<Vec<u8>> = raw_chunks
        .par_iter()
        .map(|chunk| encode_single_chunk(model, chunk, &prompt_bytes))
        .collect::<Result<Vec<_>, _>>()?;

    let flags = if embed_prompt && !prompt_bytes.is_empty() {
        RNS1_FLAG_INLINE_PROMPT
    } else {
        0u8
    };
    let stored_prompt: &[u8] = if (flags & RNS1_FLAG_INLINE_PROMPT) != 0 {
        &prompt_bytes
    } else {
        &[]
    };

    let total_payload: usize = encoded_chunks.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(
        RNS1_FIXED_HEADER_LEN + stored_prompt.len() + encoded_chunks.len() * 8 + total_payload,
    );
    out.extend_from_slice(RNS1_MAGIC);
    out.push(RNS1_VERSION);
    out.push(flags);
    out.extend_from_slice(&(encoded_chunks.len() as u16).to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&(stored_prompt.len() as u16).to_le_bytes());
    out.extend_from_slice(stored_prompt);

    for (raw_c, enc_c) in raw_chunks.iter().zip(encoded_chunks.iter()) {
        out.extend_from_slice(&(raw_c.len() as u32).to_le_bytes());
        out.extend_from_slice(&(enc_c.len() as u32).to_le_bytes());
    }
    for enc_c in encoded_chunks {
        out.extend_from_slice(&enc_c);
    }
    Ok(out)
}

/// Losslessly decompresses ALL chunks of an `RNS1` bitstream in parallel via `rayon`, verifying
/// exact `expected_uncompressed_len` (when provided) and exact rANS termination per chunk.
pub fn decompress_chunked(
    model: &RnlmModel,
    stream: &[u8],
    external_metadata: Option<&ConditioningMetadata>,
    expected_uncompressed_len: Option<usize>,
) -> Result<Vec<u8>, NeuralCodecError> {
    let hdr = inspect_rns1_header(stream)?;
    if let Some(exp) = expected_uncompressed_len {
        if hdr.total_uncompressed_len as usize != exp {
            return Err(NeuralCodecError::InvalidBitstream(format!(
                "uncompressed length mismatch: expected {exp}, header declares {}",
                hdr.total_uncompressed_len
            )));
        }
    }
    let prompt_bytes = resolve_prompt_bytes(&hdr, external_metadata);
    if prompt_bytes.len() > MAX_RNS1_PROMPT_BYTES {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "conditioning prompt length {} exceeds safety limit {MAX_RNS1_PROMPT_BYTES}",
            prompt_bytes.len()
        )));
    }
    if hdr.chunks.is_empty() {
        return Ok(Vec::new());
    }

    // Pre-warm the conditioning prefix ONCE per stream instead of once per chunk.
    let mut base_state = model.new_state();
    base_state.feed_prefix(model, &prompt_bytes);

    let decoded_chunks: Vec<Vec<u8>> = hdr
        .chunks
        .par_iter()
        .map(|entry| {
            let slice =
                &stream[entry.payload_offset..entry.payload_offset + entry.compressed_len as usize];
            decode_single_chunk_with_state(
                model,
                base_state.clone(),
                slice,
                entry.uncompressed_len as usize,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(hdr.total_uncompressed_len as usize);
    for c in decoded_chunks {
        out.extend_from_slice(&c);
    }
    Ok(out)
}

/// Random-access single-chunk decoder: decompresses ONLY `chunk_index` in milliseconds without
/// touching any other chapter chunk!
pub fn decompress_single_chunk(
    model: &RnlmModel,
    stream: &[u8],
    chunk_index: usize,
    external_metadata: Option<&ConditioningMetadata>,
) -> Result<Vec<u8>, NeuralCodecError> {
    let hdr = inspect_rns1_header(stream)?;
    let entry = hdr
        .chunks
        .get(chunk_index)
        .ok_or(NeuralCodecError::ChunkOutOfBounds {
            chunk_index,
            chunk_count: hdr.chunks.len(),
        })?;
    let prompt_bytes = resolve_prompt_bytes(&hdr, external_metadata);
    let slice =
        &stream[entry.payload_offset..entry.payload_offset + entry.compressed_len as usize];
    decode_single_chunk(model, slice, entry.uncompressed_len as usize, &prompt_bytes)
}

fn resolve_prompt_bytes(
    hdr: &Rns1Header,
    external_metadata: Option<&ConditioningMetadata>,
) -> Vec<u8> {
    if let Some(ref inline) = hdr.inline_prompt {
        inline.clone()
    } else if let Some(ext) = external_metadata {
        ext.format_prompt()
    } else {
        Vec::new()
    }
}

fn encode_single_chunk(
    model: &RnlmModel,
    chunk: &[u8],
    prompt_bytes: &[u8],
) -> Result<Vec<u8>, NeuralCodecError> {
    let mut state = model.new_state();
    state.feed_prefix(model, prompt_bytes);

    let mut symbols = Vec::with_capacity(chunk.len());
    for &b in chunk {
        let cdf = state.predict_cdf(model);
        let s = b as usize;
        symbols.push(RansSymbol {
            start: cdf[s],
            freq: cdf[s + 1] - cdf[s],
        });
        state.step_byte(model, b);
    }
    encode_rans_symbols(&symbols)
}

fn decode_single_chunk(
    model: &RnlmModel,
    encoded: &[u8],
    uncompressed_len: usize,
    prompt_bytes: &[u8],
) -> Result<Vec<u8>, NeuralCodecError> {
    if prompt_bytes.len() > MAX_RNS1_PROMPT_BYTES {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "conditioning prompt length {} exceeds safety limit {MAX_RNS1_PROMPT_BYTES}",
            prompt_bytes.len()
        )));
    }
    if uncompressed_len > MAX_NEURAL_CHUNK_BYTES {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "chunk uncompressed_len {uncompressed_len} exceeds safety limit {MAX_NEURAL_CHUNK_BYTES}"
        )));
    }
    if uncompressed_len == 0 {
        return Ok(Vec::new());
    }
    if encoded.len() < 4 {
        return Err(NeuralCodecError::InvalidBitstream(
            "rANS chunk shorter than 4-byte state".into(),
        ));
    }
    let mut state = model.new_state();
    state.feed_prefix(model, prompt_bytes);
    decode_single_chunk_with_state(model, state, encoded, uncompressed_len)
}

fn decode_single_chunk_with_state(
    model: &RnlmModel,
    mut state: crate::model::RnlmState,
    encoded: &[u8],
    uncompressed_len: usize,
) -> Result<Vec<u8>, NeuralCodecError> {
    if uncompressed_len > MAX_NEURAL_CHUNK_BYTES {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "chunk uncompressed_len {uncompressed_len} exceeds safety limit {MAX_NEURAL_CHUNK_BYTES}"
        )));
    }
    if uncompressed_len == 0 {
        return Ok(Vec::new());
    }
    if encoded.len() < 4 {
        return Err(NeuralCodecError::InvalidBitstream(
            "rANS chunk shorter than 4-byte state".into(),
        ));
    }
    let mut dec = RansDecoder::new(encoded)?;
    let mut out = Vec::with_capacity(uncompressed_len);
    for _ in 0..uncompressed_len {
        let cdf = state.predict_cdf(model);
        let byte = dec.decode_symbol(&cdf)?;
        out.push(byte);
        state.step_byte(model, byte);
    }
    dec.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::train::{train_rnlm_from_corpus, TrainRnlmOptions};

    fn make_header(flags: u8, chunks: u16, total_uncomp: u32, prompt_len: u16) -> Vec<u8> {
        let mut h = Vec::with_capacity(RNS1_FIXED_HEADER_LEN);
        h.extend_from_slice(RNS1_MAGIC);
        h.push(RNS1_VERSION);
        h.push(flags);
        h.extend_from_slice(&chunks.to_le_bytes());
        h.extend_from_slice(&total_uncomp.to_le_bytes());
        h.extend_from_slice(&prompt_len.to_le_bytes());
        h
    }

    #[test]
    fn inspect_and_decode_reject_rns1_bombs_and_prompt_amplification() {
        // 1. 4 GiB total uncompressed length
        let h_4g = make_header(0, 1, u32::MAX, 0);
        assert!(inspect_rns1_header(&h_4g)
            .unwrap_err()
            .to_string()
            .contains("safety limit"));

        // 2. 65,535 chunks CPU amplification
        let h_chunks = make_header(0, u16::MAX, 16, 0);
        assert!(inspect_rns1_header(&h_chunks)
            .unwrap_err()
            .to_string()
            .contains("chunk_count"));

        // 3. Oversized inline prompt (2048 > MAX_RNS1_PROMPT_BYTES)
        let mut h_prompt = make_header(RNS1_FLAG_INLINE_PROMPT, 0, 0, 2048);
        h_prompt.resize(RNS1_FIXED_HEADER_LEN + 2048, b'a');
        assert!(inspect_rns1_header(&h_prompt)
            .unwrap_err()
            .to_string()
            .contains("prompt_len"));

        // 4. Zero-byte padding chunk & tiny compressed_len
        let mut h_zero = make_header(0, 1, 0, 0);
        h_zero.extend_from_slice(&0u32.to_le_bytes());
        h_zero.extend_from_slice(&4u32.to_le_bytes());
        h_zero.extend_from_slice(&[0u8; 4]);
        assert!(inspect_rns1_header(&h_zero)
            .unwrap_err()
            .to_string()
            .contains("out of bounds"));

        let mut h_short_comp = make_header(0, 1, 16, 0);
        h_short_comp.extend_from_slice(&16u32.to_le_bytes());
        h_short_comp.extend_from_slice(&2u32.to_le_bytes());
        h_short_comp.extend_from_slice(&[0u8; 2]);
        assert!(inspect_rns1_header(&h_short_comp)
            .unwrap_err()
            .to_string()
            .contains("4-byte rANS"));

        // 5. Direct decode_single_chunk rejects 4 GiB length and oversized prompt without allocating
        let sample = b"hello world ".repeat(16);
        let (model, _) = train_rnlm_from_corpus(
            &[sample.as_slice()],
            &TrainRnlmOptions {
                d_model: 16,
                d_ffn: 32,
                n_layers: 1,
                epochs: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(decode_single_chunk(&model, &[0u8; 8], u32::MAX as usize, &[]).is_err());
        assert!(decode_single_chunk(&model, &[0u8; 8], 16, &vec![b'x'; MAX_RNS1_PROMPT_BYTES + 1]).is_err());
        assert!(decode_single_chunk(&model, &[0u8; 2], 16, &[]).is_err());
    }
}
