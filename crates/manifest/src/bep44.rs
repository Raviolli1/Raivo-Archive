//! Strict `BEP 44` (`<= 1000` bytes) compact Mainline DHT pointer codec,
//! Ed25519 signing preimage, and strict verification compatible with `libtorrent-rasterbar` 2.0.
//!
//! Per BEP 44:
//! - The bencoded value `v` MUST NOT exceed `1000` bytes.
//! - The optional `salt` MUST NOT exceed `64` bytes.
//! - The Ed25519 signature covers:
//!   - `[4:salt<len>:<salt>]3:seqi<seq>e1:v<bencoded_value>`
//! - Dictionary keys in `v` MUST be sorted strictly in raw lexicographical byte order
//!   so `libtorrent-rasterbar`'s `lt::bencode(lt::entry)` reproduces identical bytes.

use container_index::bencode::{self, BencodeNode};

use crate::error::ManifestError;
use crate::keygen::{verify_ed25519_strict, CuratorKeypair};
use crate::model::{format_bt2_uri, normalize_bt2_hash, parse_sha256_hex, SignedRootManifest};

pub const BEP44_MAX_VALUE_BYTES: usize = 1000;
pub const BEP44_MAX_SALT_BYTES: usize = 64;
pub const BEP44_DEFAULT_SALT: &str = "dlib:v1";
pub const COMPACT_POINTER_VERSION: u64 = 1;

/// Compact Mainline DHT pointer fitting strictly within BEP 44's `1000`-byte cap.
///
/// Canonical bencode dictionary keys (sorted ASCII):
/// - `b`: 32-byte raw BitTorrent v2 infohash of Base Tantivy shard
/// - `d`: optional list of 32-byte raw BitTorrent v2 infohashes for incremental Delta shards
/// - `h`: 32-byte raw SHA-256 of the full [`SignedRootManifest`] canonical JSON payload
/// - `m`: optional UTF-8 mirror/relay hint (e.g. `onion:...`, `wss://...`, `https://...`, or `btmh:...`)
/// - `o`: optional 32-byte raw BitTorrent v2 infohash of offline SQLite FTS5 bundle
/// - `q`: monotonic sequence number (must equal BEP 44 `seq`)
/// - `t`: Unix epoch timestamp (seconds)
/// - `v`: compact pointer schema version (`1`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactDhtPointer {
    pub version: u64,
    pub sequence: u64,
    pub timestamp: u64,
    pub base_index_bt2: [u8; 32],
    pub manifest_payload_sha256: [u8; 32],
    pub delta_bt2_hashes: Vec<[u8; 32]>,
    pub offline_sqlite_bt2: Option<[u8; 32]>,
    pub mirror_hint: Option<String>,
}

impl CompactDhtPointer {
    /// Derives a compact `<1000`-byte BEP 44 DHT pointer from a [`SignedRootManifest`].
    pub fn from_manifest(
        manifest: &SignedRootManifest,
        mirror_hint: Option<String>,
    ) -> Result<Self, ManifestError> {
        let base_index_bt2 = normalize_bt2_hash(&manifest.payload.base_index_bt2)?;
        let manifest_payload_sha256 = manifest.payload.payload_sha256()?;
        let mut delta_bt2_hashes = Vec::with_capacity(manifest.payload.delta_segments.len());
        for d in &manifest.payload.delta_segments {
            delta_bt2_hashes.push(normalize_bt2_hash(&d.bt2_infohash)?);
        }
        let offline_sqlite_bt2 = match &manifest.payload.offline_sqlite_bt2 {
            Some(h) => Some(normalize_bt2_hash(h)?),
            None => None,
        };
        let hint = mirror_hint.or_else(|| manifest.payload.bootstrap_relays.first().cloned());

        let ptr = Self {
            version: COMPACT_POINTER_VERSION,
            sequence: manifest.payload.sequence,
            timestamp: manifest.payload.timestamp,
            base_index_bt2,
            manifest_payload_sha256,
            delta_bt2_hashes,
            offline_sqlite_bt2,
            mirror_hint: hint,
        };
        // Eagerly enforce BEP 44 1000-byte invariant.
        let _ = ptr.to_canonical_bencode()?;
        Ok(ptr)
    }

    pub fn base_index_bt2_uri(&self) -> String {
        format_bt2_uri(&self.base_index_bt2)
    }

    pub fn manifest_payload_sha256_hex(&self) -> String {
        hex::encode(self.manifest_payload_sha256)
    }

