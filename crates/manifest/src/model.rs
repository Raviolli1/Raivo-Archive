//! Canonical signed root manifest schema, M-of-N multi-curator quorum governance,
//! and strict anti-rollback verification.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::ManifestError;
use crate::keygen::{verify_ed25519_strict, CuratorKeypair};
use crate::zbase32::{format_pkarr_uri, parse_ed25519_pubkey};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const MANIFEST_SIGNING_DOMAIN: &[u8] = b"decentralized-library:root-manifest:v1\0";

/// Pointer to an incremental Phase 3 Tantivy delta shard published after the base index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaPointer {
    pub shard_id: String,
    /// BitTorrent v2 infohash (`btmh:1220<64-hex>` or 64-char hex).
    pub bt2_infohash: String,
    /// SHA-256 hex digest of the Phase 3 `ShardIndexManifest` JSON.
    pub manifest_sha256: String,
    pub published_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Cryptographic governance policy pinned by subscribers for a curator feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum GovernancePolicy {
    /// Single Ed25519 curator key (1-of-1).
    SingleKey {
        /// 64-char hex, `ed25519:<hex>`, or `pk:<z-base-32>`.
        public_key: String,
    },
    /// M-of-N multi-curator threshold multisig quorum (e.g. 2-of-3 or 3-of-5).
    ThresholdQuorum {
        /// Minimum distinct authorized signers required (`1 <= threshold <= signers.len()`).
        threshold: usize,
        /// Authorized Ed25519 signer public keys (`pk:...`, `ed25519:...`, or 64-hex).
        signers: Vec<String>,
        /// Optional dedicated Ed25519 public key used as the BEP 44 DHT slot for discovery.
        /// Defaults to the lexicographically smallest signer key when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dht_slot_pubkey: Option<String>,
    },
}

impl GovernancePolicy {
    pub fn single_key(pubkey_bytes: &[u8; 32]) -> Self {
        Self::SingleKey {
            public_key: format!("ed25519:{}", hex::encode(pubkey_bytes)),
        }
    }

