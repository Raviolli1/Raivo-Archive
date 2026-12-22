//! Two-Stage Pluggable Corpus Codec abstraction (`CorpusCodec`), Stage A `ZstdDictCodec`,
//! and content-addressed [`CodecRegistry`].
//!
//! - **Stage A (`CompressionFlag::ZstdDict`)**: Pure-Rust immutable per-language / per-domain
//!   Zstandard dictionaries (`raivo-dict-en-prose-v1`, `raivo-dict-en-stem-v1`, `~1–4 MiB`),
//!   pinned inside `RootManifestPayload.codec_artifacts` and verified by SHA-256 on load.
//!   Sub-millisecond decompression across Linux, Windows, macOS, Android, and iOS with zero
//!   C++ / GPU / Python dependencies.
//! - **Stage B (`CompressionFlag::NeuralAns`)**: Slots directly into the same [`CorpusCodec`]
//!   trait and [`CodecRegistry`] without changing `.rpk` framing, `RootManifestPayload`, or
//!   `bt-slicer`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use archive_schema::CompressionFlag;
use neural_codec::{
    compress_chunked, decompress_chunked, ConditioningMetadata, RnlmModel,
    DEFAULT_NEURAL_CHUNK_BYTES,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::CorpusPackError;

/// Pluggable lossless corpus codec trait implemented by Stage A (`ZstdDict`) and Stage B (`NeuralAns`).
pub trait CorpusCodec: Send + Sync {
    /// Immutable identifier (e.g. `"raivo-dict-en-prose-v1"`, `"raivo-rwkv-int8-en-prose-v1"`).
    fn codec_id(&self) -> &str;

    /// Wire [`CompressionFlag`] written into `RpfFrameHeader` and `ContainerOffsetRecord`.
    fn compression_flag(&self) -> CompressionFlag;

    /// Raw 32-byte SHA-256 of the pinned codec artifact (`[0; 32]` for stateless codecs).
    fn artifact_sha256(&self) -> [u8; 32];

    /// Compresses a raw solid block into wire bytes.
    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, CorpusPackError>;

    /// Losslessly decompresses wire bytes back to exact `expected_uncompressed_len` bytes.
    fn decompress(
        &self,
        compressed: &[u8],
        expected_uncompressed_len: usize,
    ) -> Result<Vec<u8>, CorpusPackError>;
}

/// Stateless pure-Rust solid Zstandard codec (`CompressionFlag::ZipZstd`, zero external dictionary).
#[derive(Debug, Clone)]
pub struct ZstdSolidCodec {
    pub level: i32,
}

impl Default for ZstdSolidCodec {
    fn default() -> Self {
        Self { level: 6 }
    }
}

impl CorpusCodec for ZstdSolidCodec {
    fn codec_id(&self) -> &str {
        "zstd-solid-v1"
    }

    fn compression_flag(&self) -> CompressionFlag {
        CompressionFlag::ZipZstd
    }

    fn artifact_sha256(&self) -> [u8; 32] {
        [0u8; 32]
    }

    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, CorpusPackError> {
        Ok(zstd::bulk::compress(raw, self.level.clamp(1, 19))?)
    }

    fn decompress(
        &self,
        compressed: &[u8],
        expected_uncompressed_len: usize,
    ) -> Result<Vec<u8>, CorpusPackError> {
        Ok(zstd::bulk::decompress(compressed, expected_uncompressed_len)?)
    }
}

/// Stage A Pluggable Codec: Immutable per-language / per-domain Zstandard dictionary
/// (e.g. `raivo-dict-en-prose-v1`, `raivo-dict-en-stem-v1`, `~1–4 MiB` each).
#[derive(Debug, Clone)]
pub struct ZstdDictCodec {
    pub codec_id: String,
    pub language: String,
    pub domain: String,
    pub dict_sha256: [u8; 32],
    pub dict_sha256_hex: String,
    pub dict_bytes: Vec<u8>,
    pub level: i32,
}

impl ZstdDictCodec {
    /// Creates a [`ZstdDictCodec`] from immutable dictionary bytes, computing its canonical SHA-256.
    pub fn from_bytes(
        codec_id: impl Into<String>,
        language: impl Into<String>,
        domain: impl Into<String>,
        dict_bytes: Vec<u8>,
        level: i32,
    ) -> Result<Self, CorpusPackError> {
        if dict_bytes.is_empty() {
            return Err(CorpusPackError::InvalidConfig(
                "Zstd dictionary bytes cannot be empty".into(),
            ));
        }
        let dict_sha256: [u8; 32] = Sha256::digest(&dict_bytes).into();
        let dict_sha256_hex = hex::encode(dict_sha256);
        Ok(Self {
            codec_id: codec_id.into(),
            language: language.into().to_ascii_lowercase(),
            domain: domain.into().to_ascii_lowercase(),
            dict_sha256,
            dict_sha256_hex,
            dict_bytes,
            level: level.clamp(1, 19),
        })
    }

    /// Creates a [`ZstdDictCodec`] strictly verifying `SHA-256(dict_bytes) == expected_sha256`.
    pub fn from_verified_bytes(
        codec_id: impl Into<String>,
        language: impl Into<String>,
        domain: impl Into<String>,
        expected_sha256: &str,
        dict_bytes: Vec<u8>,
        level: i32,
    ) -> Result<Self, CorpusPackError> {
        let codec = Self::from_bytes(codec_id, language, domain, dict_bytes, level)?;
        if !codec.dict_sha256_hex.eq_ignore_ascii_case(expected_sha256) {
            return Err(CorpusPackError::IntegrityMismatch {
                expected: expected_sha256.to_ascii_lowercase(),
                actual: codec.dict_sha256_hex,
            });
        }
        Ok(codec)
    }
}

impl CorpusCodec for ZstdDictCodec {
    fn codec_id(&self) -> &str {
        &self.codec_id
    }

    fn compression_flag(&self) -> CompressionFlag {
        CompressionFlag::ZstdDict
    }

    fn artifact_sha256(&self) -> [u8; 32] {
        self.dict_sha256
    }

    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, CorpusPackError> {
        let mut compressor =
            zstd::bulk::Compressor::with_dictionary(self.level, &self.dict_bytes)?;
        Ok(compressor.compress(raw)?)
    }

    fn decompress(
        &self,
        compressed: &[u8],
        expected_uncompressed_len: usize,
    ) -> Result<Vec<u8>, CorpusPackError> {
        let mut decompressor = zstd::bulk::Decompressor::with_dictionary(&self.dict_bytes)?;
        Ok(decompressor.decompress(compressed, expected_uncompressed_len)?)
    }
}

/// Stage B Pluggable Codec: Frozen bit-exact integer-quantized Int8 RWKV predictor (`.rnlm`)
/// paired with 32-bit rANS entropy coding over independent metadata-conditioned chapter chunks.
#[derive(Debug, Clone)]
pub struct NeuralAnsCodec {
    pub codec_id: String,
    pub language: String,
    pub domain: String,
    pub model: Arc<RnlmModel>,
    pub chunk_size: usize,
}

impl NeuralAnsCodec {
    /// Wraps a loaded frozen [`RnlmModel`] in a [`NeuralAnsCodec`].
    pub fn from_model(
        codec_id: impl Into<String>,
        language: impl Into<String>,
        domain: impl Into<String>,
        model: Arc<RnlmModel>,
        chunk_size: usize,
    ) -> Self {
        Self {
            codec_id: codec_id.into(),
            language: language.into().to_ascii_lowercase(),
            domain: domain.into().to_ascii_lowercase(),
            model,
            chunk_size: if chunk_size == 0 {
                DEFAULT_NEURAL_CHUNK_BYTES
            } else {
                chunk_size
            },
        }
    }

    /// Loads and strictly SHA-256-verifies an immutable `.rnlm` binary artifact.
    pub fn from_verified_bytes(
        codec_id: impl Into<String>,
        language: impl Into<String>,
        domain: impl Into<String>,
        expected_sha256: &str,
        bytes: &[u8],
        chunk_size: usize,
    ) -> Result<Self, CorpusPackError> {
        let model = RnlmModel::from_verified_bytes(expected_sha256, bytes)?;
        Ok(Self::from_model(
            codec_id,
            language,
            domain,
            Arc::new(model),
            chunk_size,
        ))
    }

    /// Compresses `raw` with optional `CatalogDocument` / `CanonicalBook` conditioning metadata.
    pub fn compress_with_metadata(
        &self,
        raw: &[u8],
        metadata: Option<&ConditioningMetadata>,
        embed_prompt: bool,
    ) -> Result<Vec<u8>, CorpusPackError> {
        Ok(compress_chunked(
            &self.model,
            raw,
            self.chunk_size,
            metadata,
            embed_prompt,
        )?)
    }

    /// Decompresses `RNS1` bytes with optional external conditioning metadata.
    pub fn decompress_with_metadata(
        &self,
        compressed: &[u8],
        metadata: Option<&ConditioningMetadata>,
        expected_uncompressed_len: usize,
    ) -> Result<Vec<u8>, CorpusPackError> {
        Ok(decompress_chunked(
            &self.model,
            compressed,
            metadata,
            Some(expected_uncompressed_len),
        )?)
    }
}

impl CorpusCodec for NeuralAnsCodec {
    fn codec_id(&self) -> &str {
        &self.codec_id
    }

    fn compression_flag(&self) -> CompressionFlag {
        CompressionFlag::NeuralAns
    }

    fn artifact_sha256(&self) -> [u8; 32] {
        self.model.sha256
    }

    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, CorpusPackError> {
        self.compress_with_metadata(raw, None, true)
    }

    fn decompress(
        &self,
        compressed: &[u8],
        expected_uncompressed_len: usize,
    ) -> Result<Vec<u8>, CorpusPackError> {
        self.decompress_with_metadata(compressed, None, expected_uncompressed_len)
    }
}

/// Formats the canonical Stage A immutable dictionary identifier:
/// `raivo-dict-<lang>-<domain>-v<version>` (e.g. `raivo-dict-en-prose-v1`, `raivo-dict-en-stem-v1`).
pub fn canonical_dict_codec_id(language: &str, domain: &str, version: u32) -> String {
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
        "raivo-dict-{}-{}-v{}",
        clean(language, "und"),
        clean(domain, "prose"),
        version.max(1)
    )
}