    /// Encodes into strictly canonical bencode (keys sorted: `b`, `d`, `h`, `m`, `o`, `q`, `t`, `v`)
    /// and verifies the result fits within [`BEP44_MAX_VALUE_BYTES`] (`<= 1000` bytes).
    pub fn to_canonical_bencode(&self) -> Result<Vec<u8>, ManifestError> {
        let mut out = Vec::with_capacity(256);
        out.push(b'd');

        // Key "b": 32-byte raw base_index_bt2
        write_bencode_bytes(&mut out, b"b");
        write_bencode_bytes(&mut out, &self.base_index_bt2);

        // Key "d": optional list of 32-byte raw delta hashes
        if !self.delta_bt2_hashes.is_empty() {
            write_bencode_bytes(&mut out, b"d");
            out.push(b'l');
            for dh in &self.delta_bt2_hashes {
                write_bencode_bytes(&mut out, dh);
            }
            out.push(b'e');
        }

        // Key "h": 32-byte raw manifest_payload_sha256
        write_bencode_bytes(&mut out, b"h");
        write_bencode_bytes(&mut out, &self.manifest_payload_sha256);

        // Key "m": optional UTF-8 mirror hint
        if let Some(ref hint) = self.mirror_hint {
            if !hint.is_empty() {
                write_bencode_bytes(&mut out, b"m");
                write_bencode_bytes(&mut out, hint.as_bytes());
            }
        }

        // Key "o": optional 32-byte raw offline SQLite bt2 infohash
        if let Some(ref offline) = self.offline_sqlite_bt2 {
            write_bencode_bytes(&mut out, b"o");
            write_bencode_bytes(&mut out, offline);
        }

        // Key "q": sequence integer
        write_bencode_bytes(&mut out, b"q");
        write_bencode_int(&mut out, self.sequence as i64);

        // Key "t": timestamp integer
        write_bencode_bytes(&mut out, b"t");
        write_bencode_int(&mut out, self.timestamp as i64);

        // Key "v": compact schema version
        write_bencode_bytes(&mut out, b"v");
        write_bencode_int(&mut out, self.version as i64);

        out.push(b'e');

        if out.len() > BEP44_MAX_VALUE_BYTES {
            return Err(ManifestError::Bep44PayloadTooLarge { size: out.len() });
        }
        Ok(out)
    }

    /// Decodes a canonical bencode BEP 44 pointer.
    pub fn from_bencode(bytes: &[u8]) -> Result<Self, ManifestError> {
        if bytes.len() > BEP44_MAX_VALUE_BYTES {
            return Err(ManifestError::Bep44PayloadTooLarge { size: bytes.len() });
        }
        let node = bencode::parse(bytes)
            .map_err(|e| ManifestError::Bep44Decode(format!("invalid bencode: {e}")))?;
        if node.as_dict().is_none() {
            return Err(ManifestError::Bep44Decode(
                "BEP 44 pointer root must be a bencode dictionary".into(),
            ));
        }

        let version = req_u64(&node, b"v")?;
        if version != COMPACT_POINTER_VERSION {
            return Err(ManifestError::Bep44Decode(format!(
                "unsupported compact pointer version {version}"
            )));
        }
        let sequence = req_u64(&node, b"q")?;
        let timestamp = req_u64(&node, b"t")?;
        let base_index_bt2 = req_bytes_32(&node, b"b")?;
        let manifest_payload_sha256 = req_bytes_32(&node, b"h")?;

        let mut delta_bt2_hashes = Vec::new();
        if let Some(d_node) = node.dict_get(b"d") {
            let list = d_node.as_list().ok_or_else(|| {
                ManifestError::Bep44Decode("field 'd' must be a bencode list".into())
            })?;
            for item in list {
                let raw = item.as_bytes().ok_or_else(|| {
                    ManifestError::Bep44Decode("delta entry in 'd' must be bytes".into())
                })?;
                let arr: [u8; 32] = raw.try_into().map_err(|_| {
                    ManifestError::Bep44Decode(format!(
                        "delta hash in 'd' must be 32 bytes, got {}",
                        raw.len()
                    ))
                })?;
                delta_bt2_hashes.push(arr);
            }
        }

        let offline_sqlite_bt2 = match node.dict_get(b"o") {
            Some(o_node) => {
                let raw = o_node.as_bytes().ok_or_else(|| {
                    ManifestError::Bep44Decode("field 'o' must be 32 bytes".into())
                })?;
                let arr: [u8; 32] = raw.try_into().map_err(|_| {
                    ManifestError::Bep44Decode(format!(
                        "field 'o' must be 32 bytes, got {}",
                        raw.len()
                    ))
                })?;
                Some(arr)
            }
            None => None,
        };

        let mirror_hint = match node.dict_get(b"m") {
            Some(m_node) => {
                let s = m_node.as_str().ok_or_else(|| {
                    ManifestError::Bep44Decode("field 'm' must be valid UTF-8".into())
                })?;
                Some(s.to_owned())
            }
            None => None,
        };

        Ok(Self {
            version,
            sequence,
            timestamp,
            base_index_bt2,
            manifest_payload_sha256,
            delta_bt2_hashes,
            offline_sqlite_bt2,
            mirror_hint,
        })
    }

