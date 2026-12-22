//! `RNS1` & `RNS2` — Seekable Chapter-Chunked Metadata-Conditioned `NeuralAns` Bitstream Formats.
//!
//! - **`RNS1` (legacy, paired with `RNLM1`):** byte-level 32-bit 12-bit rANS parallel chunks.
//! - **`RNS2` (paired with `RNLM2` / RWKV-7 `x070`):** 65k-token 64-bit 24-bit rANS seekable chunks
//!   with **lockstep batched CPU decoding** (`B = 16` streams sharing DRAM weight reads, tiled across
//!   `rayon` worker threads) and optional per-chunk inline metadata prompts for multi-book `.rpk` frames.
//!
//! `RNS2` wire layout:
//! ```text
//! [0..4)     Magic: "RNS2"
//! [4]        Version: 2
//! [5]        Flags:
//!              bit 0 (`RNS2_FLAG_INLINE_PROMPT`): shared inline conditioning prompt present
//!              bit 1 (`RNS2_FLAG_PER_CHUNK_PROMPTS`): per-chunk inline prompt table present
//! [6..8)     Chunk count (u16 LE)
//! [8..12)    Total uncompressed bytes (u32 LE)
//! [12..14)   Shared inline prompt length in bytes (u16 LE; 0 unless bit 0 set)
//! [14..14+P] Shared UTF-8 conditioning prompt (when bit 0 set)
//! [prompts]  (ONLY when bit 1 set) For each chunk i in 0..chunk_count:
//!              prompt_len: u16 LE
//!              prompt_bytes: [u8; prompt_len]
//! [table]    For each chunk i in 0..chunk_count:
//!              uncompressed_len: u32 LE
//!              token_count:      u32 LE
//!              compressed_len:   u32 LE
//! [payloads] Concatenated independent 64-bit 24-bit rANS bitstreams (lockstep-batched decodable!)
//! ```

use canonical_ir::CanonicalBook;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::error::NeuralCodecError;
use crate::model::{RnlmModel, RnlmState, RnlmV1Model, RnlmVariant};
use crate::rans::{
    encode_rans64_24bit, encode_rans_symbols, Rans64Decoder, Rans64Symbol, RansDecoder, RansSymbol,
};
use crate::rwkv7::Rwkv7Model;
use crate::tokenizer::RWKV7_BOS_TOKEN;

/// 4-byte magic identifying a legacy `RNS1` (`RNLM1`) bitstream.
pub const RNS1_MAGIC: &[u8; 4] = b"RNS1";
pub const RNS1_VERSION: u8 = 1;
/// Header flag: UTF-8 conditioning prompt is embedded inline so `bt-slicer` can decode standalone.
pub const RNS1_FLAG_INLINE_PROMPT: u8 = 1 << 0;
/// Fixed prefix length before inline prompt + chunk table.
pub const RNS1_FIXED_HEADER_LEN: usize = 14;

/// 4-byte magic identifying an `RNS2` (`RNLM2` / RWKV-7) bitstream.
pub const RNS2_MAGIC: &[u8; 4] = b"RNS2";
pub const RNS2_VERSION: u8 = 2;
/// `RNS2` header flag: one shared inline prompt conditions every chunk in the stream.
pub const RNS2_FLAG_INLINE_PROMPT: u8 = 1 << 0;
/// `RNS2` header flag: each chunk carries its own inline prompt (used for multi-book `.rpk` solid frames).
pub const RNS2_FLAG_PER_CHUNK_PROMPTS: u8 = 1 << 1;
pub const RNS2_FIXED_HEADER_LEN: usize = 14;

/// Default lockstep batch size (`B = 16` chunks advancing together per CPU worker) for `RNS2`.
pub const DEFAULT_LOCKSTEP_BATCH_SIZE: usize = 16;

/// Default independent chapter-chunk size (`16 KiB`, right in the `8–32 KiB` sweet spot).
pub const DEFAULT_NEURAL_CHUNK_BYTES: usize = 16 * 1024;
/// Minimum allowed chunk size (`1 KiB`).
pub const MIN_NEURAL_CHUNK_BYTES: usize = 1_024;
/// Maximum allowed chunk size (`128 KiB`).
pub const MAX_NEURAL_CHUNK_BYTES: usize = 128 * 1024;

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

    /// Formats the canonical, deterministic UTF-8 conditioning prompt bytes fed to the predictor
    /// before coding token/byte 0 of every independent chunk.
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

/// Chunk directory entry inside an `RNS2` header (includes exact `token_count` for lockstep decoding).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rns2ChunkEntry {
    pub uncompressed_len: u32,
    pub token_count: u32,
    pub compressed_len: u32,
    pub payload_offset: usize,
    pub inline_prompt: Option<Vec<u8>>,
}

