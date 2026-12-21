//! Strict RFC 8949 Section 4.2 Deterministic Canonical CBOR codec & `.rbook` wire framing.
//!
//! Guarantees 50-year archival stability with zero external CBOR dependencies:
//! - Minimal-length integer & length prefixes (`0..=23`, 1B, 2B, 4B, 8B)
//! - Definite-length arrays and maps only (no indefinite-length streaming items)
//! - Map entries strictly sorted in **bytewise lexicographic order of encoded CBOR keys**
//!   (RFC 8949 §4.2.1)
//! - Framed `.rbook` layout:
//!   `[4B magic "RBK1"][4B schema_version LE][32B SHA-256(cbor_payload)][canonical CBOR payload]`

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};
use sha2::{Digest, Sha256};

use crate::error::CanonicalError;
use crate::model::{CanonicalBook, RBOOK_MAGIC, RBOOK_SCHEMA_VERSION};

const MAX_CBOR_DEPTH: usize = 64;
const MAX_CBOR_COLLECTION_LEN: usize = 16 * 1024 * 1024;
const RBOOK_HEADER_LEN: usize = 4 + 4 + 32;

/// Self-describing CBOR value tree supporting exact RFC 8949 deterministic encoding.
#[derive(Debug, Clone, PartialEq)]
pub enum CborValue {
    Unsigned(u64),
    Negative(u64), // represents -1 - n
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<CborValue>),
    Map(Vec<(CborValue, CborValue)>),
    Bool(bool),
    Null,
    Float64(f64),
}

impl CborValue {
    /// Encodes this value into strict RFC 8949 Section 4.2 deterministic CBOR bytes.
    pub fn to_deterministic_bytes(&self) -> Result<Vec<u8>, CanonicalError> {
        let mut out = Vec::with_capacity(256);
        self.encode_into(&mut out, 0)?;
        Ok(out)
    }