/// Minimal pin descriptor matching `manifest::CodecArtifactPin` JSON format so `CodecRegistry`
/// can load `*.pin.json` + `*.zdict` / `*.rnlm` pairs directly from disk without a circular dependency on `manifest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PinFileMetadata {
    codec_id: String,
    codec: String,
    language: String,
    domain: String,
    artifact_sha256: String,
    byte_len: u64,
}

/// In-memory content-addressed registry of verified Stage A (`ZstdDict`) and Stage B (`NeuralAns`) codecs.
#[derive(Debug, Default, Clone)]
pub struct CodecRegistry {
    by_sha256: HashMap<String, ZstdDictCodec>,
    by_id: HashMap<String, String>,
    by_bucket: HashMap<(String, String), String>,
    neural_by_sha256: HashMap<String, NeuralAnsCodec>,
    neural_by_id: HashMap<String, String>,
    neural_by_bucket: HashMap<(String, String), String>,
}

impl CodecRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.by_sha256.len() + self.neural_by_sha256.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_sha256.is_empty() && self.neural_by_sha256.is_empty()
    }

    /// Registers a verified Stage A [`ZstdDictCodec`] into the registry by SHA-256, `codec_id`, and `(language, domain)`.
    pub fn register_zstd_dict(&mut self, codec: ZstdDictCodec) -> String {
        let sha = codec.dict_sha256_hex.clone();
        self.by_id
            .insert(codec.codec_id.to_ascii_lowercase(), sha.clone());
        self.by_bucket
            .insert((codec.language.clone(), codec.domain.clone()), sha.clone());
        self.by_sha256.insert(sha.clone(), codec);
        sha
    }

    /// Registers a verified Stage B [`NeuralAnsCodec`] into the registry by SHA-256, `codec_id`, and `(language, domain)`.
    pub fn register_neural_ans(&mut self, codec: NeuralAnsCodec) -> String {
        let sha = codec.model.sha256_hex.clone();
        self.neural_by_id
            .insert(codec.codec_id.to_ascii_lowercase(), sha.clone());
        self.neural_by_bucket
            .insert((codec.language.clone(), codec.domain.clone()), sha.clone());
        self.neural_by_sha256.insert(sha.clone(), codec);
        sha
    }

    /// Loads and SHA-256-verifies all `*.pin.json` + matching `<codec_id>.zdict` (Stage A) and
    /// `<codec_id>.rnlm` (Stage B) codec artifacts from `dir`.
    pub fn load_verified_from_dir(
        &mut self,
        dir: &Path,
        zstd_level: i32,
    ) -> Result<usize, CorpusPackError> {
        if !dir.is_dir() {
            return Ok(0);
        }
        let mut loaded = 0usize;
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !fname.ends_with(".pin.json") {
                continue;
            }
            let pin: PinFileMetadata = serde_json::from_slice(&fs::read(&path)?)?;
            match pin.codec.as_str() {
                "zstd_dict" => {
                    let dict_path = dir.join(format!("{}.zdict", pin.codec_id));
                    if !dict_path.is_file() {
                        continue;
                    }
                    let bytes = fs::read(&dict_path)?;
                    if bytes.len() as u64 != pin.byte_len {
                        return Err(CorpusPackError::IntegrityMismatch {
                            expected: format!("{} bytes", pin.byte_len),
                            actual: format!("{} bytes", bytes.len()),
                        });
                    }
                    let codec = ZstdDictCodec::from_verified_bytes(
                        pin.codec_id,
                        pin.language,
                        pin.domain,
                        &pin.artifact_sha256,
                        bytes,
                        zstd_level,
                    )?;
                    self.register_zstd_dict(codec);
                    loaded += 1;
                }
                "neural_ans" => {
                    let model_path = dir.join(format!("{}.rnlm", pin.codec_id));
                    if !model_path.is_file() {
                        continue;
                    }
                    let bytes = fs::read(&model_path)?;
                    if bytes.len() as u64 != pin.byte_len {
                        return Err(CorpusPackError::IntegrityMismatch {
                            expected: format!("{} bytes", pin.byte_len),
                            actual: format!("{} bytes", bytes.len()),
                        });
                    }
                    let codec = NeuralAnsCodec::from_verified_bytes(
                        pin.codec_id,
                        pin.language,
                        pin.domain,
                        &pin.artifact_sha256,
                        &bytes,
                        DEFAULT_NEURAL_CHUNK_BYTES,
                    )?;
                    self.register_neural_ans(codec);
                    loaded += 1;
                }
                _ => continue,
            }
        }
        Ok(loaded)
    }

    /// Looks up a registered Stage A `ZstdDict` codec by its 64-hex `artifact_sha256`.
    pub fn get_by_sha256(&self, sha256: &str) -> Option<&ZstdDictCodec> {
        self.by_sha256.get(&sha256.to_ascii_lowercase())
    }

    /// Looks up a registered Stage A `ZstdDict` codec by immutable `codec_id`.
    pub fn get_by_id(&self, codec_id: &str) -> Option<&ZstdDictCodec> {
        let sha = self.by_id.get(&codec_id.to_ascii_lowercase())?;
        self.by_sha256.get(sha)
    }

    /// Looks up a registered Stage B `NeuralAns` codec by its 64-hex `model_sha256`.
    pub fn get_neural_by_sha256(&self, sha256: &str) -> Option<&NeuralAnsCodec> {
        self.neural_by_sha256.get(&sha256.to_ascii_lowercase())
    }

    /// Looks up a registered Stage B `NeuralAns` codec by immutable `codec_id`.
    pub fn get_neural_by_id(&self, codec_id: &str) -> Option<&NeuralAnsCodec> {
        let sha = self.neural_by_id.get(&codec_id.to_ascii_lowercase())?;
        self.neural_by_sha256.get(sha)
    }

    /// Iterates over all registered Stage A `ZstdDict` codecs (`(sha256_bytes, dict_bytes)`).
    pub fn zstd_dicts(&self) -> impl Iterator<Item = ([u8; 32], &[u8])> {
        self.by_sha256
            .values()
            .map(|c| (c.dict_sha256, c.dict_bytes.as_slice()))
    }

    /// Resolves the best-matching Stage A `ZstdDict` codec for `(language, domain)`:
    /// exact `(lang, domain)` -> `(lang, "*")` -> `("*", domain)` -> `("*", "*")`.
    pub fn find_for_bucket(&self, language: &str, domain: &str) -> Option<&ZstdDictCodec> {
        let lang = language.trim().to_ascii_lowercase();
        let dom = domain.trim().to_ascii_lowercase();
        for (l, d) in [
            (lang.as_str(), dom.as_str()),
            (lang.as_str(), "*"),
            ("*", dom.as_str()),
            ("*", "*"),
        ] {
            if let Some(sha) = self.by_bucket.get(&(l.to_owned(), d.to_owned())) {
                if let Some(codec) = self.by_sha256.get(sha) {
                    return Some(codec);
                }
            }
        }
        None
    }

    /// Resolves the best-matching Stage B `NeuralAns` codec for `(language, domain)`:
    /// exact `(lang, domain)` -> `(lang, "*")` -> `("*", domain)` -> `("*", "*")`.
    pub fn find_neural_for_bucket(&self, language: &str, domain: &str) -> Option<&NeuralAnsCodec> {
        let lang = language.trim().to_ascii_lowercase();
        let dom = domain.trim().to_ascii_lowercase();
        for (l, d) in [
            (lang.as_str(), dom.as_str()),
            (lang.as_str(), "*"),
            ("*", dom.as_str()),
            ("*", "*"),
        ] {
            if let Some(sha) = self.neural_by_bucket.get(&(l.to_owned(), d.to_owned())) {
                if let Some(codec) = self.neural_by_sha256.get(sha) {
                    return Some(codec);
                }
            }
        }
        None
    }

    /// Dispatches decompression for any `.rpk` [`CompressionFlag`] using registered verified codecs.
    pub fn decompress_frame_payload(
        &self,
        flag: CompressionFlag,
        artifact_sha256: &[u8; 32],
        compressed: &[u8],
        expected_uncompressed_len: usize,
    ) -> Result<Vec<u8>, CorpusPackError> {
        match flag {
            CompressionFlag::None => Ok(compressed.to_vec()),
            CompressionFlag::ZipZstd => {
                ZstdSolidCodec::default().decompress(compressed, expected_uncompressed_len)
            }
            CompressionFlag::ZstdDict => {
                let sha_hex = hex::encode(artifact_sha256);
                let codec = self.get_by_sha256(&sha_hex).ok_or_else(|| {
                    CorpusPackError::CodecNotInstalled {
                        codec: "zstd_dict".into(),
                        artifact_sha256: sha_hex,
                    }
                })?;
                codec.decompress(compressed, expected_uncompressed_len)
            }
            CompressionFlag::NeuralAns => {
                let sha_hex = hex::encode(artifact_sha256);
                let codec = self.get_neural_by_sha256(&sha_hex).ok_or_else(|| {
                    CorpusPackError::CodecNotInstalled {
                        codec: "neural_ans".into(),
                        artifact_sha256: sha_hex,
                    }
                })?;
                codec.decompress(compressed, expected_uncompressed_len)
            }
            other => Err(CorpusPackError::Rpk(
                container_index::RpkError::UnsupportedCodec(other),
            )),
        }
    }
}