/// Parsed seekable `RNS2` header + chunk offset table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rns2Header {
    pub flags: u8,
    pub total_uncompressed_len: u32,
    pub inline_prompt: Option<Vec<u8>>,
    pub chunks: Vec<Rns2ChunkEntry>,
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

    let mut cursor = RNS1_FIXED_HEADER_LEN;
    if cursor + prompt_len > stream.len() {
        return Err(NeuralCodecError::InvalidBitstream(
            "truncated RNS1 inline prompt".into(),
        ));
    }
    let inline_prompt = if (flags & RNS1_FLAG_INLINE_PROMPT) != 0 {
        let p = stream[cursor..cursor + prompt_len].to_vec();
        cursor += prompt_len;
        Some(p)
    } else if prompt_len == 0 {
        None
    } else {
        return Err(NeuralCodecError::InvalidBitstream(
            "non-zero prompt_len without inline flag".into(),
        ));
    };

    let table_bytes = chunk_count * 8;
    if cursor + table_bytes > stream.len() {
        return Err(NeuralCodecError::InvalidBitstream(
            "truncated RNS1 chunk table".into(),
        ));
    }
    let mut payload_offset = cursor + table_bytes;
    let mut chunks = Vec::with_capacity(chunk_count);
    let mut sum_uncomp = 0u64;
    for _ in 0..chunk_count {
        let uncompressed_len = u32::from_le_bytes(stream[cursor..cursor + 4].try_into().unwrap());
        let compressed_len = u32::from_le_bytes(stream[cursor + 4..cursor + 8].try_into().unwrap());
        cursor += 8;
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
        sum_uncomp += uncompressed_len as u64;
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

/// Inspects an `RNS2` bitstream header and seek table in $O(\text{chunk\_count})$ without decoding payloads.
pub fn inspect_rns2_header(stream: &[u8]) -> Result<Rns2Header, NeuralCodecError> {
    if stream.len() < RNS2_FIXED_HEADER_LEN {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "RNS2 buffer too small ({} < {RNS2_FIXED_HEADER_LEN})",
            stream.len()
        )));
    }
    if &stream[0..4] != RNS2_MAGIC {
        return Err(NeuralCodecError::InvalidBitstream(
            "missing RNS2 bitstream magic".into(),
        ));
    }
    let version = stream[4];
    if version != RNS2_VERSION {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "unsupported RNS2 version {version}"
        )));
    }
    let flags = stream[5];
    let has_shared = (flags & RNS2_FLAG_INLINE_PROMPT) != 0;
    let has_per_chunk = (flags & RNS2_FLAG_PER_CHUNK_PROMPTS) != 0;
    if has_shared && has_per_chunk {
        return Err(NeuralCodecError::InvalidBitstream(
            "RNS2 flags cannot set both INLINE_PROMPT and PER_CHUNK_PROMPTS".into(),
        ));
    }
    if (flags & !(RNS2_FLAG_INLINE_PROMPT | RNS2_FLAG_PER_CHUNK_PROMPTS)) != 0 {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "unsupported RNS2 flags {flags:#04x}"
        )));
    }

    let chunk_count = u16::from_le_bytes([stream[6], stream[7]]) as usize;
    let total_uncompressed_len = u32::from_le_bytes(stream[8..12].try_into().unwrap());
    let prompt_len = u16::from_le_bytes([stream[12], stream[13]]) as usize;

    let mut cursor = RNS2_FIXED_HEADER_LEN;
    let inline_prompt = if has_shared {
        if cursor + prompt_len > stream.len() {
            return Err(NeuralCodecError::InvalidBitstream(
                "truncated RNS2 shared inline prompt".into(),
            ));
        }
        let p = stream[cursor..cursor + prompt_len].to_vec();
        cursor += prompt_len;
        Some(p)
    } else if prompt_len == 0 {
        None
    } else {
        return Err(NeuralCodecError::InvalidBitstream(
            "non-zero RNS2 prompt_len without INLINE_PROMPT flag".into(),
        ));
    };

    let mut per_chunk_prompts: Vec<Option<Vec<u8>>> = if has_per_chunk {
        let mut prompts = Vec::with_capacity(chunk_count);
        for _ in 0..chunk_count {
            if cursor + 2 > stream.len() {
                return Err(NeuralCodecError::InvalidBitstream(
                    "truncated RNS2 per-chunk prompt length".into(),
                ));
            }
            let plen = u16::from_le_bytes([stream[cursor], stream[cursor + 1]]) as usize;
            cursor += 2;
            if cursor + plen > stream.len() {
                return Err(NeuralCodecError::InvalidBitstream(
                    "truncated RNS2 per-chunk prompt bytes".into(),
                ));
            }
            prompts.push(Some(stream[cursor..cursor + plen].to_vec()));
            cursor += plen;
        }
        prompts
    } else {
        vec![None; chunk_count]
    };

    let table_bytes = chunk_count
        .checked_mul(12)
        .ok_or_else(|| NeuralCodecError::InvalidBitstream("RNS2 chunk table size overflow".into()))?;
    if cursor + table_bytes > stream.len() {
        return Err(NeuralCodecError::InvalidBitstream(
            "truncated RNS2 chunk table".into(),
        ));
    }

    let mut payload_offset = cursor + table_bytes;
    let mut chunks = Vec::with_capacity(chunk_count);
    let mut sum_uncomp = 0u64;
    for chunk_prompt in per_chunk_prompts.iter_mut() {
        let uncompressed_len = u32::from_le_bytes(stream[cursor..cursor + 4].try_into().unwrap());
        let token_count = u32::from_le_bytes(stream[cursor + 4..cursor + 8].try_into().unwrap());
        let compressed_len = u32::from_le_bytes(stream[cursor + 8..cursor + 12].try_into().unwrap());
        cursor += 12;

        let end = payload_offset
            .checked_add(compressed_len as usize)
            .ok_or_else(|| {
                NeuralCodecError::InvalidBitstream("RNS2 chunk payload offset overflow".into())
            })?;
        if end > stream.len() {
            return Err(NeuralCodecError::InvalidBitstream(
                "RNS2 chunk payload extends beyond buffer".into(),
            ));
        }
        if uncompressed_len == 0 && (token_count != 0 || compressed_len != 0) {
            return Err(NeuralCodecError::InvalidBitstream(
                "empty RNS2 chunk must have token_count=0 and compressed_len=0".into(),
            ));
        }
        if uncompressed_len > 0 && token_count == 0 {
            return Err(NeuralCodecError::InvalidBitstream(
                "non-empty RNS2 chunk cannot have token_count=0".into(),
            ));
        }

        chunks.push(Rns2ChunkEntry {
            uncompressed_len,
            token_count,
            compressed_len,
            payload_offset,
            inline_prompt: chunk_prompt.take(),
        });
        payload_offset = end;
        sum_uncomp += uncompressed_len as u64;
    }

    if sum_uncomp != total_uncompressed_len as u64 {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "RNS2 chunk lengths sum to {sum_uncomp} != header total {total_uncompressed_len}"
        )));
    }
    if payload_offset != stream.len() {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "trailing {} unexpected bytes in RNS2 stream",
            stream.len() - payload_offset
        )));
    }

    Ok(Rns2Header {
        flags,
        total_uncompressed_len,
        inline_prompt,
        chunks,
    })
}

