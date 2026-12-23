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
use std::path::{Path, PathBuf};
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
        zstd_decompress_bounded(compressed, None, expected_uncompressed_len)
    }
}

fn zstd_decompress_bounded(
    compressed: &[u8],
    dict: Option<&[u8]>,
    expected_uncompressed_len: usize,
) -> Result<Vec<u8>, CorpusPackError> {
    use std::io::Read;

    if expected_uncompressed_len > container_index::MAX_RPK_FRAME_UNCOMPRESSED {
        return Err(CorpusPackError::Rpk(container_index::RpkError::InvalidFrame(
            format!(
                "expected uncompressed length {expected_uncompressed_len} exceeds safety limit {}",
                container_index::MAX_RPK_FRAME_UNCOMPRESSED
            ),
        )));
    }
    let limit = (expected_uncompressed_len as u64).saturating_add(1);
    let init_cap = compressed
        .len()
        .saturating_mul(4)
        .min(expected_uncompressed_len)
        .min(1024 * 1024);
    let mut out = Vec::with_capacity(init_cap);
    match dict {
        Some(d) => {
            let mut dec = zstd::stream::Decoder::with_dictionary(compressed, d)?.take(limit);
            dec.read_to_end(&mut out)?;
        }
        None => {
            let mut dec = zstd::stream::Decoder::new(compressed)?.take(limit);
            dec.read_to_end(&mut out)?;
        }
    }
    if out.len() > expected_uncompressed_len {
        return Err(CorpusPackError::Rpk(container_index::RpkError::InvalidFrame(
            format!("zstd payload expanded beyond expected {expected_uncompressed_len} bytes"),
        )));
    }
    Ok(out)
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
        zstd_decompress_bounded(compressed, Some(&self.dict_bytes), expected_uncompressed_len)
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
}

/// Returns `true` when `codec_id` is a safe single ASCII path segment (`1..=128`, no leading
/// `.` or `-`, no `..`, only `[a-zA-Z0-9._-]`).
pub fn is_safe_codec_id(codec_id: &str) -> bool {
    !codec_id.is_empty()
        && codec_id.len() <= 128
        && !codec_id.starts_with('.')
        && !codec_id.starts_with('-')
        && !codec_id.contains("..")
        && codec_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_valid_codec_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_contained_codec_file(
    canon_dir: &Path,
    filename: &str,
) -> Result<Option<PathBuf>, CorpusPackError> {
    let candidate = canon_dir.join(filename);
    if candidate.parent() != Some(canon_dir) {
        return Err(CorpusPackError::InvalidConfig(format!(
            "codec filename '{filename}' escapes codec directory"
        )));
    }
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CorpusPackError::Io(err)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CorpusPackError::InvalidConfig(format!(
            "refusing symlink or non-regular codec artifact '{}'",
            candidate.display()
        )));
    }
    let canon_cand = fs::canonicalize(&candidate)?;
    if canon_cand.parent() != Some(canon_dir) {
        return Err(CorpusPackError::InvalidConfig(format!(
            "codec artifact '{}' escapes canonical codec directory",
            candidate.display()
        )));
    }
    Ok(Some(canon_cand))
}

impl CodecRegistry {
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
        let canon_dir = fs::canonicalize(dir)?;
        let mut loaded = 0usize;
        for entry in fs::read_dir(&canon_dir)? {
            let path = entry?.path();
            let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !fname.ends_with(".pin.json") {
                continue;
            }
            let Some(safe_pin_path) = resolve_contained_codec_file(&canon_dir, fname)? else {
                continue;
            };
            let pin: PinFileMetadata = serde_json::from_slice(&fs::read(&safe_pin_path)?)?;
            if !is_safe_codec_id(&pin.codec_id) {
                return Err(CorpusPackError::InvalidConfig(format!(
                    "unsafe codec_id '{}' in {}",
                    pin.codec_id,
                    safe_pin_path.display()
                )));
            }
            if !is_valid_codec_sha256_hex(pin.artifact_sha256.trim()) {
                return Err(CorpusPackError::InvalidConfig(format!(
                    "invalid artifact_sha256 '{}' in {}",
                    pin.artifact_sha256,
                    safe_pin_path.display()
                )));
            }
            match pin.codec.as_str() {
                "zstd_dict" => {
                    let Some(dict_path) = resolve_contained_codec_file(
                        &canon_dir,
                        &format!("{}.zdict", pin.codec_id),
                    )?
                    else {
                        continue;
                    };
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
                    let Some(model_path) = resolve_contained_codec_file(
                        &canon_dir,
                        &format!("{}.rnlm", pin.codec_id),
                    )?
                    else {
                        continue;
                    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn load_verified_from_dir_rejects_traversal_codec_id_and_symlinks() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("codecs");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_bytes = b"outside-secret-dict-payload";
        let sha = hex::encode(Sha256::digest(outside_bytes));
        let outside_file = outside.join("secret.zdict");
        fs::write(&outside_file, outside_bytes).unwrap();

        for bad_id in ["../outside/secret", "..", ".", ".hidden", "a..b"] {
            let pin = serde_json::json!({
                "codec_id": bad_id,
                "codec": "zstd_dict",
                "language": "en",
                "domain": "prose",
                "artifact_sha256": sha,
                "byte_len": outside_bytes.len() as u64,
            });
            fs::write(dir.join("evil.pin.json"), serde_json::to_vec(&pin).unwrap()).unwrap();
            let mut reg = CodecRegistry::new();
            assert!(
                reg.load_verified_from_dir(&dir, 3).is_err(),
                "codec_id={bad_id:?} must be rejected"
            );
        }

        #[cfg(unix)]
        {
            let _ = fs::remove_file(dir.join("evil.pin.json"));
            let sym_pin = serde_json::json!({
                "codec_id": "raivo-sym-v1",
                "codec": "zstd_dict",
                "language": "en",
                "domain": "prose",
                "artifact_sha256": sha,
                "byte_len": outside_bytes.len() as u64,
            });
            fs::write(dir.join("sym.pin.json"), serde_json::to_vec(&sym_pin).unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside_file, dir.join("raivo-sym-v1.zdict")).unwrap();
            let mut reg = CodecRegistry::new();
            assert!(reg.load_verified_from_dir(&dir, 3).is_err());
        }
    }
}