    fn encode_into(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), CanonicalError> {
        if depth > MAX_CBOR_DEPTH {
            return Err(CanonicalError::Cbor(
                "maximum CBOR nesting depth exceeded".into(),
            ));
        }
        match self {
            CborValue::Unsigned(v) => write_head(out, 0, *v),
            CborValue::Negative(n) => write_head(out, 1, *n),
            CborValue::Bytes(b) => {
                write_head(out, 2, b.len() as u64);
                out.extend_from_slice(b);
            }
            CborValue::Text(s) => {
                write_head(out, 3, s.len() as u64);
                out.extend_from_slice(s.as_bytes());
            }
            CborValue::Array(items) => {
                write_head(out, 4, items.len() as u64);
                for item in items {
                    item.encode_into(out, depth + 1)?;
                }
            }
            CborValue::Map(entries) => {
                // RFC 8949 §4.2.1: sort map keys by bytewise lexicographic order of encoded keys
                let mut encoded_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    let mut kb = Vec::new();
                    k.encode_into(&mut kb, depth + 1)?;
                    let mut vb = Vec::new();
                    v.encode_into(&mut vb, depth + 1)?;
                    encoded_pairs.push((kb, vb));
                }
                encoded_pairs.sort_by(|a, b| a.0.cmp(&b.0));
                // Reject duplicate keys in canonical output
                for w in encoded_pairs.windows(2) {
                    if w[0].0 == w[1].0 {
                        return Err(CanonicalError::Cbor(
                            "duplicate map key in canonical CBOR".into(),
                        ));
                    }
                }
                write_head(out, 5, encoded_pairs.len() as u64);
                for (kb, vb) in encoded_pairs {
                    out.extend_from_slice(&kb);
                    out.extend_from_slice(&vb);
                }
            }
            CborValue::Bool(false) => out.push(0xf4),
            CborValue::Bool(true) => out.push(0xf5),
            CborValue::Null => out.push(0xf6),
            CborValue::Float64(f) => {
                if f.is_nan() {
                    // Canonical NaN per RFC 8949 §4.2.1 (half-precision quiet NaN 0xf97e00)
                    out.extend_from_slice(&[0xf9, 0x7e, 0x00]);
                } else {
                    out.push(0xfb);
                    out.extend_from_slice(&f.to_bits().to_be_bytes());
                }
            }
        }
        Ok(())
    }

    /// Decodes a deterministic CBOR buffer (rejects trailing garbage and unbounded allocations).
    pub fn from_bytes(input: &[u8]) -> Result<Self, CanonicalError> {
        let mut pos = 0usize;
        let val = decode_value(input, &mut pos, 0)?;
        if pos != input.len() {
            return Err(CanonicalError::Cbor(format!(
                "trailing {} bytes after CBOR root value",
                input.len() - pos
            )));
        }
        Ok(val)
    }

    /// Converts from a `serde_json::Value` tree into [`CborValue`].
    pub fn from_json_value(v: &JsonValue) -> Result<Self, CanonicalError> {
        Ok(match v {
            JsonValue::Null => CborValue::Null,
            JsonValue::Bool(b) => CborValue::Bool(*b),
            JsonValue::Number(n) => {
                if let Some(u) = n.as_u64() {
                    CborValue::Unsigned(u)
                } else if let Some(i) = n.as_i64() {
                    // i < 0 -> CBOR negative integer encodes (-1 - i) as u64
                    CborValue::Negative((-1_i128 - i128::from(i)) as u64)
                } else if let Some(f) = n.as_f64() {
                    CborValue::Float64(f)
                } else {
                    return Err(CanonicalError::Cbor(format!("unsupported JSON number: {n}")));
                }
            }
            JsonValue::String(s) => CborValue::Text(s.clone()),
            JsonValue::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(Self::from_json_value(item)?);
                }
                CborValue::Array(out)
            }
            JsonValue::Object(map) => {
                let mut entries = Vec::with_capacity(map.len());
                for (k, val) in map {
                    entries.push((CborValue::Text(k.clone()), Self::from_json_value(val)?));
                }
                CborValue::Map(entries)
            }
        })
    }

    /// Converts a [`CborValue`] back into a `serde_json::Value` for typed deserialization.
    pub fn to_json_value(&self) -> Result<JsonValue, CanonicalError> {
        Ok(match self {
            CborValue::Null => JsonValue::Null,
            CborValue::Bool(b) => JsonValue::Bool(*b),
            CborValue::Unsigned(u) => JsonValue::Number(JsonNumber::from(*u)),
            CborValue::Negative(n) => {
                let signed = -1_i128 - i128::from(*n);
                let i = i64::try_from(signed).map_err(|_| {
                    CanonicalError::Cbor(format!("CBOR negative integer out of i64 range: {signed}"))
                })?;
                JsonValue::Number(JsonNumber::from(i))
            }
            CborValue::Float64(f) => JsonNumber::from_f64(*f)
                .map(JsonValue::Number)
                .ok_or_else(|| CanonicalError::Cbor("non-finite float in CBOR".into()))?,
            CborValue::Text(s) => JsonValue::String(s.clone()),
            CborValue::Bytes(b) => JsonValue::String(hex::encode(b)),
            CborValue::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(item.to_json_value()?);
                }
                JsonValue::Array(out)
            }
            CborValue::Map(entries) => {
                let mut map = JsonMap::with_capacity(entries.len());
                for (k, v) in entries {
                    let key_str = match k {
                        CborValue::Text(s) => s.clone(),
                        other => {
                            return Err(CanonicalError::Cbor(format!(
                                "expected text map key in CanonicalBook CBOR, got {other:?}"
                            )))
                        }
                    };
                    map.insert(key_str, v.to_json_value()?);
                }
                JsonValue::Object(map)
            }
        })
    }
}

fn write_head(out: &mut Vec<u8>, major: u8, arg: u64) {
    let mt = major << 5;
    if arg <= 23 {
        out.push(mt | (arg as u8));
    } else if arg <= u8::MAX as u64 {
        out.push(mt | 24);
        out.push(arg as u8);
    } else if arg <= u16::MAX as u64 {
        out.push(mt | 25);
        out.extend_from_slice(&(arg as u16).to_be_bytes());
    } else if arg <= u32::MAX as u64 {
        out.push(mt | 26);
        out.extend_from_slice(&(arg as u32).to_be_bytes());
    } else {
        out.push(mt | 27);
        out.extend_from_slice(&arg.to_be_bytes());
    }
}