/// Compresses `raw` into a seekable, parallel-decodable bitstream conditioned on optional `metadata`:
/// - Automatically emits **`RNS1`** when `model` is `RNLM1`
/// - Automatically emits **`RNS2`** (with lockstep batched encoding) when `model` is `RNLM2`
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
    match &model.variant {
        RnlmVariant::V1(v1) => compress_rns1_chunked(v1, raw, cs, metadata, embed_prompt),
        RnlmVariant::V2(v2) => {
            let chunks: Vec<(&[u8], Option<&ConditioningMetadata>)> = if raw.is_empty() {
                Vec::new()
            } else {
                raw.chunks(cs).map(|c| (c, metadata)).collect()
            };
            compress_rns2_chunks_with_prompts(v2, &chunks, embed_prompt)
        }
    }
}

/// Compresses explicitly bounded chunks with individual optional [`ConditioningMetadata`] prompts
/// into an `RNS2` bitstream using lockstep batched `RWKV-7` encoding.
///
/// Ideal for multi-book `.rpk` solid frames where each book (or chapter slice) is conditioned on its
/// own `(lang, year, domain, author, title)` metadata.
pub fn compress_rns2_chunks_with_prompts(
    model: &Rwkv7Model,
    chunks: &[(&[u8], Option<&ConditioningMetadata>)],
    embed_prompts: bool,
) -> Result<Vec<u8>, NeuralCodecError> {
    if chunks.len() > u16::MAX as usize {
        return Err(NeuralCodecError::InvalidConfig(format!(
            "payload requires {} chunks (max {})",
            chunks.len(),
            u16::MAX
        )));
    }

    let mut total_uncomp: u64 = 0;
    let mut prompt_bytes_vec: Vec<Vec<u8>> = Vec::with_capacity(chunks.len());
    for &(raw_chunk, meta) in chunks {
        total_uncomp += raw_chunk.len() as u64;
        let pb = meta.map(ConditioningMetadata::format_prompt).unwrap_or_default();
        if pb.len() > u16::MAX as usize {
            return Err(NeuralCodecError::InvalidConfig(
                "conditioning prompt exceeds 65535 bytes".into(),
            ));
        }
        prompt_bytes_vec.push(pb);
    }
    let total_uncompressed_len = u32::try_from(total_uncomp).map_err(|_| {
        NeuralCodecError::InvalidConfig("total RNS2 uncompressed length exceeds u32::MAX".into())
    })?;

    // Tokenize prompts & chunk bytes up front in parallel
    let tokenized: Vec<(Vec<u16>, Vec<u16>, u32)> = chunks
        .par_iter()
        .zip(prompt_bytes_vec.par_iter())
        .map(|(&(raw_chunk, _), pbytes)| {
            let p_toks = model.tokenizer.encode_bytes(pbytes);
            let c_toks = model.tokenizer.encode_bytes(raw_chunk);
            (p_toks, c_toks, raw_chunk.len() as u32)
        })
        .collect();

    // Tile chunks into balanced lockstep batches across `rayon` threads!
    let batch_size = effective_lockstep_batch_size(tokenized.len());
    let encoded_batches: Vec<Vec<(u32, u32, Vec<u8>)>> = tokenized
        .par_chunks(batch_size)
        .map(|batch| encode_rns2_batch(model, batch))
        .collect::<Result<Vec<_>, _>>()?;

    let mut encoded_chunks: Vec<(u32, u32, Vec<u8>)> = Vec::with_capacity(chunks.len());
    for batch in encoded_batches {
        encoded_chunks.extend(batch);
    }

    // Decide prompt header encoding: shared inline vs per-chunk inline vs omitted
    let all_same_prompt = prompt_bytes_vec
        .first()
        .is_none_or(|first| prompt_bytes_vec.iter().all(|p| p == first));
    let any_nonempty_prompt = prompt_bytes_vec.iter().any(|p| !p.is_empty());

    let (flags, shared_prompt): (u8, &[u8]) = if !embed_prompts || !any_nonempty_prompt {
        (0u8, &[])
    } else if all_same_prompt {
        (RNS2_FLAG_INLINE_PROMPT, prompt_bytes_vec[0].as_slice())
    } else {
        (RNS2_FLAG_PER_CHUNK_PROMPTS, &[])
    };

    let per_chunk_prompt_bytes: usize = if (flags & RNS2_FLAG_PER_CHUNK_PROMPTS) != 0 {
        prompt_bytes_vec.iter().map(|p| 2 + p.len()).sum()
    } else {
        0
    };
    let total_payload: usize = encoded_chunks.iter().map(|(_, _, b)| b.len()).sum();

    let mut out = Vec::with_capacity(
        RNS2_FIXED_HEADER_LEN
            + shared_prompt.len()
            + per_chunk_prompt_bytes
            + encoded_chunks.len() * 12
            + total_payload,
    );
    out.extend_from_slice(RNS2_MAGIC);
    out.push(RNS2_VERSION);
    out.push(flags);
    out.extend_from_slice(&(encoded_chunks.len() as u16).to_le_bytes());
    out.extend_from_slice(&total_uncompressed_len.to_le_bytes());
    out.extend_from_slice(&(shared_prompt.len() as u16).to_le_bytes());
    out.extend_from_slice(shared_prompt);

    if (flags & RNS2_FLAG_PER_CHUNK_PROMPTS) != 0 {
        for p in &prompt_bytes_vec {
            out.extend_from_slice(&(p.len() as u16).to_le_bytes());
            out.extend_from_slice(p);
        }
    }

    for (uncomp_len, tok_count, enc_bytes) in &encoded_chunks {
        out.extend_from_slice(&uncomp_len.to_le_bytes());
        out.extend_from_slice(&tok_count.to_le_bytes());
        out.extend_from_slice(&(enc_bytes.len() as u32).to_le_bytes());
    }
    for (_, _, enc_bytes) in encoded_chunks {
        out.extend_from_slice(&enc_bytes);
    }
    Ok(out)
}