    pub fn threshold_quorum(
        threshold: usize,
        signers: Vec<[u8; 32]>,
        dht_slot_pubkey: Option<[u8; 32]>,
    ) -> Result<Self, ManifestError> {
        let policy = Self::ThresholdQuorum {
            threshold,
            signers: signers
                .into_iter()
                .map(|pk| format!("ed25519:{}", hex::encode(pk)))
                .collect(),
            dht_slot_pubkey: dht_slot_pubkey.map(|pk| format!("ed25519:{}", hex::encode(pk))),
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Validates all keys, deduplicates signer set, and enforces `1 <= threshold <= signers.len()`.
    pub fn validate(&self) -> Result<(), ManifestError> {
        match self {
            GovernancePolicy::SingleKey { public_key } => {
                parse_ed25519_pubkey(public_key)?;
                Ok(())
            }
            GovernancePolicy::ThresholdQuorum {
                threshold,
                signers,
                dht_slot_pubkey,
            } => {
                if *threshold == 0 {
                    return Err(ManifestError::InvalidGovernancePolicy(
                        "quorum threshold must be >= 1".into(),
                    ));
                }
                if signers.is_empty() {
                    return Err(ManifestError::InvalidGovernancePolicy(
                        "quorum must specify at least one signer".into(),
                    ));
                }
                let mut unique = HashSet::new();
                for s in signers {
                    let pk = parse_ed25519_pubkey(s)?;
                    if !unique.insert(pk) {
                        return Err(ManifestError::InvalidGovernancePolicy(format!(
                            "duplicate signer key {} in quorum policy",
                            hex::encode(pk)
                        )));
                    }
                }
                if *threshold > unique.len() {
                    return Err(ManifestError::InvalidGovernancePolicy(format!(
                        "quorum threshold {threshold} exceeds unique signer count {}",
                        unique.len()
                    )));
                }
                if let Some(slot) = dht_slot_pubkey {
                    parse_ed25519_pubkey(slot)?;
                }
                Ok(())
            }
        }
    }

    /// Returns the required number of distinct authorized signatures.
    pub fn required_threshold(&self) -> usize {
        match self {
            GovernancePolicy::SingleKey { .. } => 1,
            GovernancePolicy::ThresholdQuorum { threshold, .. } => *threshold,
        }
    }

    /// Returns all normalized 32-byte authorized signer keys (sorted deterministically).
    pub fn normalized_signers(&self) -> Result<Vec<[u8; 32]>, ManifestError> {
        self.validate()?;
        let mut keys = match self {
            GovernancePolicy::SingleKey { public_key } => vec![parse_ed25519_pubkey(public_key)?],
            GovernancePolicy::ThresholdQuorum { signers, .. } => signers
                .iter()
                .map(|s| parse_ed25519_pubkey(s))
                .collect::<Result<Vec<_>, _>>()?,
        };
        keys.sort();
        Ok(keys)
    }

    /// Returns the 32-byte Ed25519 public key used to address this curator's BEP 44 DHT slot.
    pub fn dht_slot_pubkey(&self) -> Result<[u8; 32], ManifestError> {
        self.validate()?;
        match self {
            GovernancePolicy::SingleKey { public_key } => parse_ed25519_pubkey(public_key),
            GovernancePolicy::ThresholdQuorum {
                dht_slot_pubkey: Some(slot),
                ..
            } => parse_ed25519_pubkey(slot),
            GovernancePolicy::ThresholdQuorum {
                dht_slot_pubkey: None,
                ..
            } => {
                let keys = self.normalized_signers()?;
                Ok(keys[0])
            }
        }
    }

    /// Returns `true` only when a single-key BEP 44 record signed by `dht_slot_pubkey()` is
    /// sufficient to satisfy this governance policy.
    ///
    /// Returns `false` for M-of-N quorums (`threshold >= 2`) and for `1-of-N` quorums whose
    /// `dht_slot_pubkey` is not itself an authorized signer.
    pub fn bep44_is_authoritative(&self) -> Result<bool, ManifestError> {
        self.validate()?;
        Ok(self.required_threshold() == 1
            && self.normalized_signers()?.contains(&self.dht_slot_pubkey()?))
    }

    /// Returns `true` when a manifest's `payload.curator_pubkey` matches this pinned policy.
    ///
    /// Prevents cross-curator replay across feeds that share overlapping signers.
    pub fn matches_manifest_curator_pubkey(
        &self,
        manifest_curator_pubkey: &str,
    ) -> Result<bool, ManifestError> {
        self.validate()?;
        let trimmed = manifest_curator_pubkey.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        match self {
            GovernancePolicy::SingleKey { public_key } => {
                let expected = parse_ed25519_pubkey(public_key)?;
                Ok(parse_ed25519_pubkey(trimmed)
                    .map(|actual| actual == expected)
                    .unwrap_or(false))
            }
            GovernancePolicy::ThresholdQuorum { .. } => {
                Ok(trimmed.eq_ignore_ascii_case(&self.canonical_id()?))
            }
        }
    }

    /// Canonical identifier string for this curator governance policy:
    /// - `pk:<z-base-32>` for `SingleKey`
    /// - `quorum:<m>-of-<n>:<first-16-hex-of-sha256>` for `ThresholdQuorum`
    pub fn canonical_id(&self) -> Result<String, ManifestError> {
        self.validate()?;
        match self {
            GovernancePolicy::SingleKey { public_key } => {
                let pk = parse_ed25519_pubkey(public_key)?;
                Ok(format_pkarr_uri(&pk))
            }
            GovernancePolicy::ThresholdQuorum { threshold, .. } => {
                let keys = self.normalized_signers()?;
                let mut h = Sha256::new();
                h.update(b"decentralized-library:quorum-id:v1\0");
                h.update((*threshold as u64).to_be_bytes());
                for k in &keys {
                    h.update(k);
                }
                let digest = hex::encode(h.finalize());
                Ok(format!("quorum:{}-of-{}:{}", threshold, keys.len(), &digest[..32]))
            }
        }
    }
}

/// Optional cryptographic key-rotation notice signed by the CURRENT quorum/key before handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRotationNotice {
    pub next_governance: GovernancePolicy,
    pub effective_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn default_recommended_priority() -> u32 {
    50
}

/// Web-of-Trust peer curator cryptographically vouched for inside a curator's signed root manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendedCurator {
    /// Human-friendly curator name (e.g. "Public Domain Classics").
    pub alias: String,
    /// Pinned governance policy (SingleKey or M-of-N ThresholdQuorum).
    pub governance: GovernancePolicy,
    /// Short plain-English description of the curator's catalog focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Suggested default trust priority (`1..=1000`, default `50`).
    #[serde(default = "default_recommended_priority")]
    pub suggested_priority: u32,
    /// Optional backup Nostr relays (`wss://...` / `ws://...`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nostr_relays: Vec<String>,
    /// Optional static HTTP/HTTPS or Tor `.onion` manifest mirrors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirror_urls: Vec<String>,
    /// Optional local shard directory hint (used for offline or bundled sample catalogs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_shard_dir: Option<String>,
}

/// Identifies which pluggable corpus codec an immutable pinned artifact belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecKind {
    /// Stage A: Immutable per-language / per-domain Zstandard dictionary (`~1–4 MiB`, pure Rust).
    ZstdDict,
    /// Stage B: Deterministic fixed-point int8 neural / context ANS model artifact.
    NeuralAns,
}

/// Content-addressed codec artifact pinned and Ed25519-signed inside [`RootManifestPayload`]
/// (e.g. `raivo-dict-en-prose-v1`, `raivo-dict-en-stem-v1`, or future Stage B `NeuralAns` weights).
///
/// Clients verify `SHA-256(bytes) == artifact_sha256` and cache the immutable artifact once
/// globally — matching the exact integrity pattern of `catalog.zdict`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecArtifactPin {
    /// Immutable human-readable codec ID (e.g. `"raivo-dict-en-prose-v1"`).
    pub codec_id: String,
    /// Pluggable codec family (`zstd_dict` for Stage A, `neural_ans` for Stage B).
    pub codec: CodecKind,
    /// Target ISO language code (`"en"`, `"ru"`, `"fr"`, `"zh"`) or `"*"` for universal.
    pub language: String,
    /// Target domain bucket (`"prose"`, `"stem"`, `"physics"`, `"literature"`) or `"*"`.
    pub domain: String,
    /// Lowercase 64-hex SHA-256 of the immutable artifact bytes (`dict_sha256` / `model_sha256`).
    pub artifact_sha256: String,
    /// BitTorrent v2 infohash (`btmh:1220<64-hex>` or `<64-hex>`) seeding this codec artifact.
    pub bt2_infohash: String,
    /// Exact artifact byte length (e.g. `1_048_576`..`4_194_304` for Stage A 1–4 MiB dicts).
    pub byte_len: u64,
    /// Optional HTTP(S) / IPFS / Tor `.onion` mirror URLs for zero-peer bootstrap.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirror_urls: Vec<String>,
    /// Optional training provenance or human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Returns `true` when `raw` is a safe single ASCII path segment suitable for manifest-supplied