    /// Checks whether a full [`SignedRootManifest`] matches this BEP 44 pointer's hash & sequence.
    pub fn matches_manifest(&self, manifest: &SignedRootManifest) -> Result<bool, ManifestError> {
        let base_bt2 = normalize_bt2_hash(&manifest.payload.base_index_bt2)?;
        let payload_hash = manifest.payload.payload_sha256()?;
        let _ = parse_sha256_hex(&manifest.payload.base_manifest_sha256, "base_manifest_sha256")?;
        Ok(self.sequence == manifest.payload.sequence
            && self.base_index_bt2 == base_bt2
            && self.manifest_payload_sha256 == payload_hash)
    }
}

/// Builds the exact BEP 44 Ed25519 signing buffer:
/// `[4:salt<len>:<salt>]3:seqi<seq>e1:v<bencoded_value>`.
pub fn bep44_signing_buffer(
    salt: &str,
    seq: i64,
    bencoded_value: &[u8],
) -> Result<Vec<u8>, ManifestError> {
    if salt.len() > BEP44_MAX_SALT_BYTES {
        return Err(ManifestError::Bep44SaltTooLong { size: salt.len() });
    }
    if seq < 0 {
        return Err(ManifestError::Bep44Decode(format!(
            "BEP 44 sequence must be >= 0, got {seq}"
        )));
    }
    if bencoded_value.is_empty() || bencoded_value.len() > BEP44_MAX_VALUE_BYTES {
        return Err(ManifestError::Bep44PayloadTooLarge {
            size: bencoded_value.len(),
        });
    }

    let mut buf = Vec::with_capacity(64 + salt.len() + bencoded_value.len());
    if !salt.is_empty() {
        write_bencode_bytes(&mut buf, b"salt");
        write_bencode_bytes(&mut buf, salt.as_bytes());
    }
    write_bencode_bytes(&mut buf, b"seq");
    write_bencode_int(&mut buf, seq);
    write_bencode_bytes(&mut buf, b"v");
    buf.extend_from_slice(bencoded_value);
    Ok(buf)
}

/// Signed `BEP 44` mutable DHT record ready to publish via `libtorrent-rasterbar`
/// or returned from a DHT lookup for strict local verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedBep44Record {
    pub public_key: [u8; 32],
    pub salt: String,
    pub seq: i64,
    pub bencoded_value: Vec<u8>,
    pub signature: [u8; 64],
}

impl SignedBep44Record {
    /// Signs a [`CompactDhtPointer`] into a `BEP 44` mutable item using `keypair`.
    pub fn sign(
        keypair: &CuratorKeypair,
        salt: impl Into<String>,
        pointer: &CompactDhtPointer,
    ) -> Result<Self, ManifestError> {
        let salt = salt.into();
        let seq = i64::try_from(pointer.sequence).map_err(|_| {
            ManifestError::Bep44Decode("sequence exceeds i64::MAX for BEP 44".into())
        })?;
        let bencoded_value = pointer.to_canonical_bencode()?;
        let preimage = bep44_signing_buffer(&salt, seq, &bencoded_value)?;
        let signature = keypair.sign_bytes(&preimage);

        Ok(Self {
            public_key: keypair.public_key_bytes(),
            salt,
            seq,
            bencoded_value,
            signature,
        })
    }

    /// Verifies the `BEP 44` Ed25519 signature strictly and decodes the [`CompactDhtPointer`].
    pub fn verify(
        &self,
        expected_pubkey: Option<&[u8; 32]>,
        min_sequence: Option<u64>,
    ) -> Result<CompactDhtPointer, ManifestError> {
        if let Some(exp) = expected_pubkey {
            if &self.public_key != exp {
                return Err(ManifestError::UnauthorizedSigner(hex::encode(self.public_key)));
            }
        }
        let preimage = bep44_signing_buffer(&self.salt, self.seq, &self.bencoded_value)?;
        verify_ed25519_strict(&self.public_key, &preimage, &self.signature)?;

        let pointer = CompactDhtPointer::from_bencode(&self.bencoded_value)?;
        if pointer.sequence as i64 != self.seq {
            return Err(ManifestError::Bep44Decode(format!(
                "BEP 44 envelope seq ({}) disagrees with inner pointer sequence ({})",
                self.seq, pointer.sequence
            )));
        }
        if let Some(min_seq) = min_sequence {
            if pointer.sequence < min_seq {
                return Err(ManifestError::RollbackDetected {
                    received: pointer.sequence,
                    min_expected: min_seq,
                });
            }
        }
        Ok(pointer)
    }
}

fn write_bencode_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(data);
}