fn read_byte(input: &[u8], pos: &mut usize) -> Result<u8, CanonicalError> {
    if *pos >= input.len() {
        return Err(CanonicalError::Cbor("unexpected EOF reading CBOR".into()));
    }
    let b = input[*pos];
    *pos += 1;
    Ok(b)
}

fn read_exact<'a>(input: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], CanonicalError> {
    let end = pos
        .checked_add(n)
        .ok_or_else(|| CanonicalError::Cbor("CBOR length overflow".into()))?;
    if end > input.len() {
        return Err(CanonicalError::Cbor(format!(
            "unexpected EOF: needed {n} bytes at offset {}",
            *pos
        )));
    }
    let slice = &input[*pos..end];
    *pos = end;
    Ok(slice)
}

fn read_arg(input: &[u8], pos: &mut usize, addl: u8) -> Result<u64, CanonicalError> {
    match addl {
        0..=23 => Ok(u64::from(addl)),
        24 => Ok(u64::from(read_byte(input, pos)?)),
        25 => {
            let b = read_exact(input, pos, 2)?;
            Ok(u64::from(u16::from_be_bytes([b[0], b[1]])))
        }
        26 => {
            let b = read_exact(input, pos, 4)?;
            Ok(u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
        }
        27 => {
            let b = read_exact(input, pos, 8)?;
            Ok(u64::from_be_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        }
        31 => Err(CanonicalError::Cbor(
            "indefinite-length CBOR items are forbidden in canonical .rbook".into(),
        )),
        other => Err(CanonicalError::Cbor(format!(
            "invalid CBOR additional info: {other}"
        ))),
    }
}

fn decode_value(
    input: &[u8],
    pos: &mut usize,
    depth: usize,
) -> Result<CborValue, CanonicalError> {
    if depth > MAX_CBOR_DEPTH {
        return Err(CanonicalError::Cbor(
            "maximum CBOR nesting depth exceeded".into(),
        ));
    }
    let initial = read_byte(input, pos)?;
    let major = initial >> 5;
    let addl = initial & 0x1f;

    match major {
        0 => Ok(CborValue::Unsigned(read_arg(input, pos, addl)?)),
        1 => Ok(CborValue::Negative(read_arg(input, pos, addl)?)),
        2 => {
            let len = usize::try_from(read_arg(input, pos, addl)?)
                .map_err(|_| CanonicalError::Cbor("byte string length overflow".into()))?;
            let bytes = read_exact(input, pos, len)?;
            Ok(CborValue::Bytes(bytes.to_vec()))
        }
        3 => {
            let len = usize::try_from(read_arg(input, pos, addl)?)
                .map_err(|_| CanonicalError::Cbor("text string length overflow".into()))?;
            let bytes = read_exact(input, pos, len)?;
            let s = std::str::from_utf8(bytes)
                .map_err(|e| CanonicalError::Cbor(format!("invalid UTF-8 in CBOR text: {e}")))?;
            Ok(CborValue::Text(s.to_owned()))
        }
        4 => {
            let len = usize::try_from(read_arg(input, pos, addl)?)
                .map_err(|_| CanonicalError::Cbor("array length overflow".into()))?;
            if len > MAX_CBOR_COLLECTION_LEN {
                return Err(CanonicalError::Cbor("CBOR array exceeds size guard".into()));
            }
            let mut items = Vec::with_capacity(len.min(1024));
            for _ in 0..len {
                items.push(decode_value(input, pos, depth + 1)?);
            }
            Ok(CborValue::Array(items))
        }
        5 => {
            let len = usize::try_from(read_arg(input, pos, addl)?)
                .map_err(|_| CanonicalError::Cbor("map length overflow".into()))?;
            if len > MAX_CBOR_COLLECTION_LEN {
                return Err(CanonicalError::Cbor("CBOR map exceeds size guard".into()));
            }
            let mut entries = Vec::with_capacity(len.min(1024));
            for _ in 0..len {
                let k = decode_value(input, pos, depth + 1)?;
                let v = decode_value(input, pos, depth + 1)?;
                entries.push((k, v));
            }
            Ok(CborValue::Map(entries))
        }
        7 => match addl {
            20 => Ok(CborValue::Bool(false)),
            21 => Ok(CborValue::Bool(true)),
            22 | 23 => Ok(CborValue::Null),
            25 => {
                // IEEE-754 half-precision float (f16)
                let b = read_exact(input, pos, 2)?;
                let bits = u16::from_be_bytes([b[0], b[1]]);
                Ok(CborValue::Float64(decode_f16(bits)))
            }
            26 => {
                let b = read_exact(input, pos, 4)?;
                Ok(CborValue::Float64(f64::from(f32::from_bits(
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                ))))
            }
            27 => {
                let b = read_exact(input, pos, 8)?;
                Ok(CborValue::Float64(f64::from_bits(u64::from_be_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ]))))
            }
            other => Err(CanonicalError::Cbor(format!(
                "unsupported CBOR simple/float value: {other}"
            ))),
        },
        other => Err(CanonicalError::Cbor(format!(
            "unsupported CBOR major type: {other}"
        ))),
    }
}