/// identifiers such as `codec_artifacts[].codec_id` or `delta_segments[].shard_id`.
pub fn is_safe_manifest_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && !raw.starts_with('.')
        && !raw.starts_with('-')
        && !raw.contains("..")
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl CodecArtifactPin {
    /// Validates structural invariants of a single content-addressed codec artifact pin.
    pub fn validate(&self) -> Result<(), ManifestError> {
        let cid = self.codec_id.trim();
        if !is_safe_manifest_id(cid) {
            return Err(ManifestError::InvalidManifestField {
                field: "codec_artifacts[].codec_id",
                reason: "codec_id must be a safe single path segment (1..=128 ASCII [a-zA-Z0-9._-], no leading '.'/'-', no '..')".into(),
            });
        }
        if self.language.trim().is_empty() || self.domain.trim().is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field: "codec_artifacts[].language",
                reason: "language and domain must be non-empty (or '*')".into(),
            });
        }
        parse_sha256_hex(&self.artifact_sha256, "codec_artifacts[].artifact_sha256")?;
        normalize_bt2_hash(&self.bt2_infohash)?;
        if self.byte_len == 0 {
            return Err(ManifestError::InvalidManifestField {
                field: "codec_artifacts[].byte_len",
                reason: "byte_len must be > 0".into(),
            });
        }
        Ok(())
    }
}

/// Unsigned root manifest payload published by a curator or curator quorum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootManifestPayload {
    pub schema_version: u32,
    /// Curator primary identifier (`ed25519:<hex>`, `pk:<zbase32>`, or `quorum:...`).
    pub curator_pubkey: String,
    pub curator_name: String,
    /// Strictly monotonic anti-rollback counter (`>= 1`).
    pub sequence: u64,
    /// Publication Unix epoch timestamp in seconds.
    pub timestamp: u64,
    /// BitTorrent v2 infohash of the immutable Base Tantivy shard (`btmh:1220<64-hex>` or `<64-hex>`).
    pub base_index_bt2: String,
    /// SHA-256 hex digest of the base shard's `shard_manifest.json`.
    pub base_manifest_sha256: String,
    /// Ordered list (oldest -> newest) of incremental Delta Tantivy shards.
    #[serde(default)]
    pub delta_segments: Vec<DeltaPointer>,
    /// Optional BitTorrent v2 infohash of the offline SQLite FTS5 + `zstd` bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_sqlite_bt2: Option<String>,
    /// Censorship-resistant bootstrap relays & mirrors (`i2p:...`, `onion:...`, `wss://...`, `https://...`).
    #[serde(default)]
    pub bootstrap_relays: Vec<String>,
    /// Optional signed handoff to a successor governance policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_rotation: Option<KeyRotationNotice>,
    /// Optional Web-of-Trust sibling curators vouched for by this curator.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommended_curators: Vec<RecommendedCurator>,
    /// Optional pinned content-addressed codec artifacts (`ZstdDict` dicts & future `NeuralAns` models)
    /// verified and cached once by clients (`dict_sha256` / `model_sha256` + `bt2_infohash`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub codec_artifacts: Vec<CodecArtifactPin>,
}