fn write_bencode_int(out: &mut Vec<u8>, value: i64) {
    out.push(b'i');
    out.extend_from_slice(value.to_string().as_bytes());
    out.push(b'e');
}

fn req_u64(node: &BencodeNode<'_>, key: &[u8]) -> Result<u64, ManifestError> {
    let val = node
        .dict_get(key)
        .and_then(BencodeNode::as_int)
        .ok_or_else(|| {
            ManifestError::Bep44Decode(format!(
                "missing or non-integer field '{}'",
                String::from_utf8_lossy(key)
            ))
        })?;
    u64::try_from(val).map_err(|_| {
        ManifestError::Bep44Decode(format!(
            "negative integer {val} in field '{}'",
            String::from_utf8_lossy(key)
        ))
    })
}

fn req_bytes_32(node: &BencodeNode<'_>, key: &[u8]) -> Result<[u8; 32], ManifestError> {
    let raw = node
        .dict_get(key)
        .and_then(BencodeNode::as_bytes)
        .ok_or_else(|| {
            ManifestError::Bep44Decode(format!(
                "missing or non-bytes field '{}'",
                String::from_utf8_lossy(key)
            ))
        })?;
    raw.try_into().map_err(|_| {
        ManifestError::Bep44Decode(format!(
            "field '{}' must be 32 bytes, got {}",
            String::from_utf8_lossy(key),
            raw.len()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DeltaPointer, RootManifestPayload, MANIFEST_SCHEMA_VERSION};

    #[test]
    fn bep44_signing_buffer_matches_official_bep44_test_vector() {
        // Official BEP 44 specification Test Vector 1 (no salt):
        // v = "Hello World!" (12:Hello World!), seq = 1
        // Expected signing buffer: "3:seqi1e1:v12:Hello World!"
        let buf = bep44_signing_buffer("", 1, b"12:Hello World!").unwrap();
        assert_eq!(buf, b"3:seqi1e1:v12:Hello World!");

        // Official BEP 44 specification Test Vector 2 (with salt "foobar"):
        // Expected signing buffer: "4:salt6:foobar3:seqi1e1:v12:Hello World!"
        let buf_salted = bep44_signing_buffer("foobar", 1, b"12:Hello World!").unwrap();
        assert_eq!(buf_salted, b"4:salt6:foobar3:seqi1e1:v12:Hello World!");
    }

    #[test]
    fn compact_dht_pointer_roundtrips_under_1000_bytes_and_rejects_oversize() {
        let kp = CuratorKeypair::generate().unwrap();
        let payload = RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey: kp.ed25519_uri(),
            curator_name: "Test Curator".into(),
            sequence: 9,
            timestamp: 1_797_724_800,
            base_index_bt2: format!("btmh:1220{}", "11".repeat(32)),
            base_manifest_sha256: "22".repeat(32),
            delta_segments: vec![
                DeltaPointer {
                    shard_id: "d1".into(),
                    bt2_infohash: format!("btmh:1220{}", "33".repeat(32)),
                    manifest_sha256: "44".repeat(32),
                    published_at: 1_797_724_801,
                    description: None,
                },
                DeltaPointer {
                    shard_id: "d2".into(),
                    bt2_infohash: format!("btmh:1220{}", "55".repeat(32)),
                    manifest_sha256: "66".repeat(32),
                    published_at: 1_797_724_802,
                    description: None,
                },
            ],
            offline_sqlite_bt2: Some(format!("btmh:1220{}", "77".repeat(32))),
            bootstrap_relays: vec!["onion:abcdef1234567890.onion/manifest.json".into()],
            key_rotation: None,
            recommended_curators: vec![],
            codec_artifacts: vec![],
        };
        let signed = SignedRootManifest::sign_new(payload, &kp).unwrap();
        let ptr = CompactDhtPointer::from_manifest(&signed, None).unwrap();
        let encoded = ptr.to_canonical_bencode().unwrap();
        assert!(
            encoded.len() <= BEP44_MAX_VALUE_BYTES,
            "pointer must be <= 1000 bytes, got {}",
            encoded.len()
        );
        assert!(encoded.len() < 350, "expected compact <350B, got {}", encoded.len());

        let record = SignedBep44Record::sign(&kp, BEP44_DEFAULT_SALT, &ptr).unwrap();
        let verified = record
            .verify(Some(&kp.public_key_bytes()), Some(9))
            .unwrap();
        assert_eq!(verified, ptr);
        assert!(verified.matches_manifest(&signed).unwrap());

        // Oversize pointer (>1000 bytes) must be rejected cleanly
        let mut huge = ptr.clone();
        huge.mirror_hint = Some("x".repeat(1000));
        assert!(matches!(
            huge.to_canonical_bencode(),
            Err(ManifestError::Bep44PayloadTooLarge { .. })
        ));
    }
}