/// Losslessly decompresses ALL chunks of an `RNS1` or `RNS2` bitstream (auto-detected by magic),
/// verifying exact `expected_uncompressed_len` (when provided) and exact rANS termination per chunk.
///
/// For `RNS2`, chunks advance in **lockstep batches (`B = 16`)** tiled across CPU cores via `rayon`.
pub fn decompress_chunked(
    model: &RnlmModel,
    stream: &[u8],
    external_metadata: Option<&ConditioningMetadata>,
    expected_uncompressed_len: Option<usize>,
) -> Result<Vec<u8>, NeuralCodecError> {
    if stream.len() < 4 {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "neural bitstream too small ({} < 4 bytes)",
            stream.len()
        )));
    }
    match &stream[0..4] {
        b"RNS1" => {
            let v1 = model.as_v1().ok_or_else(|| {
                NeuralCodecError::InvalidBitstream(
                    "RNS1 bitstream requires an RNLM1 model (loaded RNLM2)".into(),
                )
            })?;
            decompress_rns1_chunked(v1, stream, external_metadata, expected_uncompressed_len)
        }
        b"RNS2" => {
            let v2 = model.as_v2().ok_or_else(|| {
                NeuralCodecError::InvalidBitstream(
                    "RNS2 bitstream requires an RNLM2 model (loaded RNLM1)".into(),
                )
            })?;
            let hdr_preview = inspect_rns2_header(stream)?;
            let batch_size = effective_lockstep_batch_size(hdr_preview.chunks.len());
            decompress_rns2_chunked(
                v2,
                stream,
                external_metadata,
                expected_uncompressed_len,
                batch_size,
            )
        }
        other => Err(NeuralCodecError::InvalidBitstream(format!(
            "unknown neural bitstream magic {:?}",
            other
        ))),
    }
}