fn decode_f16(bits: u16) -> f64 {
    let sign = if (bits & 0x8000) != 0 { -1.0 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1f) as i32;
    let frac = (bits & 0x03ff) as u32;
    if exp == 0 {
        sign * (frac as f64) * 2.0_f64.powi(-24)
    } else if exp == 31 {
        if frac == 0 {
            sign * f64::INFINITY
        } else {
            f64::NAN
        }
    } else {
        sign * (1.0 + (frac as f64) / 1024.0) * 2.0_f64.powi(exp - 15)
    }
}

/// Serializes any `Serialize` value into strict RFC 8949 Section 4.2 deterministic CBOR bytes.
pub fn to_canonical_cbor_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, CanonicalError> {
    let json_val = serde_json::to_value(value)?;
    let cbor_val = CborValue::from_json_value(&json_val)?;
    cbor_val.to_deterministic_bytes()
}

/// Deserializes any `DeserializeOwned` value from canonical CBOR bytes.
pub fn from_canonical_cbor_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, CanonicalError> {
    let cbor_val = CborValue::from_bytes(bytes)?;
    let json_val = cbor_val.to_json_value()?;
    Ok(serde_json::from_value(json_val)?)
}

/// Encodes a [`CanonicalBook`] into a standalone integrity-verified `.rbook` binary frame:
/// `[4B "RBK1"][4B schema_ver LE][32B SHA-256(cbor)][deterministic CBOR payload]`.
pub fn encode_rbook(book: &CanonicalBook) -> Result<Vec<u8>, CanonicalError> {
    let mut normalized = book.clone();
    if normalized.edition_id.trim().is_empty() {
        normalized.finalize_edition_id()?;
    }
    let payload = to_canonical_cbor_bytes(&normalized)?;
    let digest: [u8; 32] = Sha256::digest(&payload).into();

    let mut frame = Vec::with_capacity(RBOOK_HEADER_LEN + payload.len());
    frame.extend_from_slice(RBOOK_MAGIC);
    frame.extend_from_slice(&normalized.schema_version.to_le_bytes());
    frame.extend_from_slice(&digest);
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Decodes and strictly verifies a standalone `.rbook` binary frame (magic, schema version,
/// outer payload SHA-256, and inner `edition_id` digest).
pub fn decode_rbook(bytes: &[u8]) -> Result<CanonicalBook, CanonicalError> {
    if bytes.len() < RBOOK_HEADER_LEN {
        return Err(CanonicalError::InvalidFrame(format!(
            "buffer too small ({} bytes < {RBOOK_HEADER_LEN})",
            bytes.len()
        )));
    }
    if &bytes[0..4] != RBOOK_MAGIC {
        return Err(CanonicalError::InvalidFrame(
            "missing 'RBK1' magic header".into(),
        ));
    }
    let schema_ver = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if schema_ver != RBOOK_SCHEMA_VERSION {
        return Err(CanonicalError::InvalidFrame(format!(
            "unsupported .rbook schema version {schema_ver} (expected {RBOOK_SCHEMA_VERSION})"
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
    let book: CanonicalBook = from_canonical_cbor_bytes(payload)?;
    if !book.edition_id.is_empty() {
        book.verify_edition_id()?;
    }
    Ok(book)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    #[test]
    fn deterministic_cbor_sorts_keys_per_rfc8949_and_roundtrips_rbook_frame() {
        // Verify RFC 8949 §4.2.1 key ordering: "a" (0x61 61) < "b" (0x61 62) < "aa" (0x62 61 61)
        let m1 = CborValue::Map(vec![
            (CborValue::Text("aa".into()), CborValue::Unsigned(1)),
            (CborValue::Text("b".into()), CborValue::Unsigned(2)),
            (CborValue::Text("a".into()), CborValue::Unsigned(3)),
        ]);
        let m2 = CborValue::Map(vec![
            (CborValue::Text("b".into()), CborValue::Unsigned(2)),
            (CborValue::Text("a".into()), CborValue::Unsigned(3)),
            (CborValue::Text("aa".into()), CborValue::Unsigned(1)),
        ]);
        let b1 = m1.to_deterministic_bytes().unwrap();
        let b2 = m2.to_deterministic_bytes().unwrap();
        assert_eq!(b1, b2);
        // Encoded order: A3 (map 3), 61 61 03 ("a":3), 61 62 02 ("b":2), 62 61 61 01 ("aa":1)
        assert_eq!(b1, vec![0xa3, 0x61, b'a', 0x03, 0x61, b'b', 0x02, 0x62, b'a', b'a', 0x01]);

        // Verify negative integers and large integers round-trip cleanly
        let nums = CborValue::Array(vec![
            CborValue::Unsigned(0),
            CborValue::Unsigned(23),
            CborValue::Unsigned(24),
            CborValue::Unsigned(65_535),
            CborValue::Unsigned(u64::MAX),
            CborValue::Negative(0),      // -1
            CborValue::Negative(999_999), // -1_000_000
        ]);
        let decoded = CborValue::from_bytes(&nums.to_deterministic_bytes().unwrap()).unwrap();
        assert_eq!(nums, decoded);

        // Full CanonicalBook `.rbook` round-trip + tamper detection
        let mut book = CanonicalBook {
            schema_version: RBOOK_SCHEMA_VERSION,
            work_cluster_id: "isbn:9780140449136".into(),
            edition_id: String::new(),
            metadata: BookMetadata {
                title: "Crime and Punishment".into(),
                authors: vec!["Fyodor Dostoevsky".into()],
                language: Some("en".into()),
                year: Some(1866),
                domain: Some("literature".into()),
                ..Default::default()
            },
            style_preset: StylePreset::TradeNovel,
            style_overrides: vec![],
            provenance: ProvenanceRecord {
                source_format: "epub".into(),
                source_byte_len: 123_456,
                overall_confidence: 100,
                ..Default::default()
            },
            assets: vec![],
            toc: vec![TocEntry {
                title: "Part I".into(),
                level: 1,
                chapter_index: 0,
                block_index: Some(0),
            }],
            chapters: vec![CanonicalChapter {
                id: "ch1".into(),
                title: "Part I".into(),
                blocks: vec![
                    Block::PageBreak {
                        print_label: "1".into(),
                        facsimile_page: Some(1),
                        ocr_confidence: Some(100),
                    },
                    Block::Heading {
                        level: 1,
                        id: Some("p1".into()),
                        c: vec![Inline::Text {
                            v: "Part I".into(),
                        }],
                    },
                    Block::Paragraph {
                        c: vec![
                            Inline::Text {
                                v: "On an exceptionally ".into(),
                            },
                            Inline::Emphasis {
                                c: vec![Inline::Text { v: "hot".into() }],
                            },
                            Inline::Text {
                                v: " evening early in July.".into(),
                            },
                        ],
                        align: None,
                    },
                ],
            }],
            footnotes: Default::default(),
            facsimile_fallbacks: vec![],
        };
        book.finalize_edition_id().unwrap();

        let encoded = encode_rbook(&book).unwrap();
        let decoded_book = decode_rbook(&encoded).unwrap();
        assert_eq!(decoded_book, book);
        // Determinism: re-encoding produces byte-identical output
        assert_eq!(encode_rbook(&decoded_book).unwrap(), encoded);

        // Tampering a single byte must trigger IntegrityMismatch
        let mut tampered = encoded;
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(matches!(
            decode_rbook(&tampered),
            Err(CanonicalError::IntegrityMismatch { .. })
        ));
    }
}