impl RootManifestPayload {
    /// Validates structural invariants before signing or accepting a manifest.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(ManifestError::UnsupportedSchemaVersion(self.schema_version));
        }
        if self.sequence == 0 {
            return Err(ManifestError::InvalidManifestField {
                field: "sequence",
                reason: "sequence must be >= 1".into(),
            });
        }
        if self.curator_pubkey.trim().is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field: "curator_pubkey",
                reason: "curator_pubkey cannot be empty".into(),
            });
        }
        if self.curator_name.trim().is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field: "curator_name",
                reason: "curator_name cannot be empty".into(),
            });
        }
        normalize_bt2_hash(&self.base_index_bt2)?;
        parse_sha256_hex(&self.base_manifest_sha256, "base_manifest_sha256")?;
        for delta in &self.delta_segments {
            if !is_safe_manifest_id(&delta.shard_id) {
                return Err(ManifestError::InvalidManifestField {
                    field: "delta_segments[].shard_id",
                    reason: "shard_id must be a safe single path segment (1..=128 ASCII [a-zA-Z0-9._-], no leading '.'/'-', no '..')".into(),
                });
            }
            normalize_bt2_hash(&delta.bt2_infohash)?;
            parse_sha256_hex(&delta.manifest_sha256, "delta_segments[].manifest_sha256")?;
        }
        if let Some(ref offline) = self.offline_sqlite_bt2 {
            normalize_bt2_hash(offline)?;
        }
        if let Some(ref rot) = self.key_rotation {
            rot.next_governance.validate()?;
            if rot.effective_sequence <= self.sequence {
                return Err(ManifestError::InvalidManifestField {
                    field: "key_rotation.effective_sequence",
                    reason: "effective_sequence must be strictly greater than current sequence"
                        .into(),
                });
            }
        }
        for rec in &self.recommended_curators {
            if rec.alias.trim().is_empty() {
                return Err(ManifestError::InvalidManifestField {
                    field: "recommended_curators[].alias",
                    reason: "recommended curator alias cannot be empty".into(),
                });
            }
            rec.governance.validate()?;
        }
        let mut seen_codec_ids = HashSet::new();
        for pin in &self.codec_artifacts {
            pin.validate()?;
            let cid = pin.codec_id.trim();
            if !seen_codec_ids.insert(cid.to_ascii_lowercase()) {
                return Err(ManifestError::InvalidManifestField {
                    field: "codec_artifacts[].codec_id",
                    reason: format!("duplicate codec_id '{cid}'"),
                });
            }
        }
        Ok(())
    }

    /// Finds a pinned codec artifact by its lowercase/uppercase 64-hex `artifact_sha256`.
    pub fn find_codec_artifact_by_sha256(&self, sha256: &str) -> Option<&CodecArtifactPin> {
        self.codec_artifacts
            .iter()
            .find(|c| c.artifact_sha256.eq_ignore_ascii_case(sha256))
    }

    /// Resolves the best-matching pinned codec artifact for `(codec, language, domain)`,
    /// checking exact `(lang, domain)` -> `(lang, "*")` -> `("*", domain)` -> `("*", "*")`.
    pub fn find_codec_artifact_for_bucket(
        &self,
        codec: CodecKind,
        language: &str,
        domain: &str,
    ) -> Option<&CodecArtifactPin> {
        let lang = language.trim().to_ascii_lowercase();
        let dom = domain.trim().to_ascii_lowercase();
        let candidates = [
            (lang.as_str(), dom.as_str()),
            (lang.as_str(), "*"),
            ("*", dom.as_str()),
            ("*", "*"),
        ];
        for (l, d) in candidates {
            if let Some(pin) = self.codec_artifacts.iter().find(|c| {
                c.codec == codec
                    && c.language.eq_ignore_ascii_case(l)
                    && c.domain.eq_ignore_ascii_case(d)
            }) {
                return Some(pin);
            }
        }
        None
    }

    /// Deterministic canonical JSON representation (lexicographically sorted keys at every object depth).
    pub fn canonical_json_bytes(&self) -> Result<Vec<u8>, ManifestError> {
        let value = serde_json::to_value(self)?;
        let canonical = canonicalize_json_value(value);
        Ok(serde_json::to_vec(&canonical)?)
    }

    /// Domain-separated canonical byte sequence signed by Ed25519 curators.
    pub fn canonical_signing_bytes(&self) -> Result<Vec<u8>, ManifestError> {
        let canonical = self.canonical_json_bytes()?;
        let mut buf = Vec::with_capacity(MANIFEST_SIGNING_DOMAIN.len() + canonical.len());
        buf.extend_from_slice(MANIFEST_SIGNING_DOMAIN);
        buf.extend_from_slice(&canonical);
        Ok(buf)
    }

    /// SHA-256 digest of the canonical JSON payload.
    pub fn payload_sha256(&self) -> Result<[u8; 32], ManifestError> {
        let bytes = self.canonical_json_bytes()?;
        let mut h = Sha256::new();
        h.update(&bytes);
        Ok(h.finalize().into())
    }
}

/// Individual Ed25519 signature attached to a [`SignedRootManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuratorSignature {
    /// 64-character lowercase hex Ed25519 public key of the signer.
    pub signer_pubkey_hex: String,
    /// 128-character lowercase hex Ed25519 signature over `payload.canonical_signing_bytes()`.
    pub signature_hex: String,
}

/// Outcome of cryptographically verifying a [`SignedRootManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedManifestReport {
    pub curator_id: String,
    pub sequence: u64,
    pub timestamp: u64,
    pub valid_signers: Vec<String>,
    pub threshold_required: usize,
    pub payload_sha256_hex: String,
}

/// Signed root manifest carrying 1 (SingleKey) or M-of-N (ThresholdQuorum) Ed25519 signatures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRootManifest {
    pub payload: RootManifestPayload,
    pub signatures: Vec<CuratorSignature>,
}

impl SignedRootManifest {
    /// Creates a newly signed root manifest with an initial curator signature.
    pub fn sign_new(
        payload: RootManifestPayload,
        keypair: &CuratorKeypair,
    ) -> Result<Self, ManifestError> {
        payload.validate()?;
        let mut manifest = Self {
            payload,
            signatures: Vec::new(),
        };
        manifest.co_sign(keypair)?;
        Ok(manifest)
    }

    /// Appends a distinct curator's signature to support offline M-of-N co-signing workflows.
    pub fn co_sign(&mut self, keypair: &CuratorKeypair) -> Result<(), ManifestError> {
        self.payload.validate()?;
        let signer_hex = keypair.public_key_hex();
        if self
            .signatures
            .iter()
            .any(|s| s.signer_pubkey_hex.eq_ignore_ascii_case(&signer_hex))
        {
            return Err(ManifestError::DuplicateSigner(signer_hex));
        }
        let msg = self.payload.canonical_signing_bytes()?;
        let sig = keypair.sign_bytes(&msg);
        self.signatures.push(CuratorSignature {
            signer_pubkey_hex: signer_hex,
            signature_hex: hex::encode(sig),
        });
        Ok(())
    }