/// Chooses an optimal lockstep batch size in `4..=DEFAULT_LOCKSTEP_BATCH_SIZE` so every CPU core
/// participates while maximizing DRAM weight reuse per batch strip.
#[inline]
fn effective_lockstep_batch_size(chunk_count: usize) -> usize {
    if chunk_count <= 4 {
        return chunk_count.max(1);
    }
    let threads = rayon::current_num_threads().max(1);
    chunk_count
        .div_ceil(threads)
        .clamp(4, DEFAULT_LOCKSTEP_BATCH_SIZE)
}

/// Decompresses an `RNS2` bitstream with an explicit lockstep batch size (useful for benchmarking
/// and verifying bit-exact equivalence between `batch_size = 1` and `batch_size = 16`).
pub fn decompress_rns2_with_batch_size(
    model: &Rwkv7Model,
    stream: &[u8],
    external_metadata: Option<&ConditioningMetadata>,
    expected_uncompressed_len: Option<usize>,
    batch_size: usize,
) -> Result<Vec<u8>, NeuralCodecError> {
    decompress_rns2_chunked(
        model,
        stream,
        external_metadata,
        expected_uncompressed_len,
        batch_size.max(1),
    )
}

/// Random-access single-chunk decoder: decompresses ONLY `chunk_index` in milliseconds without
/// touching any other chapter chunk (supports both `RNS1` and `RNS2`).
pub fn decompress_single_chunk(
    model: &RnlmModel,
    stream: &[u8],
    chunk_index: usize,
    external_metadata: Option<&ConditioningMetadata>,
) -> Result<Vec<u8>, NeuralCodecError> {
    if stream.len() < 4 {
        return Err(NeuralCodecError::InvalidBitstream(format!(
            "neural bitstream too small ({} < 4 bytes)",
            stream.len()
        )));
    }
    match &stream[0..4] {
        b"RNS1" => {
            let v1 = model.as_v1().ok_or_else(|| {
                NeuralCodecError::InvalidBitstream(
                    "RNS1 bitstream requires an RNLM1 model (loaded RNLM2)".into(),
                )
            })?;
            let hdr = inspect_rns1_header(stream)?;
            let entry = hdr
                .chunks
                .get(chunk_index)
                .ok_or(NeuralCodecError::ChunkOutOfBounds {
                    chunk_index,
                    chunk_count: hdr.chunks.len(),
                })?;
            let prompt_bytes = resolve_rns1_prompt_bytes(&hdr, external_metadata);
            let slice =
                &stream[entry.payload_offset..entry.payload_offset + entry.compressed_len as usize];
            decode_rns1_single_chunk(v1, slice, entry.uncompressed_len as usize, &prompt_bytes)
        }
        b"RNS2" => {
            let v2 = model.as_v2().ok_or_else(|| {
                NeuralCodecError::InvalidBitstream(
                    "RNS2 bitstream requires an RNLM2 model (loaded RNLM1)".into(),
                )
            })?;
            let hdr = inspect_rns2_header(stream)?;
            let entry = hdr
                .chunks
                .get(chunk_index)
                .ok_or(NeuralCodecError::ChunkOutOfBounds {
                    chunk_index,
                    chunk_count: hdr.chunks.len(),
                })?;
            let prompt_bytes = resolve_rns2_chunk_prompt(&hdr, entry, external_metadata);
            let slice =
                &stream[entry.payload_offset..entry.payload_offset + entry.compressed_len as usize];
            decode_rns2_single_chunk(
                v2,
                slice,
                entry.uncompressed_len as usize,
                entry.token_count as usize,
                &prompt_bytes,
            )
        }
        other => Err(NeuralCodecError::InvalidBitstream(format!(
            "unknown neural bitstream magic {:?}",
            other
        ))),
    }
}

// ============================================================================
// Internal RNS1 Helpers (Legacy RNLM1 Backwards Compatibility)
// ============================================================================