    /// Strictly verifies the manifest against a pinned [`GovernancePolicy`] and optional
    /// anti-rollback `min_sequence` watermark.
    ///
    /// Security checks enforced:
    /// 1. Payload schema and hash field integrity.
    /// 2. Cross-curator replay binding: `payload.curator_pubkey` matches `policy`.
    /// 3. Anti-rollback: `payload.sequence >= min_sequence` (when provided).
    /// 4. Zero duplicate signers (prevents ballot-stuffing a 2-of-3 quorum with 1 key).
    /// 5. Strict Ed25519 (`verify_strict`) over domain-separated canonical JSON for every signature.
    /// 6. Every signature must come from an authorized signer in `policy`.
    /// 7. Total distinct valid authorized signatures `>= policy.required_threshold()`.
    pub fn verify(
        &self,
        policy: &GovernancePolicy,
        min_sequence: Option<u64>,
    ) -> Result<VerifiedManifestReport, ManifestError> {
        policy.validate()?;
        self.payload.validate()?;

        if !policy.matches_manifest_curator_pubkey(&self.payload.curator_pubkey)? {
            return Err(ManifestError::InvalidManifestField {
                field: "curator_pubkey",
                reason: format!(
                    "manifest curator_pubkey '{}' does not match pinned governance policy '{}'",
                    self.payload.curator_pubkey,
                    policy.canonical_id()?
                ),
            });
        }

        if let Some(min_seq) = min_sequence {
            if self.payload.sequence < min_seq {
                return Err(ManifestError::RollbackDetected {
                    received: self.payload.sequence,
                    min_expected: min_seq,
                });
            }
        }

        let authorized: HashSet<[u8; 32]> = policy.normalized_signers()?.into_iter().collect();
        let msg = self.payload.canonical_signing_bytes()?;
        let mut seen_signers: HashSet<[u8; 32]> = HashSet::new();
        let mut valid_signers: Vec<String> = Vec::new();

        for sig_entry in &self.signatures {
            let pk = parse_ed25519_pubkey(&sig_entry.signer_pubkey_hex)?;
            if !seen_signers.insert(pk) {
                return Err(ManifestError::DuplicateSigner(hex::encode(pk)));
            }
            if !authorized.contains(&pk) {
                return Err(ManifestError::UnauthorizedSigner(hex::encode(pk)));
            }
            let sig_bytes = parse_sig_64(&sig_entry.signature_hex)?;
            verify_ed25519_strict(&pk, &msg, &sig_bytes)?;
            valid_signers.push(hex::encode(pk));
        }

        let required = policy.required_threshold();
        if valid_signers.len() < required {
            return Err(ManifestError::InsufficientQuorum {
                valid: valid_signers.len(),
                required,
            });
        }

        valid_signers.sort();
        Ok(VerifiedManifestReport {
            curator_id: policy.canonical_id()?,
            sequence: self.payload.sequence,
            timestamp: self.payload.timestamp,
            valid_signers,
            threshold_required: required,
            payload_sha256_hex: hex::encode(self.payload.payload_sha256()?),
        })
    }

    /// Verifies a manifest against `policy` while enforcing an irrevocable `pending_rotation`.
    ///
    /// - When `sequence >= rot.effective_sequence`, verifies **exclusively** against
    ///   `rot.next_governance` (never falling back to the retiring `policy`).
    /// - When `sequence < rot.effective_sequence`, verifies against `policy` and forbids
    ///   replacing or redirecting the committed `pending_rotation`.
    ///
    /// Returns `(report, rotated)`.
    pub fn verify_with_rotation(
        &self,
        policy: &GovernancePolicy,
        pending_rotation: Option<&KeyRotationNotice>,
        min_sequence: Option<u64>,
    ) -> Result<(VerifiedManifestReport, bool), ManifestError> {
        if let Some(rot) = pending_rotation {
            rot.next_governance.validate()?;
            if self.payload.sequence >= rot.effective_sequence {
                let report = self.verify(&rot.next_governance, min_sequence)?;
                return Ok((report, true));
            }
            let report = self.verify(policy, min_sequence)?;
            if let Some(ref incoming_rot) = self.payload.key_rotation {
                if incoming_rot != rot {
                    return Err(ManifestError::InvalidManifestField {
                        field: "key_rotation",
                        reason: "retiring governance cannot modify or replace an already-committed pending key rotation".into(),
                    });
                }
            }
            Ok((report, false))
        } else {
            let report = self.verify(policy, min_sequence)?;
            Ok((report, false))
        }
    }

    pub fn save_json(&self, path: &Path) -> Result<(), ManifestError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(path, bytes)?;
        Ok(())
    }

    pub fn load_json(path: &Path) -> Result<Self, ManifestError> {
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

/// Parses a BitTorrent v2 infohash from `btmh:1220<64-hex>` or bare `<64-hex>` into 32 raw bytes.
pub fn normalize_bt2_hash(input: &str) -> Result<[u8; 32], ManifestError> {
    let trimmed = input.trim();
    let hex_part = trimmed
        .strip_prefix("btmh:1220")
        .or_else(|| trimmed.strip_prefix("urn:btmh:1220"))
        .unwrap_or(trimmed);
    parse_sha256_hex(hex_part, "bt2_infohash")
}

/// Formats a 32-byte BitTorrent v2 infohash as a canonical `btmh:1220<64-hex>` URI.
pub fn format_bt2_uri(hash: &[u8; 32]) -> String {
    format!("btmh:1220{}", hex::encode(hash))
}

pub fn parse_sha256_hex(input: &str, field: &'static str) -> Result<[u8; 32], ManifestError> {
    let bytes = hex::decode(input.trim()).map_err(|e| ManifestError::InvalidManifestField {
        field,
        reason: format!("invalid hex: {e}"),
    })?;
    bytes
        .try_into()
        .map_err(|v: Vec<u8>| ManifestError::InvalidManifestField {
            field,
            reason: format!("expected 32-byte SHA-256 digest, got {} bytes", v.len()),
        })
}

fn parse_sig_64(sig_hex: &str) -> Result<[u8; 64], ManifestError> {
    let bytes = hex::decode(sig_hex.trim())
        .map_err(|e| ManifestError::InvalidSignatureEncoding(format!("invalid hex: {e}")))?;
    bytes
        .try_into()
        .map_err(|v: Vec<u8>| ManifestError::InvalidSignatureEncoding(format!(
            "expected 64-byte Ed25519 signature, got {} bytes",
            v.len()
        )))
}

/// Recursively sorts all JSON object keys lexicographically so canonical signing bytes
/// are 100% deterministic independent of `serde_json` feature flags or insertion order.
fn canonicalize_json_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<String, serde_json::Value> = map
                .into_iter()
                .map(|(k, v)| (k, canonicalize_json_value(v)))
                .collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json_value).collect())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload(curator_pubkey: String, sequence: u64) -> RootManifestPayload {
        RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey,
            curator_name: "Open Science Collective".into(),
            sequence,
            timestamp: 1_797_724_800,
            base_index_bt2: format!("btmh:1220{}", "ab".repeat(32)),
            base_manifest_sha256: "cd".repeat(32),
            delta_segments: vec![DeltaPointer {
                shard_id: "delta-2026-w51".into(),
                bt2_infohash: format!("btmh:1220{}", "ef".repeat(32)),
                manifest_sha256: "12".repeat(32),
                published_at: 1_797_724_800,
                description: Some("Weekly open-access errata".into()),
            }],
            offline_sqlite_bt2: Some(format!("btmh:1220{}", "34".repeat(32))),
            bootstrap_relays: vec![
                "wss://relay.example.invalid".into(),
                "onion:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.onion".into(),
            ],
            key_rotation: None,
            recommended_curators: vec![],
            codec_artifacts: vec![],
        }
    }

    #[test]
    fn pinned_codec_artifacts_validate_resolve_and_sign_strictly() {
        let kp = CuratorKeypair::generate().unwrap();
        let policy = GovernancePolicy::single_key(&kp.public_key_bytes());
        let mut payload = sample_payload(kp.ed25519_uri(), 10);
        payload.codec_artifacts.push(CodecArtifactPin {
            codec_id: "raivo-dict-en-prose-v1".into(),
            codec: CodecKind::ZstdDict,
            language: "en".into(),
            domain: "prose".into(),
            artifact_sha256: "aa".repeat(32),
            bt2_infohash: format!("btmh:1220{}", "bb".repeat(32)),
            byte_len: 2 * 1024 * 1024,
            mirror_urls: vec!["https://codecs.example.invalid/raivo-dict-en-prose-v1.zdict".into()],
            description: Some("2 MiB immutable English prose canonical .rbk Zstd dictionary".into()),
        });
        payload.codec_artifacts.push(CodecArtifactPin {
            codec_id: "raivo-dict-en-stem-v1".into(),
            codec: CodecKind::ZstdDict,
            language: "en".into(),
            domain: "stem".into(),
            artifact_sha256: "cc".repeat(32),
            bt2_infohash: format!("btmh:1220{}", "dd".repeat(32)),
            byte_len: 2 * 1024 * 1024,
            mirror_urls: vec![],
            description: None,
        });

        let signed = SignedRootManifest::sign_new(payload, &kp).unwrap();
        signed.verify(&policy, Some(10)).unwrap();

        // Lookup by SHA-256 and by (codec, language, domain) bucket
        assert_eq!(
            signed
                .payload
                .find_codec_artifact_by_sha256(&"aa".repeat(32))
                .map(|c| c.codec_id.as_str()),
            Some("raivo-dict-en-prose-v1")
        );
        assert_eq!(
            signed
                .payload
                .find_codec_artifact_for_bucket(CodecKind::ZstdDict, "en", "stem")
                .map(|c| c.codec_id.as_str()),
            Some("raivo-dict-en-stem-v1")
        );

        // Tampering with pinned dict_sha256 invalidates the curator's Ed25519 signature!
        let mut tampered = signed.clone();
        tampered.payload.codec_artifacts[0].artifact_sha256 = "ff".repeat(32);
        assert!(matches!(
            tampered.verify(&policy, Some(10)),
            Err(ManifestError::InvalidSignature { .. })
        ));
    }

    #[test]
    fn single_key_sign_verify_tamper_and_rollback_detection() {
        let kp = CuratorKeypair::generate().unwrap();
        let policy = GovernancePolicy::single_key(&kp.public_key_bytes());
        let payload = sample_payload(kp.ed25519_uri(), 42);

        let manifest = SignedRootManifest::sign_new(payload, &kp).unwrap();
        let report = manifest.verify(&policy, Some(42)).unwrap();
        assert_eq!(report.sequence, 42);
        assert_eq!(report.valid_signers, vec![kp.public_key_hex()]);

        // Anti-rollback: sequence 42 MUST be rejected if client already saw sequence 43!
        let err = manifest.verify(&policy, Some(43)).unwrap_err();
        assert!(matches!(
            err,
            ManifestError::RollbackDetected {
                received: 42,
                min_expected: 43
            }
        ));

        // Tampering with even 1 bit of payload invalidates signature
        let mut tampered = manifest.clone();
        tampered.payload.curator_name = "Evil Mirror".into();
        let err = tampered.verify(&policy, None).unwrap_err();
        assert!(matches!(err, ManifestError::InvalidSignature { .. }));
    }

    #[test]
    fn m_of_n_quorum_signing_enforcement_and_ballot_stuffing_rejection() {
        let k1 = CuratorKeypair::generate().unwrap();
        let k2 = CuratorKeypair::generate().unwrap();
        let k3 = CuratorKeypair::generate().unwrap();
        let rogue = CuratorKeypair::generate().unwrap();

        let policy = GovernancePolicy::threshold_quorum(
            2,
            vec![
                k1.public_key_bytes(),
                k2.public_key_bytes(),
                k3.public_key_bytes(),
            ],
            None,
        )
        .unwrap();

        let payload = sample_payload(policy.canonical_id().unwrap(), 7);
        let mut manifest = SignedRootManifest::sign_new(payload, &k1).unwrap();

        // 1-of-3 signature is insufficient for 2-of-3 quorum
        let err = manifest.verify(&policy, None).unwrap_err();
        assert!(matches!(
            err,
            ManifestError::InsufficientQuorum {
                valid: 1,
                required: 2
            }
        ));

        // Duplicate signature from k1 is rejected (prevents ballot stuffing!)
        assert!(matches!(
            manifest.co_sign(&k1),
            Err(ManifestError::DuplicateSigner(_))
        ));
        let mut stuffed = manifest.clone();
        stuffed.signatures.push(manifest.signatures[0].clone());
        assert!(matches!(
            stuffed.verify(&policy, None),
            Err(ManifestError::DuplicateSigner(_))
        ));

        // Rogue key outside policy is rejected
        let mut with_rogue = manifest.clone();
        with_rogue.co_sign(&rogue).unwrap();
        assert!(matches!(
            with_rogue.verify(&policy, None),
            Err(ManifestError::UnauthorizedSigner(_))
        ));

        // Adding k3's co-signature satisfies 2-of-3 quorum!
        manifest.co_sign(&k3).unwrap();
        let report = manifest.verify(&policy, Some(1)).unwrap();
        assert_eq!(report.threshold_required, 2);
        assert_eq!(report.valid_signers.len(), 2);
        assert!(report.valid_signers.contains(&k1.public_key_hex()));
        assert!(report.valid_signers.contains(&k3.public_key_hex()));
    }

    #[test]
    fn manifest_validate_rejects_traversal_delta_shard_id_and_codec_id() {
        let kp = CuratorKeypair::generate().unwrap();
        let bad_ids = ["..", ".", "", "../escape", "a/b", ".hidden", "foo..bar", "-flag", "a\\b"];

        for bad in bad_ids {
            let mut payload = sample_payload(kp.ed25519_uri(), 5);
            payload.delta_segments.push(DeltaPointer {
                shard_id: bad.to_owned(),
                bt2_infohash: "b".repeat(64),
                manifest_sha256: "c".repeat(64),
                published_at: 1,
                description: None,
            });
            assert!(
                payload.validate().is_err(),
                "delta.shard_id={bad:?} must be rejected"
            );

            let mut codec_payload = sample_payload(kp.ed25519_uri(), 5);
            codec_payload.codec_artifacts.push(CodecArtifactPin {
                codec_id: bad.to_owned(),
                codec: CodecKind::ZstdDict,
                language: "en".into(),
                domain: "prose".into(),
                artifact_sha256: "a".repeat(64),
                bt2_infohash: "b".repeat(64),
                byte_len: 1024,
                mirror_urls: vec![],
                description: None,
            });
            assert!(
                codec_payload.validate().is_err(),
                "codec_id={bad:?} must be rejected"
            );
        }

        let mut ok_payload = sample_payload(kp.ed25519_uri(), 5);
        ok_payload.delta_segments.push(DeltaPointer {
            shard_id: "delta-2026.12_v1".into(),
            bt2_infohash: "b".repeat(64),
            manifest_sha256: "c".repeat(64),
            published_at: 2,
            description: None,
        });
        assert!(ok_payload.validate().is_ok());
    }

    #[test]
    fn verify_blocks_cross_curator_replay_and_checks_bep44_authority() {
        let k1 = CuratorKeypair::generate().unwrap();
        let k2 = CuratorKeypair::generate().unwrap();
        let k3 = CuratorKeypair::generate().unwrap();
        let k4 = CuratorKeypair::generate().unwrap();

        let q_a = GovernancePolicy::threshold_quorum(
            2,
            vec![
                k1.public_key_bytes(),
                k2.public_key_bytes(),
                k3.public_key_bytes(),
            ],
            None,
        )
        .unwrap();
        let q_b = GovernancePolicy::threshold_quorum(
            2,
            vec![
                k1.public_key_bytes(),
                k2.public_key_bytes(),
                k4.public_key_bytes(),
            ],
            None,
        )
        .unwrap();
        let q_1_of_2_ext_slot = GovernancePolicy::threshold_quorum(
            1,
            vec![k1.public_key_bytes(), k2.public_key_bytes()],
            Some(k4.public_key_bytes()),
        )
        .unwrap();
        let single_k1 = GovernancePolicy::single_key(&k1.public_key_bytes());
        let single_k2 = GovernancePolicy::single_key(&k2.public_key_bytes());

        assert!(single_k1.bep44_is_authoritative().unwrap());
        assert!(!q_a.bep44_is_authoritative().unwrap());
        assert!(!q_1_of_2_ext_slot.bep44_is_authoritative().unwrap());

        // Manifest from Quorum A signed by k1 & k2 cannot be replayed onto Quorum B.
        let mut m_qa = SignedRootManifest::sign_new(
            sample_payload(q_a.canonical_id().unwrap(), 5),
            &k1,
        )
        .unwrap();
        m_qa.co_sign(&k2).unwrap();
        assert!(m_qa.verify(&q_a, None).is_ok());
        assert!(matches!(
            m_qa.verify(&q_b, None),
            Err(ManifestError::InvalidManifestField {
                field: "curator_pubkey",
                ..
            })
        ));

        // SingleKey k1 manifest works with both ed25519: and pk: forms, but fails on k2 or 1-of-2 quorum.
        let m_k1_ed = SignedRootManifest::sign_new(sample_payload(k1.ed25519_uri(), 1), &k1).unwrap();
        let m_k1_pk = SignedRootManifest::sign_new(sample_payload(k1.pkarr_uri(), 1), &k1).unwrap();
        assert!(m_k1_ed.verify(&single_k1, None).is_ok());
        assert!(m_k1_pk.verify(&single_k1, None).is_ok());
        assert!(m_k1_ed.verify(&single_k2, None).is_err());
        let q_1_of_2 = GovernancePolicy::threshold_quorum(
            1,
            vec![k1.public_key_bytes(), k2.public_key_bytes()],
            None,
        )
        .unwrap();
        assert!(matches!(
            m_k1_ed.verify(&q_1_of_2, None),
            Err(ManifestError::InvalidManifestField {
                field: "curator_pubkey",
                ..
            })
        ));
        let m_q12 = SignedRootManifest::sign_new(
            sample_payload(q_1_of_2.canonical_id().unwrap(), 1),
            &k1,
        )
        .unwrap();
        assert!(m_q12.verify(&single_k1, None).is_err());
    }

    #[test]
    fn verify_with_rotation_enforces_cutoff_and_forbids_redirection() {
        let old_k = CuratorKeypair::generate().unwrap();
        let new_k = CuratorKeypair::generate().unwrap();
        let evil_k = CuratorKeypair::generate().unwrap();
        let old_gov = GovernancePolicy::single_key(&old_k.public_key_bytes());
        let new_gov = GovernancePolicy::single_key(&new_k.public_key_bytes());
        let evil_gov = GovernancePolicy::single_key(&evil_k.public_key_bytes());

        let rot = KeyRotationNotice {
            next_governance: new_gov.clone(),
            effective_sequence: 15,
            reason: Some("Planned key rotation".into()),
        };

        // Pre-cutoff redirect to attacker key MUST fail.
        let mut redirect_payload = sample_payload(old_k.ed25519_uri(), 12);
        redirect_payload.key_rotation = Some(KeyRotationNotice {
            next_governance: evil_gov,
            effective_sequence: 13,
            reason: Some("Hijack".into()),
        });
        let redirect_m = SignedRootManifest::sign_new(redirect_payload, &old_k).unwrap();
        assert!(matches!(
            redirect_m.verify_with_rotation(&old_gov, Some(&rot), Some(10)),
            Err(ManifestError::InvalidManifestField {
                field: "key_rotation",
                ..
            })
        ));

        // At cutoff seq=15, old key with key_rotation: None MUST fail.
        let old_cutoff = SignedRootManifest::sign_new(sample_payload(old_k.ed25519_uri(), 15), &old_k).unwrap();
        assert!(old_cutoff
            .verify_with_rotation(&old_gov, Some(&rot), Some(10))
            .is_err());

        // At cutoff seq=15, new governance MUST succeed and report rotated = true.
        let new_cutoff = SignedRootManifest::sign_new(sample_payload(new_k.ed25519_uri(), 15), &new_k).unwrap();
        let (rep, rotated) = new_cutoff
            .verify_with_rotation(&old_gov, Some(&rot), Some(10))
            .unwrap();
        assert!(rotated);
        assert_eq!(rep.sequence, 15);
        assert_eq!(rep.curator_id, new_gov.canonical_id().unwrap());
    }
}