fn compress_rns1_chunked(
    model: &RnlmV1Model,
    raw: &[u8],
    cs: usize,
    metadata: Option<&ConditioningMetadata>,
    embed_prompt: bool,
) -> Result<Vec<u8>, NeuralCodecError> {
    let prompt_bytes = metadata.map(ConditioningMetadata::format_prompt).unwrap_or_default();
    if prompt_bytes.len() > u16::MAX as usize {
        return Err(NeuralCodecError::InvalidConfig(
            "conditioning prompt exceeds 65535 bytes".into(),
        ));
    }

    let raw_chunks: Vec<&[u8]> = if raw.is_empty() {
        Vec::new()
    } else {
        raw.chunks(cs).collect()
    };
    if raw_chunks.len() > u16::MAX as usize {
        return Err(NeuralCodecError::InvalidConfig(format!(
            "payload requires {} chunks (max {})",
            raw_chunks.len(),
            u16::MAX
        )));
    }

    let encoded_chunks: Vec<Vec<u8>> = raw_chunks
        .par_iter()
        .map(|chunk| encode_rns1_single_chunk(model, chunk, &prompt_bytes))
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

fn decompress_rns1_chunked(
    model: &RnlmV1Model,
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
    let prompt_bytes = resolve_rns1_prompt_bytes(&hdr, external_metadata);
    if hdr.chunks.is_empty() {
        return Ok(Vec::new());
    }

    let decoded_chunks: Vec<Vec<u8>> = hdr
        .chunks
        .par_iter()
        .map(|entry| {
            let slice =
                &stream[entry.payload_offset..entry.payload_offset + entry.compressed_len as usize];
            decode_rns1_single_chunk(model, slice, entry.uncompressed_len as usize, &prompt_bytes)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(hdr.total_uncompressed_len as usize);
    for c in decoded_chunks {
        out.extend_from_slice(&c);
    }
    Ok(out)
}

fn resolve_rns1_prompt_bytes(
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

fn encode_rns1_single_chunk(
    model: &RnlmV1Model,
    chunk: &[u8],
    prompt_bytes: &[u8],
) -> Result<Vec<u8>, NeuralCodecError> {
    let mut state = RnlmState::new(&model.config);
    state.feed_prefix_v1(model, prompt_bytes);

    let mut symbols = Vec::with_capacity(chunk.len());
    for &b in chunk {
        let cdf = state.predict_cdf_v1(model);
        let s = b as usize;
        symbols.push(RansSymbol {
            start: cdf[s],
            freq: cdf[s + 1] - cdf[s],
        });
        state.step_byte_v1(model, b);
    }
    encode_rans_symbols(&symbols)
}

fn decode_rns1_single_chunk(
    model: &RnlmV1Model,
    encoded: &[u8],
    uncompressed_len: usize,
    prompt_bytes: &[u8],
) -> Result<Vec<u8>, NeuralCodecError> {
    if uncompressed_len == 0 {
        return Ok(Vec::new());
    }
    let mut state = RnlmState::new(&model.config);
    state.feed_prefix_v1(model, prompt_bytes);

    let mut dec = RansDecoder::new(encoded)?;
    let mut out = Vec::with_capacity(uncompressed_len);
    for _ in 0..uncompressed_len {
        let cdf = state.predict_cdf_v1(model);
        let byte = dec.decode_symbol(&cdf)?;
        out.push(byte);
        state.step_byte_v1(model, byte);
    }
    dec.finish()?;
    Ok(out)
}

// ============================================================================
// Internal RNS2 Lockstep Batched Helpers (RWKV-7 x070 + 64-bit 24-bit rANS)
// ============================================================================

fn resolve_rns2_chunk_prompt(
    hdr: &Rns2Header,
    entry: &Rns2ChunkEntry,
    external_metadata: Option<&ConditioningMetadata>,
) -> Vec<u8> {
    if let Some(ref cp) = entry.inline_prompt {
        cp.clone()
    } else if let Some(ref inline) = hdr.inline_prompt {
        inline.clone()
    } else if let Some(ext) = external_metadata {
        ext.format_prompt()
    } else {
        Vec::new()
    }
}

fn encode_rns2_batch(
    model: &Rwkv7Model,
    batch: &[(Vec<u16>, Vec<u16>, u32)],
) -> Result<Vec<(u32, u32, Vec<u8>)>, NeuralCodecError> {
    let b_len = batch.len();
    if b_len == 0 {
        return Ok(Vec::new());
    }
    if b_len == 1 {
        let (ref p_toks, ref c_toks, uncomp_len) = batch[0];
        let enc = encode_rns2_single_chunk(model, p_toks, c_toks)?;
        return Ok(vec![(uncomp_len, c_toks.len() as u32, enc)]);
    }

    let mut batch_state = model.new_batch_state(b_len);
    let mut active: Vec<(usize, u16)> = Vec::with_capacity(b_len);

    // Step 0: BOS across all non-empty chunks
    for (lane, (_, c_toks, _)) in batch.iter().enumerate() {
        if !c_toks.is_empty() {
            active.push((lane, RWKV7_BOS_TOKEN));
        }
    }
    batch_state.step_active_lanes(model, &active);

    // Feed conditioning prompts in lockstep
    let max_prompt = batch
        .iter()
        .filter(|(_, c_toks, _)| !c_toks.is_empty())
        .map(|(p_toks, _, _)| p_toks.len())
        .max()
        .unwrap_or(0);
    for p_step in 0..max_prompt {
        active.clear();
        for (lane, (p_toks, c_toks, _)) in batch.iter().enumerate() {
            if !c_toks.is_empty() && p_step < p_toks.len() {
                active.push((lane, p_toks[p_step]));
            }
        }
        batch_state.step_active_lanes(model, &active);
    }

    // Collect 24-bit rANS symbols across all chunks in lockstep
    let max_toks = batch.iter().map(|(_, c_toks, _)| c_toks.len()).max().unwrap_or(0);
    let mut per_lane_syms: Vec<Vec<Rans64Symbol>> = batch
        .iter()
        .map(|(_, c_toks, _)| Vec::with_capacity(c_toks.len()))
        .collect();
    let mut cdf_buf = vec![0u32; model.config.vocab_size + 1];

    for t in 0..max_toks {
        active.clear();
        for (lane, (_, c_toks, _)) in batch.iter().enumerate() {
            if t < c_toks.len() {
                batch_state.predict_cdf_24bit_into(model, lane, &mut cdf_buf);
                let tok = c_toks[t];
                let s = tok as usize;
                per_lane_syms[lane].push(Rans64Symbol {
                    start: cdf_buf[s],
                    freq: cdf_buf[s + 1] - cdf_buf[s],
                });
                if t + 1 < c_toks.len() {
                    active.push((lane, tok));
                }
            }
        }
        batch_state.step_active_lanes(model, &active);
    }

    let mut out = Vec::with_capacity(b_len);
    for (lane, (_, c_toks, uncomp_len)) in batch.iter().enumerate() {
        let enc = encode_rans64_24bit(&per_lane_syms[lane])?;
        out.push((*uncomp_len, c_toks.len() as u32, enc));
    }
    Ok(out)
}

fn encode_rns2_single_chunk(
    model: &Rwkv7Model,
    prompt_tokens: &[u16],
    chunk_tokens: &[u16],
) -> Result<Vec<u8>, NeuralCodecError> {
    if chunk_tokens.is_empty() {
        return Ok(Vec::new());
    }
    let mut state = model.new_state();
    state.feed_prefix(model, prompt_tokens);

    let mut cdf_buf = vec![0u32; model.config.vocab_size + 1];
    let mut symbols = Vec::with_capacity(chunk_tokens.len());
    for (idx, &tok) in chunk_tokens.iter().enumerate() {
        state.predict_cdf_24bit_into(model, &mut cdf_buf);
        let s = tok as usize;
        symbols.push(Rans64Symbol {
            start: cdf_buf[s],
            freq: cdf_buf[s + 1] - cdf_buf[s],
        });
        if idx + 1 < chunk_tokens.len() {
            state.step_token(model, tok);
        }
    }
    encode_rans64_24bit(&symbols)
}

fn decompress_rns2_chunked(
    model: &Rwkv7Model,
    stream: &[u8],
    external_metadata: Option<&ConditioningMetadata>,
    expected_uncompressed_len: Option<usize>,
    batch_size: usize,
) -> Result<Vec<u8>, NeuralCodecError> {
    let hdr = inspect_rns2_header(stream)?;
    if let Some(exp) = expected_uncompressed_len {
        if hdr.total_uncompressed_len as usize != exp {
            return Err(NeuralCodecError::InvalidBitstream(format!(
                "RNS2 uncompressed length mismatch: expected {exp}, header declares {}",
                hdr.total_uncompressed_len
            )));
        }
    }
    if hdr.chunks.is_empty() {
        return Ok(Vec::new());
    }

    // Resolve and tokenize prompts per chunk upfront
    let tasks: Vec<(&Rns2ChunkEntry, Vec<u16>)> = hdr
        .chunks
        .iter()
        .map(|entry| {
            let pbytes = resolve_rns2_chunk_prompt(&hdr, entry, external_metadata);
            let ptoks = model.tokenizer.encode_bytes(&pbytes);
            (entry, ptoks)
        })
        .collect();

    // Decode lockstep batches (`batch_size`) in parallel across CPU cores!
    let decoded_batches: Vec<Vec<Vec<u8>>> = tasks
        .par_chunks(batch_size)
        .map(|batch| decode_rns2_batch(model, stream, batch))
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(hdr.total_uncompressed_len as usize);
    for batch in decoded_batches {
        for chunk_bytes in batch {
            out.extend_from_slice(&chunk_bytes);
        }
    }
    if out.len() != hdr.total_uncompressed_len as usize {
        return Err(NeuralCodecError::RansIntegrity(format!(
            "RNS2 decoded byte count {} != header total {}",
            out.len(),
            hdr.total_uncompressed_len
        )));
    }
    Ok(out)
}

fn decode_rns2_batch(
    model: &Rwkv7Model,
    stream: &[u8],
    batch: &[(&Rns2ChunkEntry, Vec<u16>)],
) -> Result<Vec<Vec<u8>>, NeuralCodecError> {
    let b_len = batch.len();
    if b_len == 0 {
        return Ok(Vec::new());
    }
    if b_len == 1 {
        let (entry, ref ptoks) = batch[0];
        let payload =
            &stream[entry.payload_offset..entry.payload_offset + entry.compressed_len as usize];
        let bytes = decode_rns2_single_chunk_tokens(
            model,
            payload,
            entry.uncompressed_len as usize,
            entry.token_count as usize,
            ptoks,
        )?;
        return Ok(vec![bytes]);
    }

    // Initialize 64-bit rANS decoders for all non-empty chunks
    let mut decoders: Vec<Option<Rans64Decoder<'_>>> = Vec::with_capacity(b_len);
    for (entry, _) in batch {
        if entry.token_count == 0 {
            decoders.push(None);
        } else {
            let payload =
                &stream[entry.payload_offset..entry.payload_offset + entry.compressed_len as usize];
            decoders.push(Some(Rans64Decoder::new(payload)?));
        }
    }

    let mut batch_state = model.new_batch_state(b_len);
    let mut active: Vec<(usize, u16)> = Vec::with_capacity(b_len);

    // Step 0: BOS across all non-empty chunks
    for (lane, (entry, _)) in batch.iter().enumerate() {
        if entry.token_count > 0 {
            active.push((lane, RWKV7_BOS_TOKEN));
        }
    }
    batch_state.step_active_lanes(model, &active);

    // Step prompts in lockstep
    let max_prompt = batch
        .iter()
        .filter(|(entry, _)| entry.token_count > 0)
        .map(|(_, ptoks)| ptoks.len())
        .max()
        .unwrap_or(0);
    for p_step in 0..max_prompt {
        active.clear();
        for (lane, (entry, ptoks)) in batch.iter().enumerate() {
            if entry.token_count > 0 && p_step < ptoks.len() {
                active.push((lane, ptoks[p_step]));
            }
        }
        batch_state.step_active_lanes(model, &active);
    }

    // Decode tokens in lockstep across all active lanes
    let max_toks = batch
        .iter()
        .map(|(entry, _)| entry.token_count as usize)
        .max()
        .unwrap_or(0);
    let mut decoded_tokens: Vec<Vec<u16>> = batch
        .iter()
        .map(|(entry, _)| Vec::with_capacity(entry.token_count as usize))
        .collect();
    let mut cdf_buf = vec![0u32; model.config.vocab_size + 1];

    for t in 0..max_toks {
        active.clear();
        for (lane, (entry, _)) in batch.iter().enumerate() {
            let tok_count = entry.token_count as usize;
            if t < tok_count {
                batch_state.predict_cdf_24bit_into(model, lane, &mut cdf_buf);
                let dec = decoders[lane].as_mut().unwrap();
                let tok = dec.decode_symbol(&cdf_buf)?;
                decoded_tokens[lane].push(tok);
                if t + 1 < tok_count {
                    active.push((lane, tok));
                }
            }
        }
        batch_state.step_active_lanes(model, &active);
    }

    // Verify exact rANS termination & exact uncompressed byte count per chunk!
    let mut out = Vec::with_capacity(b_len);
    for (lane, (entry, _)) in batch.iter().enumerate() {
        if let Some(dec) = decoders[lane].take() {
            dec.finish()?;
        }
        let raw_bytes = model.tokenizer.decode_tokens(&decoded_tokens[lane])?;
        if raw_bytes.len() != entry.uncompressed_len as usize {
            return Err(NeuralCodecError::RansIntegrity(format!(
                "RNS2 chunk {lane} decoded {} bytes != declared uncompressed_len {}",
                raw_bytes.len(),
                entry.uncompressed_len
            )));
        }
        out.push(raw_bytes);
    }
    Ok(out)
}

fn decode_rns2_single_chunk(
    model: &Rwkv7Model,
    encoded: &[u8],
    uncompressed_len: usize,
    token_count: usize,
    prompt_bytes: &[u8],
) -> Result<Vec<u8>, NeuralCodecError> {
    let prompt_tokens = model.tokenizer.encode_bytes(prompt_bytes);
    decode_rns2_single_chunk_tokens(model, encoded, uncompressed_len, token_count, &prompt_tokens)
}

fn decode_rns2_single_chunk_tokens(
    model: &Rwkv7Model,
    encoded: &[u8],
    uncompressed_len: usize,
    token_count: usize,
    prompt_tokens: &[u16],
) -> Result<Vec<u8>, NeuralCodecError> {
    if uncompressed_len == 0 || token_count == 0 {
        return Ok(Vec::new());
    }
    let mut state = model.new_state();
    state.feed_prefix(model, prompt_tokens);

    let mut dec = Rans64Decoder::new(encoded)?;
    let mut cdf_buf = vec![0u32; model.config.vocab_size + 1];
    let mut tokens = Vec::with_capacity(token_count);
    for step in 0..token_count {
        state.predict_cdf_24bit_into(model, &mut cdf_buf);
        let tok = dec.decode_symbol(&cdf_buf)?;
        tokens.push(tok);
        if step + 1 < token_count {
            state.step_token(model, tok);
        }
    }
    dec.finish()?;
    let bytes = model.tokenizer.decode_tokens(&tokens)?;
    if bytes.len() != uncompressed_len {
        return Err(NeuralCodecError::RansIntegrity(format!(
            "RNS2 single chunk decoded {} bytes != declared uncompressed_len {uncompressed_len}",
            bytes.len()
        )));
    }
    Ok(bytes)
}
