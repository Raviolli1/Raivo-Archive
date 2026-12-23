//! Strict RFC 8949 Section 4.2 Deterministic Canonical CBOR codec & `.rbook` wire framing.
//!
//! Guarantees 50-year archival stability with zero external CBOR dependencies:
//! - Minimal-length integer & length prefixes (`0..=23`, 1B, 2B, 4B, 8B) enforced on both encode
//!   and decode
//! - Definite-length arrays and maps only (no indefinite-length streaming items)
//! - Map entries strictly sorted in **bytewise lexicographic order of encoded CBOR keys**
//!   (RFC 8949 §4.2.1), rejecting both unsorted and duplicate keys on decode
//! - Compact direct streaming codec for [`CanonicalBook`], [`EditionDelta`], [`Block`], and
//!   [`Inline`] with zero `serde_json::Value` or `CborValue` intermediate heap bounces:
//!   - Integer-keyed struct maps written directly in strictly ascending order
//!   - Plain unaligned single-text paragraphs encoded as `[0, text]` (2 overhead bytes)
//!   - Plain [`Inline::Text`] runs encoded directly as bare CBOR text strings
//!   - 64-hex SHA-256 digests encoded as 32-byte CBOR byte strings (`major 2`) and 32-hex MD5
//!     digests as 16-byte CBOR byte strings
//! - Framed `.rbook` layout:
//!   `[4B magic "RBK1"][4B schema_version LE][32B SHA-256(cbor_payload)][canonical CBOR payload]`

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};
use sha2::{Digest, Sha256};

use crate::diff::{BlockDeltaOp, ChapterDeltaOp, EditionDelta};
use crate::error::CanonicalError;
use crate::model::{
    AssetKind, AssetRef, Block, BookMetadata, CanonicalBook, CanonicalChapter, FacsimilePageRef,
    Inline, MathSyntax, ProvenanceRecord, StyleOverride, StylePreset, TextAlign, TocEntry,
    RBOOK_MAGIC, RBOOK_SCHEMA_VERSION,
};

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
            CborValue::Text(s) => write_text(out, s),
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

    /// Decodes a deterministic CBOR buffer (rejects trailing garbage, non-minimal ints,
    /// unsorted/duplicate map keys, and unbounded allocations).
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

#[inline]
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

#[inline]
fn write_u64(out: &mut Vec<u8>, v: u64) {
    write_head(out, 0, v);
}

#[inline]
fn write_i64(out: &mut Vec<u8>, v: i64) {
    if v >= 0 {
        write_head(out, 0, v as u64);
    } else {
        write_head(out, 1, (-1_i128 - i128::from(v)) as u64);
    }
}

#[inline]
fn write_bool(out: &mut Vec<u8>, b: bool) {
    out.push(if b { 0xf5 } else { 0xf4 });
}

#[inline]
fn write_null(out: &mut Vec<u8>) {
    out.push(0xf6);
}

#[inline]
fn write_text(out: &mut Vec<u8>, s: &str) {
    write_head(out, 3, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

#[inline]
fn write_bytes(out: &mut Vec<u8>, b: &[u8]) {
    write_head(out, 2, b.len() as u64);
    out.extend_from_slice(b);
}

fn hex_nibble_lower(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn decode_exact_lower_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let raw = s.as_bytes();
    if raw.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, dst) in out.iter_mut().enumerate() {
        let hi = hex_nibble_lower(raw[i * 2])?;
        let lo = hex_nibble_lower(raw[i * 2 + 1])?;
        *dst = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn write_hex_bstr<const N: usize>(out: &mut Vec<u8>, s: &str) {
    if let Some(raw) = decode_exact_lower_hex::<N>(s) {
        write_bytes(out, &raw);
    } else {
        write_text(out, s);
    }
}

#[inline]
fn read_byte(input: &[u8], pos: &mut usize) -> Result<u8, CanonicalError> {
    if *pos >= input.len() {
        return Err(CanonicalError::Cbor("unexpected EOF reading CBOR".into()));
    }
    let b = input[*pos];
    *pos += 1;
    Ok(b)
}

#[inline]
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

/// Strictly decodes a CBOR argument value, enforcing RFC 8949 §4.2.1 minimal-length encoding
/// and forbidding indefinite-length/reserved additional info values.
fn read_arg(input: &[u8], pos: &mut usize, addl: u8) -> Result<u64, CanonicalError> {
    match addl {
        0..=23 => Ok(u64::from(addl)),
        24 => {
            let v = u64::from(read_byte(input, pos)?);
            if v < 24 {
                return Err(CanonicalError::Cbor(format!(
                    "non-minimal CBOR 1-byte integer encoding for {v}"
                )));
            }
            Ok(v)
        }
        25 => {
            let b = read_exact(input, pos, 2)?;
            let v = u64::from(u16::from_be_bytes([b[0], b[1]]));
            if v <= u64::from(u8::MAX) {
                return Err(CanonicalError::Cbor(format!(
                    "non-minimal CBOR 2-byte integer encoding for {v}"
                )));
            }
            Ok(v)
        }
        26 => {
            let b = read_exact(input, pos, 4)?;
            let v = u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            if v <= u64::from(u16::MAX) {
                return Err(CanonicalError::Cbor(format!(
                    "non-minimal CBOR 4-byte integer encoding for {v}"
                )));
            }
            Ok(v)
        }
        27 => {
            let b = read_exact(input, pos, 8)?;
            let v = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            if v <= u64::from(u32::MAX) {
                return Err(CanonicalError::Cbor(format!(
                    "non-minimal CBOR 8-byte integer encoding for {v}"
                )));
            }
            Ok(v)
        }
        31 => Err(CanonicalError::Cbor(
            "indefinite-length CBOR items are forbidden in canonical .rbook".into(),
        )),
        other => Err(CanonicalError::Cbor(format!(
            "invalid CBOR additional info: {other}"
        ))),
    }
}

#[inline]
fn check_collection_len(input: &[u8], pos: usize, len: usize, label: &str) -> Result<(), CanonicalError> {
    if len > MAX_CBOR_COLLECTION_LEN {
        return Err(CanonicalError::Cbor(format!("CBOR {label} exceeds size guard")));
    }
    let remaining = input.len().saturating_sub(pos);
    if len > remaining {
        return Err(CanonicalError::Cbor(format!(
            "CBOR {label} length {len} exceeds remaining {remaining} bytes"
        )));
    }
    Ok(())
}

#[inline]
fn read_head(input: &[u8], pos: &mut usize) -> Result<(u8, u64), CanonicalError> {
    let initial = read_byte(input, pos)?;
    let major = initial >> 5;
    let addl = initial & 0x1f;
    if major == 7 {
        return Ok((7, u64::from(addl)));
    }
    Ok((major, read_arg(input, pos, addl)?))
}

#[inline]
fn peek_byte(input: &[u8], pos: usize) -> Result<u8, CanonicalError> {
    if pos >= input.len() {
        return Err(CanonicalError::Cbor("unexpected EOF reading CBOR".into()));
    }
    Ok(input[pos])
}

#[inline]
fn read_u64(input: &[u8], pos: &mut usize) -> Result<u64, CanonicalError> {
    let (major, arg) = read_head(input, pos)?;
    if major != 0 {
        return Err(CanonicalError::Cbor(format!(
            "expected CBOR unsigned int (major 0), got major {major}"
        )));
    }
    Ok(arg)
}

#[inline]
fn read_u32(input: &[u8], pos: &mut usize) -> Result<u32, CanonicalError> {
    u32::try_from(read_u64(input, pos)?)
        .map_err(|_| CanonicalError::Cbor("CBOR integer overflows u32".into()))
}

#[inline]
fn read_u8(input: &[u8], pos: &mut usize) -> Result<u8, CanonicalError> {
    u8::try_from(read_u64(input, pos)?)
        .map_err(|_| CanonicalError::Cbor("CBOR integer overflows u8".into()))
}

#[inline]
fn read_i64(input: &[u8], pos: &mut usize) -> Result<i64, CanonicalError> {
    let (major, arg) = read_head(input, pos)?;
    match major {
        0 => i64::try_from(arg)
            .map_err(|_| CanonicalError::Cbor("CBOR positive integer overflows i64".into())),
        1 => {
            let signed = -1_i128 - i128::from(arg);
            i64::try_from(signed)
                .map_err(|_| CanonicalError::Cbor("CBOR negative integer overflows i64".into()))
        }
        _ => Err(CanonicalError::Cbor(format!(
            "expected CBOR integer (major 0/1), got major {major}"
        ))),
    }
}

#[inline]
fn read_bool(input: &[u8], pos: &mut usize) -> Result<bool, CanonicalError> {
    match read_byte(input, pos)? {
        0xf4 => Ok(false),
        0xf5 => Ok(true),
        other => Err(CanonicalError::Cbor(format!(
            "expected CBOR bool (0xf4/0xf5), got 0x{other:02x}"
        ))),
    }
}

#[inline]
fn read_text(input: &[u8], pos: &mut usize) -> Result<String, CanonicalError> {
    let (major, arg) = read_head(input, pos)?;
    if major != 3 {
        return Err(CanonicalError::Cbor(format!(
            "expected CBOR text string (major 3), got major {major}"
        )));
    }
    let len = usize::try_from(arg)
        .map_err(|_| CanonicalError::Cbor("text string length overflow".into()))?;
    let bytes = read_exact(input, pos, len)?;
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|e| CanonicalError::Cbor(format!("invalid UTF-8 in CBOR text: {e}")))
}

fn read_hex_bstr<const N: usize>(input: &[u8], pos: &mut usize) -> Result<String, CanonicalError> {
    let (major, arg) = read_head(input, pos)?;
    match major {
        2 => {
            let len = usize::try_from(arg)
                .map_err(|_| CanonicalError::Cbor("byte string length overflow".into()))?;
            if len != N {
                return Err(CanonicalError::Cbor(format!(
                    "expected {N}-byte digest byte string, got {len} bytes"
                )));
            }
            let bytes = read_exact(input, pos, len)?;
            Ok(hex::encode(bytes))
        }
        3 => {
            let len = usize::try_from(arg)
                .map_err(|_| CanonicalError::Cbor("text string length overflow".into()))?;
            let bytes = read_exact(input, pos, len)?;
            let s = std::str::from_utf8(bytes)
                .map_err(|e| CanonicalError::Cbor(format!("invalid UTF-8 in CBOR text: {e}")))?;
            if decode_exact_lower_hex::<N>(s).is_some() {
                return Err(CanonicalError::Cbor(format!(
                    "non-canonical {}-hex text string for digest (expected {N}-byte bstr)",
                    N * 2
                )));
            }
            Ok(s.to_owned())
        }
        other => Err(CanonicalError::Cbor(format!(
            "expected CBOR byte/text digest (major 2/3), got major {other}"
        ))),
    }
}

#[inline]
fn read_array_len(input: &[u8], pos: &mut usize) -> Result<usize, CanonicalError> {
    let (major, arg) = read_head(input, pos)?;
    if major != 4 {
        return Err(CanonicalError::Cbor(format!(
            "expected CBOR array (major 4), got major {major}"
        )));
    }
    let len = usize::try_from(arg)
        .map_err(|_| CanonicalError::Cbor("array length overflow".into()))?;
    check_collection_len(input, *pos, len, "array")?;
    Ok(len)
}

#[inline]
fn read_map_len(input: &[u8], pos: &mut usize) -> Result<usize, CanonicalError> {
    let (major, arg) = read_head(input, pos)?;
    if major != 5 {
        return Err(CanonicalError::Cbor(format!(
            "expected CBOR map (major 5), got major {major}"
        )));
    }
    let len = usize::try_from(arg)
        .map_err(|_| CanonicalError::Cbor("map length overflow".into()))?;
    check_collection_len(input, *pos, len, "map")?;
    Ok(len)
}

fn read_string_vec(input: &[u8], pos: &mut usize) -> Result<Vec<String>, CanonicalError> {
    let len = read_array_len(input, pos)?;
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        out.push(read_text(input, pos)?);
    }
    Ok(out)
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
            check_collection_len(input, *pos, len, "array")?;
            let mut items = Vec::with_capacity(len.min(1024));
            for _ in 0..len {
                items.push(decode_value(input, pos, depth + 1)?);
            }
            Ok(CborValue::Array(items))
        }
        5 => {
            let len = usize::try_from(read_arg(input, pos, addl)?)
                .map_err(|_| CanonicalError::Cbor("map length overflow".into()))?;
            check_collection_len(input, *pos, len, "map")?;
            let mut entries = Vec::with_capacity(len.min(1024));
            let mut prev_key_raw: Option<&[u8]> = None;
            for _ in 0..len {
                let key_start = *pos;
                let k = decode_value(input, pos, depth + 1)?;
                let key_raw = &input[key_start..*pos];
                if let Some(prev) = prev_key_raw {
                    if prev >= key_raw {
                        return Err(CanonicalError::Cbor(
                            if prev == key_raw {
                                "duplicate map key in deterministic CBOR"
                            } else {
                                "unsorted map keys in deterministic CBOR (RFC 8949 §4.2.1)"
                            }
                            .into(),
                        ));
                    }
                }
                prev_key_raw = Some(key_raw);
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

// ---------------------------------------------------------------------------
// Direct compact streaming CBOR codec for CanonicalBook / EditionDelta
// ---------------------------------------------------------------------------

#[inline]
fn style_preset_to_u8(p: StylePreset) -> u8 {
    match p {
        StylePreset::TradeNovel => 0,
        StylePreset::AcademicSingleCol => 1,
        StylePreset::AcademicTwoCol => 2,
        StylePreset::Textbook => 3,
        StylePreset::ReferenceManual => 4,
        StylePreset::PoetryVerse => 5,
        StylePreset::DramaScript => 6,
        StylePreset::TechnicalCode => 7,
        StylePreset::PeriodicalArticle => 8,
        StylePreset::ChildrenIllustrated => 9,
        StylePreset::ClassicalCriticalEdition => 10,
        StylePreset::CompactPocket => 11,
    }
}

#[inline]
fn u8_to_style_preset(v: u8) -> Result<StylePreset, CanonicalError> {
    Ok(match v {
        0 => StylePreset::TradeNovel,
        1 => StylePreset::AcademicSingleCol,
        2 => StylePreset::AcademicTwoCol,
        3 => StylePreset::Textbook,
        4 => StylePreset::ReferenceManual,
        5 => StylePreset::PoetryVerse,
        6 => StylePreset::DramaScript,
        7 => StylePreset::TechnicalCode,
        8 => StylePreset::PeriodicalArticle,
        9 => StylePreset::ChildrenIllustrated,
        10 => StylePreset::ClassicalCriticalEdition,
        11 => StylePreset::CompactPocket,
        other => {
            return Err(CanonicalError::Cbor(format!(
                "invalid StylePreset tag {other}"
            )))
        }
    })
}

#[inline]
fn text_align_to_u8(a: TextAlign) -> u8 {
    match a {
        TextAlign::Start => 0,
        TextAlign::Center => 1,
        TextAlign::End => 2,
        TextAlign::Justify => 3,
    }
}

#[inline]
fn u8_to_text_align(v: u8) -> Result<TextAlign, CanonicalError> {
    Ok(match v {
        0 => TextAlign::Start,
        1 => TextAlign::Center,
        2 => TextAlign::End,
        3 => TextAlign::Justify,
        other => {
            return Err(CanonicalError::Cbor(format!(
                "invalid TextAlign tag {other}"
            )))
        }
    })
}

#[inline]
fn math_syntax_to_u8(s: MathSyntax) -> u8 {
    match s {
        MathSyntax::Latex => 0,
        MathSyntax::Typst => 1,
        MathSyntax::MathMl => 2,
    }
}

#[inline]
fn u8_to_math_syntax(v: u8) -> Result<MathSyntax, CanonicalError> {
    Ok(match v {
        0 => MathSyntax::Latex,
        1 => MathSyntax::Typst,
        2 => MathSyntax::MathMl,
        other => {
            return Err(CanonicalError::Cbor(format!(
                "invalid MathSyntax tag {other}"
            )))
        }
    })
}

#[inline]
fn asset_kind_to_u8(k: AssetKind) -> u8 {
    match k {
        AssetKind::CoverImage => 0,
        AssetKind::FigureImage => 1,
        AssetKind::VectorDiagram => 2,
        AssetKind::FontSubset => 3,
        AssetKind::AudioClip => 4,
        AssetKind::Other => 5,
    }
}

#[inline]
fn u8_to_asset_kind(v: u8) -> Result<AssetKind, CanonicalError> {
    Ok(match v {
        0 => AssetKind::CoverImage,
        1 => AssetKind::FigureImage,
        2 => AssetKind::VectorDiagram,
        3 => AssetKind::FontSubset,
        4 => AssetKind::AudioClip,
        5 => AssetKind::Other,
        other => {
            return Err(CanonicalError::Cbor(format!(
                "invalid AssetKind tag {other}"
            )))
        }
    })
}

fn check_depth(depth: usize) -> Result<(), CanonicalError> {
    if depth > MAX_CBOR_DEPTH {
        return Err(CanonicalError::Cbor(
            "maximum CBOR nesting depth exceeded".into(),
        ));
    }
    Ok(())
}

fn check_ascending_u64_key(prev: &mut Option<u64>, cur: u64, ctx: &str) -> Result<(), CanonicalError> {
    if let Some(p) = *prev {
        if cur <= p {
            return Err(CanonicalError::Cbor(if cur == p {
                format!("duplicate key {cur} in {ctx} CBOR map")
            } else {
                format!("unsorted key {cur} after {p} in {ctx} CBOR map")
            }));
        }
    }
    *prev = Some(cur);
    Ok(())
}

fn write_inline(out: &mut Vec<u8>, inline: &Inline, depth: usize) -> Result<(), CanonicalError> {
    check_depth(depth)?;
    match inline {
        Inline::Text { v } => write_text(out, v),
        Inline::SoftBreak => write_u64(out, 0),
        Inline::Emphasis { c } => {
            write_head(out, 4, 2);
            write_u64(out, 1);
            write_inlines(out, c, depth + 1)?;
        }
        Inline::Strong { c } => {
            write_head(out, 4, 2);
            write_u64(out, 2);
            write_inlines(out, c, depth + 1)?;
        }
        Inline::Code { v } => {
            write_head(out, 4, 2);
            write_u64(out, 3);
            write_text(out, v);
        }
        Inline::Superscript { c } => {
            write_head(out, 4, 2);
            write_u64(out, 4);
            write_inlines(out, c, depth + 1)?;
        }
        Inline::Subscript { c } => {
            write_head(out, 4, 2);
            write_u64(out, 5);
            write_inlines(out, c, depth + 1)?;
        }
        Inline::MathInline { syntax, source } => {
            write_head(out, 4, 3);
            write_u64(out, 6);
            write_u64(out, u64::from(math_syntax_to_u8(*syntax)));
            write_text(out, source);
        }
        Inline::FootnoteRef { id } => {
            write_head(out, 4, 2);
            write_u64(out, 7);
            write_text(out, id);
        }
        Inline::Link { href, c } => {
            write_head(out, 4, 3);
            write_u64(out, 8);
            write_text(out, href);
            write_inlines(out, c, depth + 1)?;
        }
        Inline::InlineImage { asset_sha256, alt } => {
            write_head(out, 4, 3);
            write_u64(out, 9);
            write_hex_bstr::<32>(out, asset_sha256);
            write_text(out, alt);
        }
    }
    Ok(())
}

fn read_inline(input: &[u8], pos: &mut usize, depth: usize) -> Result<Inline, CanonicalError> {
    check_depth(depth)?;
    let first = peek_byte(input, *pos)?;
    let major = first >> 5;
    match major {
        3 => Ok(Inline::Text {
            v: read_text(input, pos)?,
        }),
        0 => {
            let tag = read_u64(input, pos)?;
            if tag == 0 {
                Ok(Inline::SoftBreak)
            } else {
                Err(CanonicalError::Cbor(format!("invalid scalar Inline tag {tag}")))
            }
        }
        4 => {
            let len = read_array_len(input, pos)?;
            if len == 0 {
                return Err(CanonicalError::Cbor("empty Inline array".into()));
            }
            let tag = read_u64(input, pos)?;
            match tag {
                1 => {
                    expect_arity(len, 2, "Inline::Emphasis")?;
                    Ok(Inline::Emphasis {
                        c: read_inlines(input, pos, depth + 1)?,
                    })
                }
                2 => {
                    expect_arity(len, 2, "Inline::Strong")?;
                    Ok(Inline::Strong {
                        c: read_inlines(input, pos, depth + 1)?,
                    })
                }
                3 => {
                    expect_arity(len, 2, "Inline::Code")?;
                    Ok(Inline::Code {
                        v: read_text(input, pos)?,
                    })
                }
                4 => {
                    expect_arity(len, 2, "Inline::Superscript")?;
                    Ok(Inline::Superscript {
                        c: read_inlines(input, pos, depth + 1)?,
                    })
                }
                5 => {
                    expect_arity(len, 2, "Inline::Subscript")?;
                    Ok(Inline::Subscript {
                        c: read_inlines(input, pos, depth + 1)?,
                    })
                }
                6 => {
                    expect_arity(len, 3, "Inline::MathInline")?;
                    Ok(Inline::MathInline {
                        syntax: u8_to_math_syntax(read_u8(input, pos)?)?,
                        source: read_text(input, pos)?,
                    })
                }
                7 => {
                    expect_arity(len, 2, "Inline::FootnoteRef")?;
                    Ok(Inline::FootnoteRef {
                        id: read_text(input, pos)?,
                    })
                }
                8 => {
                    expect_arity(len, 3, "Inline::Link")?;
                    Ok(Inline::Link {
                        href: read_text(input, pos)?,
                        c: read_inlines(input, pos, depth + 1)?,
                    })
                }
                9 => {
                    expect_arity(len, 3, "Inline::InlineImage")?;
                    Ok(Inline::InlineImage {
                        asset_sha256: read_hex_bstr::<32>(input, pos)?,
                        alt: read_text(input, pos)?,
                    })
                }
                other => Err(CanonicalError::Cbor(format!("invalid Inline tag {other}"))),
            }
        }
        other => Err(CanonicalError::Cbor(format!(
            "unexpected CBOR major type {other} for Inline"
        ))),
    }
}

#[inline]
fn expect_arity(actual: usize, expected: usize, label: &str) -> Result<(), CanonicalError> {
    if actual != expected {
        return Err(CanonicalError::Cbor(format!(
            "{label} expected array len {expected}, got {actual}"
        )));
    }
    Ok(())
}

fn write_inlines(out: &mut Vec<u8>, items: &[Inline], depth: usize) -> Result<(), CanonicalError> {
    write_head(out, 4, items.len() as u64);
    for it in items {
        write_inline(out, it, depth + 1)?;
    }
    Ok(())
}

fn read_inlines(
    input: &[u8],
    pos: &mut usize,
    depth: usize,
) -> Result<Vec<Inline>, CanonicalError> {
    let len = read_array_len(input, pos)?;
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        out.push(read_inline(input, pos, depth + 1)?);
    }
    Ok(out)
}

fn write_table_rows(
    out: &mut Vec<u8>,
    rows: &[Vec<Vec<Inline>>],
    depth: usize,
) -> Result<(), CanonicalError> {
    write_head(out, 4, rows.len() as u64);
    for row in rows {
        write_head(out, 4, row.len() as u64);
        for cell in row {
            write_inlines(out, cell, depth + 1)?;
        }
    }
    Ok(())
}

fn read_table_rows(
    input: &[u8],
    pos: &mut usize,
    depth: usize,
) -> Result<Vec<Vec<Vec<Inline>>>, CanonicalError> {
    let row_len = read_array_len(input, pos)?;
    let mut rows = Vec::with_capacity(row_len.min(1024));
    for _ in 0..row_len {
        let cell_len = read_array_len(input, pos)?;
        let mut cells = Vec::with_capacity(cell_len.min(256));
        for _ in 0..cell_len {
            cells.push(read_inlines(input, pos, depth + 1)?);
        }
        rows.push(cells);
    }
    Ok(rows)
}

fn write_block(out: &mut Vec<u8>, block: &Block, depth: usize) -> Result<(), CanonicalError> {
    check_depth(depth)?;
    match block {
        Block::Paragraph { c, align: None }
            if matches!(c.as_slice(), [Inline::Text { .. }]) =>
        {
            let Inline::Text { v } = &c[0] else {
                unreachable!()
            };
            write_head(out, 4, 2);
            write_u64(out, 0);
            write_text(out, v);
        }
        Block::Paragraph { c, align } => {
            if let Some(a) = align {
                write_head(out, 4, 3);
                write_u64(out, 1);
                write_inlines(out, c, depth + 1)?;
                write_u64(out, u64::from(text_align_to_u8(*a)));
            } else {
                write_head(out, 4, 2);
                write_u64(out, 1);
                write_inlines(out, c, depth + 1)?;
            }
        }
        Block::Heading { level, id, c } => {
            write_head(out, 4, if id.is_some() { 4 } else { 3 });
            write_u64(out, 2);
            write_u64(out, u64::from(*level));
            write_inlines(out, c, depth + 1)?;
            if let Some(id_str) = id {
                write_text(out, id_str);
            }
        }
        Block::BlockQuote { blocks } => {
            write_head(out, 4, 2);
            write_u64(out, 3);
            write_blocks(out, blocks, depth + 1)?;
        }
        Block::Poem { title, stanzas } => {
            write_head(out, 4, if title.is_some() { 3 } else { 2 });
            write_u64(out, 4);
            write_head(out, 4, stanzas.len() as u64);
            for stanza in stanzas {
                write_head(out, 4, stanza.len() as u64);
                for line in stanza {
                    write_inlines(out, line, depth + 1)?;
                }
            }
            if let Some(t) = title {
                write_inlines(out, t, depth + 1)?;
            }
        }
        Block::CodeBlock { language, code } => {
            write_head(out, 4, if language.is_some() { 3 } else { 2 });
            write_u64(out, 5);
            write_text(out, code);
            if let Some(lang) = language {
                write_text(out, lang);
            }
        }
        Block::MathBlock {
            syntax,
            source,
            label,
        } => {
            write_head(out, 4, if label.is_some() { 4 } else { 3 });
            write_u64(out, 6);
            write_u64(out, u64::from(math_syntax_to_u8(*syntax)));
            write_text(out, source);
            if let Some(lbl) = label {
                write_text(out, lbl);
            }
        }
        Block::Table {
            caption,
            headers,
            rows,
        } => {
            write_head(out, 4, if caption.is_some() { 4 } else { 3 });
            write_u64(out, 7);
            write_table_rows(out, headers, depth + 1)?;
            write_table_rows(out, rows, depth + 1)?;
            if let Some(cap) = caption {
                write_inlines(out, cap, depth + 1)?;
            }
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            if !ordered && *start == 1 {
                write_head(out, 4, 2);
                write_u64(out, 8);
                write_head(out, 4, items.len() as u64);
                for item in items {
                    write_blocks(out, item, depth + 1)?;
                }
            } else {
                write_head(out, 4, 4);
                write_u64(out, 8);
                write_head(out, 4, items.len() as u64);
                for item in items {
                    write_blocks(out, item, depth + 1)?;
                }
                write_bool(out, *ordered);
                write_u64(out, u64::from(*start));
            }
        }
        Block::Figure {
            asset_sha256,
            alt,
            caption,
            width_pct,
        } => {
            let len = if width_pct.is_some() {
                5
            } else if caption.is_some() {
                4
            } else {
                3
            };
            write_head(out, 4, len);
            write_u64(out, 9);
            write_hex_bstr::<32>(out, asset_sha256);
            write_text(out, alt);
            if len >= 4 {
                if let Some(cap) = caption {
                    write_inlines(out, cap, depth + 1)?;
                } else {
                    write_null(out);
                }
            }
            if let Some(w) = width_pct {
                write_u64(out, u64::from(*w));
            }
        }
        Block::PageBreak {
            print_label,
            facsimile_page,
            ocr_confidence,
        } => {
            let len = if ocr_confidence.is_some() {
                4
            } else if facsimile_page.is_some() {
                3
            } else {
                2
            };
            write_head(out, 4, len);
            write_u64(out, 10);
            write_text(out, print_label);
            if len >= 3 {
                if let Some(fp) = facsimile_page {
                    write_u64(out, u64::from(*fp));
                } else {
                    write_null(out);
                }
            }
            if let Some(conf) = ocr_confidence {
                write_u64(out, u64::from(*conf));
            }
        }
        Block::ThematicBreak => write_u64(out, 11),
    }
    Ok(())
}

fn read_block(input: &[u8], pos: &mut usize, depth: usize) -> Result<Block, CanonicalError> {
    check_depth(depth)?;
    let first = peek_byte(input, *pos)?;
    let major = first >> 5;
    if major == 0 {
        let tag = read_u64(input, pos)?;
        return if tag == 11 {
            Ok(Block::ThematicBreak)
        } else {
            Err(CanonicalError::Cbor(format!("invalid scalar Block tag {tag}")))
        };
    }
    let len = read_array_len(input, pos)?;
    if len == 0 {
        return Err(CanonicalError::Cbor("empty Block array".into()));
    }
    let tag = read_u64(input, pos)?;
    match tag {
        0 => {
            expect_arity(len, 2, "Block::Paragraph (plain)")?;
            let text = read_text(input, pos)?;
            Ok(Block::Paragraph {
                c: vec![Inline::Text { v: text }],
                align: None,
            })
        }
        1 => {
            if len != 2 && len != 3 {
                return Err(CanonicalError::Cbor(format!(
                    "Block::Paragraph (rich) expected array len 2..=3, got {len}"
                )));
            }
            let c = read_inlines(input, pos, depth + 1)?;
            let align = if len == 3 {
                Some(u8_to_text_align(read_u8(input, pos)?)?)
            } else {
                if matches!(c.as_slice(), [Inline::Text { .. }]) {
                    return Err(CanonicalError::Cbor(
                        "non-canonical rich Block::Paragraph wrapping plain single text (expected tag 0)".into(),
                    ));
                }
                None
            };
            Ok(Block::Paragraph { c, align })
        }
        2 => {
            if len != 3 && len != 4 {
                return Err(CanonicalError::Cbor(format!(
                    "Block::Heading expected array len 3..=4, got {len}"
                )));
            }
            let level = read_u8(input, pos)?;
            let c = read_inlines(input, pos, depth + 1)?;
            let id = if len == 4 {
                Some(read_text(input, pos)?)
            } else {
                None
            };
            Ok(Block::Heading { level, id, c })
        }
        3 => {
            expect_arity(len, 2, "Block::BlockQuote")?;
            Ok(Block::BlockQuote {
                blocks: read_blocks(input, pos, depth + 1)?,
            })
        }
        4 => {
            if len != 2 && len != 3 {
                return Err(CanonicalError::Cbor(format!(
                    "Block::Poem expected array len 2..=3, got {len}"
                )));
            }
            let stanzas_len = read_array_len(input, pos)?;
            let mut stanzas = Vec::with_capacity(stanzas_len.min(1024));
            for _ in 0..stanzas_len {
                let lines_len = read_array_len(input, pos)?;
                let mut lines = Vec::with_capacity(lines_len.min(1024));
                for _ in 0..lines_len {
                    lines.push(read_inlines(input, pos, depth + 1)?);
                }
                stanzas.push(lines);
            }
            let title = if len == 3 {
                Some(read_inlines(input, pos, depth + 1)?)
            } else {
                None
            };
            Ok(Block::Poem { title, stanzas })
        }
        5 => {
            if len != 2 && len != 3 {
                return Err(CanonicalError::Cbor(format!(
                    "Block::CodeBlock expected array len 2..=3, got {len}"
                )));
            }
            let code = read_text(input, pos)?;
            let language = if len == 3 {
                Some(read_text(input, pos)?)
            } else {
                None
            };
            Ok(Block::CodeBlock { language, code })
        }
        6 => {
            if len != 3 && len != 4 {
                return Err(CanonicalError::Cbor(format!(
                    "Block::MathBlock expected array len 3..=4, got {len}"
                )));
            }
            let syntax = u8_to_math_syntax(read_u8(input, pos)?)?;
            let source = read_text(input, pos)?;
            let label = if len == 4 {
                Some(read_text(input, pos)?)
            } else {
                None
            };
            Ok(Block::MathBlock {
                syntax,
                source,
                label,
            })
        }
        7 => {
            if len != 3 && len != 4 {
                return Err(CanonicalError::Cbor(format!(
                    "Block::Table expected array len 3..=4, got {len}"
                )));
            }
            let headers = read_table_rows(input, pos, depth + 1)?;
            let rows = read_table_rows(input, pos, depth + 1)?;
            let caption = if len == 4 {
                Some(read_inlines(input, pos, depth + 1)?)
            } else {
                None
            };
            Ok(Block::Table {
                caption,
                headers,
                rows,
            })
        }
        8 => {
            if len != 2 && len != 4 {
                return Err(CanonicalError::Cbor(format!(
                    "Block::List expected array len 2 or 4, got {len}"
                )));
            }
            let item_len = read_array_len(input, pos)?;
            let mut items = Vec::with_capacity(item_len.min(1024));
            for _ in 0..item_len {
                items.push(read_blocks(input, pos, depth + 1)?);
            }
            let (ordered, start) = if len == 4 {
                let ord = read_bool(input, pos)?;
                let st = read_u32(input, pos)?;
                if !ord && st == 1 {
                    return Err(CanonicalError::Cbor(
                        "non-canonical default Block::List fields (expected omitted trailing args)"
                            .into(),
                    ));
                }
                (ord, st)
            } else {
                (false, 1)
            };
            Ok(Block::List {
                ordered,
                start,
                items,
            })
        }
        9 => {
            if !(3..=5).contains(&len) {
                return Err(CanonicalError::Cbor(format!(
                    "Block::Figure expected array len 3..=5, got {len}"
                )));
            }
            let asset_sha256 = read_hex_bstr::<32>(input, pos)?;
            let alt = read_text(input, pos)?;
            let caption = if len >= 4 {
                if peek_byte(input, *pos)? == 0xf6 {
                    if len == 4 {
                        return Err(CanonicalError::Cbor(
                            "non-canonical trailing null caption in Block::Figure".into(),
                        ));
                    }
                    *pos += 1;
                    None
                } else {
                    Some(read_inlines(input, pos, depth + 1)?)
                }
            } else {
                None
            };
            let width_pct = if len == 5 {
                Some(read_u8(input, pos)?)
            } else {
                None
            };
            Ok(Block::Figure {
                asset_sha256,
                alt,
                caption,
                width_pct,
            })
        }
        10 => {
            if !(2..=4).contains(&len) {
                return Err(CanonicalError::Cbor(format!(
                    "Block::PageBreak expected array len 2..=4, got {len}"
                )));
            }
            let print_label = read_text(input, pos)?;
            let facsimile_page = if len >= 3 {
                if peek_byte(input, *pos)? == 0xf6 {
                    if len == 3 {
                        return Err(CanonicalError::Cbor(
                            "non-canonical trailing null facsimile_page in Block::PageBreak".into(),
                        ));
                    }
                    *pos += 1;
                    None
                } else {
                    Some(read_u32(input, pos)?)
                }
            } else {
                None
            };
            let ocr_confidence = if len == 4 {
                Some(read_u8(input, pos)?)
            } else {
                None
            };
            Ok(Block::PageBreak {
                print_label,
                facsimile_page,
                ocr_confidence,
            })
        }
        other => Err(CanonicalError::Cbor(format!("invalid Block tag {other}"))),
    }
}

fn write_blocks(out: &mut Vec<u8>, blocks: &[Block], depth: usize) -> Result<(), CanonicalError> {
    write_head(out, 4, blocks.len() as u64);
    for b in blocks {
        write_block(out, b, depth + 1)?;
    }
    Ok(())
}

fn read_blocks(input: &[u8], pos: &mut usize, depth: usize) -> Result<Vec<Block>, CanonicalError> {
    let len = read_array_len(input, pos)?;
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        out.push(read_block(input, pos, depth + 1)?);
    }
    Ok(out)
}

fn write_chapter(
    out: &mut Vec<u8>,
    ch: &CanonicalChapter,
    depth: usize,
) -> Result<(), CanonicalError> {
    write_head(out, 4, 3);
    write_text(out, &ch.id);
    write_text(out, &ch.title);
    write_blocks(out, &ch.blocks, depth + 1)
}

fn read_chapter(
    input: &[u8],
    pos: &mut usize,
    depth: usize,
) -> Result<CanonicalChapter, CanonicalError> {
    let len = read_array_len(input, pos)?;
    expect_arity(len, 3, "CanonicalChapter")?;
    Ok(CanonicalChapter {
        id: read_text(input, pos)?,
        title: read_text(input, pos)?,
        blocks: read_blocks(input, pos, depth + 1)?,
    })
}

fn write_toc(out: &mut Vec<u8>, toc: &[TocEntry]) {
    write_head(out, 4, toc.len() as u64);
    for entry in toc {
        write_head(out, 4, if entry.block_index.is_some() { 4 } else { 3 });
        write_text(out, &entry.title);
        write_u64(out, u64::from(entry.level));
        write_u64(out, u64::from(entry.chapter_index));
        if let Some(bi) = entry.block_index {
            write_u64(out, u64::from(bi));
        }
    }
}

fn read_toc(input: &[u8], pos: &mut usize) -> Result<Vec<TocEntry>, CanonicalError> {
    let len = read_array_len(input, pos)?;
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        let arity = read_array_len(input, pos)?;
        if arity != 3 && arity != 4 {
            return Err(CanonicalError::Cbor(format!(
                "TocEntry expected array len 3..=4, got {arity}"
            )));
        }
        let title = read_text(input, pos)?;
        let level = read_u8(input, pos)?;
        let chapter_index = read_u32(input, pos)?;
        let block_index = if arity == 4 {
            Some(read_u32(input, pos)?)
        } else {
            None
        };
        out.push(TocEntry {
            title,
            level,
            chapter_index,
            block_index,
        });
    }
    Ok(out)
}

fn write_style_overrides(out: &mut Vec<u8>, overrides: &[StyleOverride]) {
    write_head(out, 4, overrides.len() as u64);
    for ov in overrides {
        write_head(out, 4, 3);
        write_text(out, &ov.selector);
        write_text(out, &ov.property);
        write_text(out, &ov.value);
    }
}

fn read_style_overrides(
    input: &[u8],
    pos: &mut usize,
) -> Result<Vec<StyleOverride>, CanonicalError> {
    let len = read_array_len(input, pos)?;
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        expect_arity(read_array_len(input, pos)?, 3, "StyleOverride")?;
        out.push(StyleOverride {
            selector: read_text(input, pos)?,
            property: read_text(input, pos)?,
            value: read_text(input, pos)?,
        });
    }
    Ok(out)
}

fn write_metadata(out: &mut Vec<u8>, m: &BookMetadata) {
    let count = 1u64
        + u64::from(m.subtitle.is_some())
        + u64::from(!m.authors.is_empty())
        + u64::from(m.language.is_some())
        + u64::from(m.year.is_some())
        + u64::from(m.publisher.is_some())
        + u64::from(m.edition_label.is_some())
        + u64::from(m.isbn13.is_some())
        + u64::from(m.doi.is_some())
        + u64::from(!m.subjects.is_empty())
        + u64::from(m.domain.is_some())
        + u64::from(m.is_stem)
        + u64::from(m.cover_asset_sha256.is_some());
    write_head(out, 5, count);
    write_u64(out, 0);
    write_text(out, &m.title);
    if let Some(v) = &m.subtitle {
        write_u64(out, 1);
        write_text(out, v);
    }
    if !m.authors.is_empty() {
        write_u64(out, 2);
        write_head(out, 4, m.authors.len() as u64);
        for a in &m.authors {
            write_text(out, a);
        }
    }
    if let Some(v) = &m.language {
        write_u64(out, 3);
        write_text(out, v);
    }
    if let Some(v) = m.year {
        write_u64(out, 4);
        write_i64(out, v);
    }
    if let Some(v) = &m.publisher {
        write_u64(out, 5);
        write_text(out, v);
    }
    if let Some(v) = &m.edition_label {
        write_u64(out, 6);
        write_text(out, v);
    }
    if let Some(v) = &m.isbn13 {
        write_u64(out, 7);
        write_text(out, v);
    }
    if let Some(v) = &m.doi {
        write_u64(out, 8);
        write_text(out, v);
    }
    if !m.subjects.is_empty() {
        write_u64(out, 9);
        write_head(out, 4, m.subjects.len() as u64);
        for s in &m.subjects {
            write_text(out, s);
        }
    }
    if let Some(v) = &m.domain {
        write_u64(out, 10);
        write_text(out, v);
    }
    if m.is_stem {
        write_u64(out, 11);
        write_bool(out, true);
    }
    if let Some(v) = &m.cover_asset_sha256 {
        write_u64(out, 12);
        write_hex_bstr::<32>(out, v);
    }
}

fn read_metadata(input: &[u8], pos: &mut usize) -> Result<BookMetadata, CanonicalError> {
    let map_len = read_map_len(input, pos)?;
    let mut m = BookMetadata::default();
    let mut seen_title = false;
    let mut prev_key = None;
    for _ in 0..map_len {
        let key = read_u64(input, pos)?;
        check_ascending_u64_key(&mut prev_key, key, "BookMetadata")?;
        match key {
            0 => {
                m.title = read_text(input, pos)?;
                seen_title = true;
            }
            1 => m.subtitle = Some(read_text(input, pos)?),
            2 => {
                let v = read_string_vec(input, pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty authors list".into()));
                }
                m.authors = v;
            }
            3 => m.language = Some(read_text(input, pos)?),
            4 => m.year = Some(read_i64(input, pos)?),
            5 => m.publisher = Some(read_text(input, pos)?),
            6 => m.edition_label = Some(read_text(input, pos)?),
            7 => m.isbn13 = Some(read_text(input, pos)?),
            8 => m.doi = Some(read_text(input, pos)?),
            9 => {
                let v = read_string_vec(input, pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty subjects list".into()));
                }
                m.subjects = v;
            }
            10 => m.domain = Some(read_text(input, pos)?),
            11 => {
                if !read_bool(input, pos)? {
                    return Err(CanonicalError::Cbor("non-canonical is_stem=false".into()));
                }
                m.is_stem = true;
            }
            12 => m.cover_asset_sha256 = Some(read_hex_bstr::<32>(input, pos)?),
            other => {
                return Err(CanonicalError::Cbor(format!(
                    "unknown BookMetadata key {other}"
                )))
            }
        }
    }
    if !seen_title {
        return Err(CanonicalError::Cbor("missing required BookMetadata.title (key 0)".into()));
    }
    Ok(m)
}

fn write_provenance(out: &mut Vec<u8>, p: &ProvenanceRecord) {
    let count = 3u64
        + u64::from(p.source_sha256.is_some())
        + u64::from(p.source_md5.is_some())
        + u64::from(p.ocr_engine.is_some())
        + u64::from(p.needs_vlm_ocr)
        + u64::from(p.tier3_facsimile_infohash.is_some());
    write_head(out, 5, count);
    write_u64(out, 0);
    write_text(out, &p.source_format);
    if let Some(v) = &p.source_sha256 {
        write_u64(out, 1);
        write_hex_bstr::<32>(out, v);
    }
    if let Some(v) = &p.source_md5 {
        write_u64(out, 2);
        write_hex_bstr::<16>(out, v);
    }
    write_u64(out, 3);
    write_u64(out, p.source_byte_len);
    if let Some(v) = &p.ocr_engine {
        write_u64(out, 4);
        write_text(out, v);
    }
    write_u64(out, 5);
    write_u64(out, u64::from(p.overall_confidence));
    if p.needs_vlm_ocr {
        write_u64(out, 6);
        write_bool(out, true);
    }
    if let Some(v) = &p.tier3_facsimile_infohash {
        write_u64(out, 7);
        write_text(out, v);
    }
}

fn read_provenance(input: &[u8], pos: &mut usize) -> Result<ProvenanceRecord, CanonicalError> {
    let map_len = read_map_len(input, pos)?;
    let mut p = ProvenanceRecord::default();
    let mut required_mask = 0u8;
    let mut prev_key = None;
    for _ in 0..map_len {
        let key = read_u64(input, pos)?;
        check_ascending_u64_key(&mut prev_key, key, "ProvenanceRecord")?;
        match key {
            0 => {
                p.source_format = read_text(input, pos)?;
                required_mask |= 1;
            }
            1 => p.source_sha256 = Some(read_hex_bstr::<32>(input, pos)?),
            2 => p.source_md5 = Some(read_hex_bstr::<16>(input, pos)?),
            3 => {
                p.source_byte_len = read_u64(input, pos)?;
                required_mask |= 2;
            }
            4 => p.ocr_engine = Some(read_text(input, pos)?),
            5 => {
                p.overall_confidence = read_u8(input, pos)?;
                required_mask |= 4;
            }
            6 => {
                if !read_bool(input, pos)? {
                    return Err(CanonicalError::Cbor("non-canonical needs_vlm_ocr=false".into()));
                }
                p.needs_vlm_ocr = true;
            }
            7 => p.tier3_facsimile_infohash = Some(read_text(input, pos)?),
            other => {
                return Err(CanonicalError::Cbor(format!(
                    "unknown ProvenanceRecord key {other}"
                )))
            }
        }
    }
    if required_mask != 0b111 {
        return Err(CanonicalError::Cbor(
            "missing required ProvenanceRecord field(s)".into(),
        ));
    }
    Ok(p)
}

fn write_assets(out: &mut Vec<u8>, assets: &[AssetRef]) {
    write_head(out, 4, assets.len() as u64);
    for a in assets {
        let count = 4u64
            + u64::from(a.width.is_some())
            + u64::from(a.height.is_some())
            + u64::from(a.original_name.is_some())
            + u64::from(a.font_family_token.is_some());
        write_head(out, 5, count);
        write_u64(out, 0);
        write_hex_bstr::<32>(out, &a.sha256);
        write_u64(out, 1);
        write_u64(out, u64::from(asset_kind_to_u8(a.kind)));
        write_u64(out, 2);
        write_text(out, &a.mime_type);
        write_u64(out, 3);
        write_u64(out, a.byte_len);
        if let Some(w) = a.width {
            write_u64(out, 4);
            write_u64(out, u64::from(w));
        }
        if let Some(h) = a.height {
            write_u64(out, 5);
            write_u64(out, u64::from(h));
        }
        if let Some(name) = &a.original_name {
            write_u64(out, 6);
            write_text(out, name);
        }
        if let Some(tok) = &a.font_family_token {
            write_u64(out, 7);
            write_text(out, tok);
        }
    }
}

fn read_assets(input: &[u8], pos: &mut usize) -> Result<Vec<AssetRef>, CanonicalError> {
    let len = read_array_len(input, pos)?;
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        let map_len = read_map_len(input, pos)?;
        let mut sha256 = String::new();
        let mut kind = AssetKind::Other;
        let mut mime_type = String::new();
        let mut byte_len = 0u64;
        let mut width = None;
        let mut height = None;
        let mut original_name = None;
        let mut font_family_token = None;
        let mut required_mask = 0u8;
        let mut prev_key = None;
        for _ in 0..map_len {
            let key = read_u64(input, pos)?;
            check_ascending_u64_key(&mut prev_key, key, "AssetRef")?;
            match key {
                0 => {
                    sha256 = read_hex_bstr::<32>(input, pos)?;
                    required_mask |= 1;
                }
                1 => {
                    kind = u8_to_asset_kind(read_u8(input, pos)?)?;
                    required_mask |= 2;
                }
                2 => {
                    mime_type = read_text(input, pos)?;
                    required_mask |= 4;
                }
                3 => {
                    byte_len = read_u64(input, pos)?;
                    required_mask |= 8;
                }
                4 => width = Some(read_u32(input, pos)?),
                5 => height = Some(read_u32(input, pos)?),
                6 => original_name = Some(read_text(input, pos)?),
                7 => font_family_token = Some(read_text(input, pos)?),
                other => {
                    return Err(CanonicalError::Cbor(format!(
                        "unknown AssetRef key {other}"
                    )))
                }
            }
        }
        if required_mask != 0b1111 {
            return Err(CanonicalError::Cbor("missing required AssetRef field(s)".into()));
        }
        out.push(AssetRef {
            sha256,
            kind,
            mime_type,
            byte_len,
            width,
            height,
            original_name,
            font_family_token,
        });
    }
    Ok(out)
}

fn write_facsimiles(out: &mut Vec<u8>, fallbacks: &[FacsimilePageRef]) {
    write_head(out, 4, fallbacks.len() as u64);
    for f in fallbacks {
        let count = 3u64
            + u64::from(f.print_label.is_some())
            + u64::from(f.facsimile_asset_sha256.is_some());
        write_head(out, 5, count);
        write_u64(out, 0);
        write_u64(out, u64::from(f.page_number));
        if let Some(pl) = &f.print_label {
            write_u64(out, 1);
            write_text(out, pl);
        }
        write_u64(out, 2);
        write_u64(out, u64::from(f.confidence));
        write_u64(out, 3);
        write_text(out, &f.reason);
        if let Some(sha) = &f.facsimile_asset_sha256 {
            write_u64(out, 4);
            write_hex_bstr::<32>(out, sha);
        }
    }
}

fn read_facsimiles(
    input: &[u8],
    pos: &mut usize,
) -> Result<Vec<FacsimilePageRef>, CanonicalError> {
    let len = read_array_len(input, pos)?;
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        let map_len = read_map_len(input, pos)?;
        let mut page_number = 0u32;
        let mut print_label = None;
        let mut confidence = 0u8;
        let mut reason = String::new();
        let mut facsimile_asset_sha256 = None;
        let mut required_mask = 0u8;
        let mut prev_key = None;
        for _ in 0..map_len {
            let key = read_u64(input, pos)?;
            check_ascending_u64_key(&mut prev_key, key, "FacsimilePageRef")?;
            match key {
                0 => {
                    page_number = read_u32(input, pos)?;
                    required_mask |= 1;
                }
                1 => print_label = Some(read_text(input, pos)?),
                2 => {
                    confidence = read_u8(input, pos)?;
                    required_mask |= 2;
                }
                3 => {
                    reason = read_text(input, pos)?;
                    required_mask |= 4;
                }
                4 => facsimile_asset_sha256 = Some(read_hex_bstr::<32>(input, pos)?),
                other => {
                    return Err(CanonicalError::Cbor(format!(
                        "unknown FacsimilePageRef key {other}"
                    )))
                }
            }
        }
        if required_mask != 0b111 {
            return Err(CanonicalError::Cbor(
                "missing required FacsimilePageRef field(s)".into(),
            ));
        }
        out.push(FacsimilePageRef {
            page_number,
            print_label,
            confidence,
            reason,
            facsimile_asset_sha256,
        });
    }
    Ok(out)
}

fn write_footnotes(
    out: &mut Vec<u8>,
    footnotes: &BTreeMap<String, Vec<Block>>,
    depth: usize,
) -> Result<(), CanonicalError> {
    // RFC 8949 §4.2.1: text-string keys sort strictly by byte length first, then UTF-8 bytes
    let mut keys: Vec<&String> = footnotes.keys().collect();
    keys.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.as_bytes().cmp(b.as_bytes())));
    write_head(out, 5, keys.len() as u64);
    for k in keys {
        write_text(out, k);
        write_blocks(out, &footnotes[k], depth + 1)?;
    }
    Ok(())
}

fn read_footnotes(
    input: &[u8],
    pos: &mut usize,
    depth: usize,
) -> Result<BTreeMap<String, Vec<Block>>, CanonicalError> {
    let map_len = read_map_len(input, pos)?;
    let mut out = BTreeMap::new();
    let mut prev_key_raw: Option<&[u8]> = None;
    for _ in 0..map_len {
        let key_start = *pos;
        let k = read_text(input, pos)?;
        let key_raw = &input[key_start..*pos];
        if let Some(prev) = prev_key_raw {
            if prev >= key_raw {
                return Err(CanonicalError::Cbor(
                    if prev == key_raw {
                        "duplicate footnote key in deterministic CBOR"
                    } else {
                        "unsorted footnote keys in deterministic CBOR (RFC 8949 §4.2.1)"
                    }
                    .into(),
                ));
            }
        }
        prev_key_raw = Some(key_raw);
        let blocks = read_blocks(input, pos, depth + 1)?;
        out.insert(k, blocks);
    }
    Ok(out)
}

/// Encodes a single [`Block`] directly into compact canonical CBOR bytes (zero heap intermediate).
pub(crate) fn encode_block_cbor_into(
    block: &Block,
    out: &mut Vec<u8>,
) -> Result<(), CanonicalError> {
    write_block(out, block, 0)
}

/// Encodes a slice of [`Block`]s directly into compact canonical CBOR bytes.
pub(crate) fn encode_blocks_cbor_into(
    blocks: &[Block],
    out: &mut Vec<u8>,
) -> Result<(), CanonicalError> {
    write_blocks(out, blocks, 0)
}

/// Encodes a [`CanonicalBook`] directly into compact deterministic RFC 8949 CBOR bytes.
/// Setting `include_edition_id = false` omits key `2` so `finalize_edition_id` /
/// `verify_edition_id` can hash the AST with zero cloning.
pub(crate) fn encode_canonical_book_cbor_into(
    book: &CanonicalBook,
    include_edition_id: bool,
    out: &mut Vec<u8>,
) -> Result<(), CanonicalError> {
    let write_ed_id = include_edition_id && !book.edition_id.is_empty();
    let count = 6u64
        + u64::from(write_ed_id)
        + u64::from(!book.style_overrides.is_empty())
        + u64::from(!book.assets.is_empty())
        + u64::from(!book.toc.is_empty())
        + u64::from(!book.footnotes.is_empty())
        + u64::from(!book.facsimile_fallbacks.is_empty());
    write_head(out, 5, count);
    write_u64(out, 0);
    write_u64(out, u64::from(book.schema_version));
    write_u64(out, 1);
    write_text(out, &book.work_cluster_id);
    if write_ed_id {
        write_u64(out, 2);
        write_hex_bstr::<32>(out, &book.edition_id);
    }
    write_u64(out, 3);
    write_metadata(out, &book.metadata);
    write_u64(out, 4);
    write_u64(out, u64::from(style_preset_to_u8(book.style_preset)));
    if !book.style_overrides.is_empty() {
        write_u64(out, 5);
        write_style_overrides(out, &book.style_overrides);
    }
    write_u64(out, 6);
    write_provenance(out, &book.provenance);
    if !book.assets.is_empty() {
        write_u64(out, 7);
        write_assets(out, &book.assets);
    }
    if !book.toc.is_empty() {
        write_u64(out, 8);
        write_toc(out, &book.toc);
    }
    write_u64(out, 9);
    write_head(out, 4, book.chapters.len() as u64);
    for ch in &book.chapters {
        write_chapter(out, ch, 1)?;
    }
    if !book.footnotes.is_empty() {
        write_u64(out, 10);
        write_footnotes(out, &book.footnotes, 1)?;
    }
    if !book.facsimile_fallbacks.is_empty() {
        write_u64(out, 11);
        write_facsimiles(out, &book.facsimile_fallbacks);
    }
    Ok(())
}

/// Decodes a [`CanonicalBook`] directly from compact deterministic RFC 8949 CBOR bytes.
pub(crate) fn decode_canonical_book_cbor(bytes: &[u8]) -> Result<CanonicalBook, CanonicalError> {
    let mut pos = 0usize;
    let map_len = read_map_len(bytes, &mut pos)?;
    let mut schema_version = 0u32;
    let mut work_cluster_id = String::new();
    let mut edition_id = String::new();
    let mut metadata = BookMetadata::default();
    let mut style_preset = StylePreset::TradeNovel;
    let mut style_overrides = Vec::new();
    let mut provenance = ProvenanceRecord::default();
    let mut assets = Vec::new();
    let mut toc = Vec::new();
    let mut chapters = Vec::new();
    let mut footnotes = BTreeMap::new();
    let mut facsimile_fallbacks = Vec::new();
    let mut required_mask = 0u8;
    let mut prev_key = None;

    for _ in 0..map_len {
        let key = read_u64(bytes, &mut pos)?;
        check_ascending_u64_key(&mut prev_key, key, "CanonicalBook")?;
        match key {
            0 => {
                schema_version = read_u32(bytes, &mut pos)?;
                required_mask |= 1;
            }
            1 => {
                work_cluster_id = read_text(bytes, &mut pos)?;
                required_mask |= 2;
            }
            2 => {
                let s = read_hex_bstr::<32>(bytes, &mut pos)?;
                if s.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty edition_id".into()));
                }
                edition_id = s;
            }
            3 => {
                metadata = read_metadata(bytes, &mut pos)?;
                required_mask |= 4;
            }
            4 => {
                style_preset = u8_to_style_preset(read_u8(bytes, &mut pos)?)?;
                required_mask |= 8;
            }
            5 => {
                let v = read_style_overrides(bytes, &mut pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty style_overrides".into()));
                }
                style_overrides = v;
            }
            6 => {
                provenance = read_provenance(bytes, &mut pos)?;
                required_mask |= 16;
            }
            7 => {
                let v = read_assets(bytes, &mut pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty assets".into()));
                }
                assets = v;
            }
            8 => {
                let v = read_toc(bytes, &mut pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty toc".into()));
                }
                toc = v;
            }
            9 => {
                let ch_len = read_array_len(bytes, &mut pos)?;
                let mut chs = Vec::with_capacity(ch_len.min(1024));
                for _ in 0..ch_len {
                    chs.push(read_chapter(bytes, &mut pos, 1)?);
                }
                chapters = chs;
                required_mask |= 32;
            }
            10 => {
                let m = read_footnotes(bytes, &mut pos, 1)?;
                if m.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty footnotes".into()));
                }
                footnotes = m;
            }
            11 => {
                let v = read_facsimiles(bytes, &mut pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor(
                        "non-canonical empty facsimile_fallbacks".into(),
                    ));
                }
                facsimile_fallbacks = v;
            }
            other => {
                return Err(CanonicalError::Cbor(format!(
                    "unknown CanonicalBook key {other}"
                )))
            }
        }
    }
    if required_mask != 0b11_1111 {
        return Err(CanonicalError::Cbor(
            "missing required CanonicalBook field(s)".into(),
        ));
    }
    if pos != bytes.len() {
        return Err(CanonicalError::Cbor(format!(
            "trailing {} bytes after CanonicalBook CBOR",
            bytes.len() - pos
        )));
    }
    Ok(CanonicalBook {
        schema_version,
        work_cluster_id,
        edition_id,
        metadata,
        style_preset,
        style_overrides,
        provenance,
        assets,
        toc,
        chapters,
        footnotes,
        facsimile_fallbacks,
    })
}

/// Encodes an [`EditionDelta`] directly into compact deterministic RFC 8949 CBOR bytes.
pub(crate) fn encode_edition_delta_cbor_into(
    delta: &EditionDelta,
    out: &mut Vec<u8>,
) -> Result<(), CanonicalError> {
    let count = 8u64
        + u64::from(!delta.style_overrides.is_empty())
        + u64::from(!delta.assets.is_empty())
        + u64::from(!delta.toc.is_empty())
        + u64::from(!delta.footnotes.is_empty())
        + u64::from(!delta.facsimile_fallbacks.is_empty());
    write_head(out, 5, count);
    write_u64(out, 0);
    write_u64(out, u64::from(delta.schema_version));
    write_u64(out, 1);
    write_text(out, &delta.work_cluster_id);
    write_u64(out, 2);
    write_hex_bstr::<32>(out, &delta.base_edition_id);
    write_u64(out, 3);
    write_hex_bstr::<32>(out, &delta.target_edition_id);
    write_u64(out, 4);
    write_metadata(out, &delta.metadata);
    write_u64(out, 5);
    write_u64(out, u64::from(style_preset_to_u8(delta.style_preset)));
    if !delta.style_overrides.is_empty() {
        write_u64(out, 6);
        write_style_overrides(out, &delta.style_overrides);
    }
    write_u64(out, 7);
    write_provenance(out, &delta.provenance);
    if !delta.assets.is_empty() {
        write_u64(out, 8);
        write_assets(out, &delta.assets);
    }
    if !delta.toc.is_empty() {
        write_u64(out, 9);
        write_toc(out, &delta.toc);
    }
    write_u64(out, 10);
    write_head(out, 4, delta.chapter_ops.len() as u64);
    for op in &delta.chapter_ops {
        match op {
            ChapterDeltaOp::ReuseBaseChapter {
                base_chapter_index,
                id,
                title,
            } => {
                let len = if title.is_some() {
                    4
                } else if id.is_some() {
                    3
                } else {
                    2
                };
                write_head(out, 4, len);
                write_u64(out, 0);
                write_u64(out, u64::from(*base_chapter_index));
                if len >= 3 {
                    if let Some(id_s) = id {
                        write_text(out, id_s);
                    } else {
                        write_null(out);
                    }
                }
                if let Some(t) = title {
                    write_text(out, t);
                }
            }
            ChapterDeltaOp::PatchChapter {
                base_chapter_index,
                id,
                title,
                block_ops,
            } => {
                write_head(out, 4, 5);
                write_u64(out, 1);
                write_u64(out, u64::from(*base_chapter_index));
                write_text(out, id);
                write_text(out, title);
                write_head(out, 4, block_ops.len() as u64);
                for bop in block_ops {
                    match bop {
                        BlockDeltaOp::CopyBaseRange { start, len } => {
                            write_head(out, 4, 3);
                            write_u64(out, 0);
                            write_u64(out, u64::from(*start));
                            write_u64(out, u64::from(*len));
                        }
                        BlockDeltaOp::InsertBlocks { blocks } => {
                            write_head(out, 4, 2);
                            write_u64(out, 1);
                            write_blocks(out, blocks, 2)?;
                        }
                    }
                }
            }
            ChapterDeltaOp::FullChapter { chapter } => {
                write_head(out, 4, 2);
                write_u64(out, 2);
                write_chapter(out, chapter, 1)?;
            }
        }
    }
    if !delta.footnotes.is_empty() {
        write_u64(out, 11);
        write_footnotes(out, &delta.footnotes, 1)?;
    }
    if !delta.facsimile_fallbacks.is_empty() {
        write_u64(out, 12);
        write_facsimiles(out, &delta.facsimile_fallbacks);
    }
    Ok(())
}

/// Decodes an [`EditionDelta`] directly from compact deterministic RFC 8949 CBOR bytes.
pub(crate) fn decode_edition_delta_cbor(bytes: &[u8]) -> Result<EditionDelta, CanonicalError> {
    let mut pos = 0usize;
    let map_len = read_map_len(bytes, &mut pos)?;
    let mut schema_version = 0u32;
    let mut work_cluster_id = String::new();
    let mut base_edition_id = String::new();
    let mut target_edition_id = String::new();
    let mut metadata = BookMetadata::default();
    let mut style_preset = StylePreset::TradeNovel;
    let mut style_overrides = Vec::new();
    let mut provenance = ProvenanceRecord::default();
    let mut assets = Vec::new();
    let mut toc = Vec::new();
    let mut chapter_ops = Vec::new();
    let mut footnotes = BTreeMap::new();
    let mut facsimile_fallbacks = Vec::new();
    let mut required_mask = 0u8;
    let mut prev_key = None;

    for _ in 0..map_len {
        let key = read_u64(bytes, &mut pos)?;
        check_ascending_u64_key(&mut prev_key, key, "EditionDelta")?;
        match key {
            0 => {
                schema_version = read_u32(bytes, &mut pos)?;
                required_mask |= 1;
            }
            1 => {
                work_cluster_id = read_text(bytes, &mut pos)?;
                required_mask |= 2;
            }
            2 => {
                base_edition_id = read_hex_bstr::<32>(bytes, &mut pos)?;
                required_mask |= 4;
            }
            3 => {
                target_edition_id = read_hex_bstr::<32>(bytes, &mut pos)?;
                required_mask |= 8;
            }
            4 => {
                metadata = read_metadata(bytes, &mut pos)?;
                required_mask |= 16;
            }
            5 => {
                style_preset = u8_to_style_preset(read_u8(bytes, &mut pos)?)?;
                required_mask |= 32;
            }
            6 => {
                let v = read_style_overrides(bytes, &mut pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty style_overrides".into()));
                }
                style_overrides = v;
            }
            7 => {
                provenance = read_provenance(bytes, &mut pos)?;
                required_mask |= 64;
            }
            8 => {
                let v = read_assets(bytes, &mut pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty assets".into()));
                }
                assets = v;
            }
            9 => {
                let v = read_toc(bytes, &mut pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty toc".into()));
                }
                toc = v;
            }
            10 => {
                let ops_len = read_array_len(bytes, &mut pos)?;
                let mut ops = Vec::with_capacity(ops_len.min(1024));
                for _ in 0..ops_len {
                    let arity = read_array_len(bytes, &mut pos)?;
                    if arity == 0 {
                        return Err(CanonicalError::Cbor("empty ChapterDeltaOp array".into()));
                    }
                    let tag = read_u64(bytes, &mut pos)?;
                    match tag {
                        0 => {
                            if !(2..=4).contains(&arity) {
                                return Err(CanonicalError::Cbor(format!(
                                    "ReuseBaseChapter expected len 2..=4, got {arity}"
                                )));
                            }
                            let base_chapter_index = read_u32(bytes, &mut pos)?;
                            let id = if arity >= 3 {
                                if peek_byte(bytes, pos)? == 0xf6 {
                                    if arity == 3 {
                                        return Err(CanonicalError::Cbor(
                                            "non-canonical trailing null id in ReuseBaseChapter"
                                                .into(),
                                        ));
                                    }
                                    pos += 1;
                                    None
                                } else {
                                    Some(read_text(bytes, &mut pos)?)
                                }
                            } else {
                                None
                            };
                            let title = if arity == 4 {
                                Some(read_text(bytes, &mut pos)?)
                            } else {
                                None
                            };
                            ops.push(ChapterDeltaOp::ReuseBaseChapter {
                                base_chapter_index,
                                id,
                                title,
                            });
                        }
                        1 => {
                            expect_arity(arity, 5, "ChapterDeltaOp::PatchChapter")?;
                            let base_chapter_index = read_u32(bytes, &mut pos)?;
                            let id = read_text(bytes, &mut pos)?;
                            let title = read_text(bytes, &mut pos)?;
                            let bop_len = read_array_len(bytes, &mut pos)?;
                            let mut block_ops = Vec::with_capacity(bop_len.min(1024));
                            for _ in 0..bop_len {
                                let barity = read_array_len(bytes, &mut pos)?;
                                if barity == 0 {
                                    return Err(CanonicalError::Cbor(
                                        "empty BlockDeltaOp array".into(),
                                    ));
                                }
                                let btag = read_u64(bytes, &mut pos)?;
                                match btag {
                                    0 => {
                                        expect_arity(barity, 3, "BlockDeltaOp::CopyBaseRange")?;
                                        block_ops.push(BlockDeltaOp::CopyBaseRange {
                                            start: read_u32(bytes, &mut pos)?,
                                            len: read_u32(bytes, &mut pos)?,
                                        });
                                    }
                                    1 => {
                                        expect_arity(barity, 2, "BlockDeltaOp::InsertBlocks")?;
                                        block_ops.push(BlockDeltaOp::InsertBlocks {
                                            blocks: read_blocks(bytes, &mut pos, 2)?,
                                        });
                                    }
                                    other => {
                                        return Err(CanonicalError::Cbor(format!(
                                            "invalid BlockDeltaOp tag {other}"
                                        )))
                                    }
                                }
                            }
                            ops.push(ChapterDeltaOp::PatchChapter {
                                base_chapter_index,
                                id,
                                title,
                                block_ops,
                            });
                        }
                        2 => {
                            expect_arity(arity, 2, "ChapterDeltaOp::FullChapter")?;
                            ops.push(ChapterDeltaOp::FullChapter {
                                chapter: read_chapter(bytes, &mut pos, 1)?,
                            });
                        }
                        other => {
                            return Err(CanonicalError::Cbor(format!(
                                "invalid ChapterDeltaOp tag {other}"
                            )))
                        }
                    }
                }
                chapter_ops = ops;
                required_mask |= 128;
            }
            11 => {
                let m = read_footnotes(bytes, &mut pos, 1)?;
                if m.is_empty() {
                    return Err(CanonicalError::Cbor("non-canonical empty footnotes".into()));
                }
                footnotes = m;
            }
            12 => {
                let v = read_facsimiles(bytes, &mut pos)?;
                if v.is_empty() {
                    return Err(CanonicalError::Cbor(
                        "non-canonical empty facsimile_fallbacks".into(),
                    ));
                }
                facsimile_fallbacks = v;
            }
            other => {
                return Err(CanonicalError::Cbor(format!(
                    "unknown EditionDelta key {other}"
                )))
            }
        }
    }
    if required_mask != 0xff {
        return Err(CanonicalError::Cbor(
            "missing required EditionDelta field(s)".into(),
        ));
    }
    if pos != bytes.len() {
        return Err(CanonicalError::Cbor(format!(
            "trailing {} bytes after EditionDelta CBOR",
            bytes.len() - pos
        )));
    }
    Ok(EditionDelta {
        schema_version,
        work_cluster_id,
        base_edition_id,
        target_edition_id,
        metadata,
        style_preset,
        style_overrides,
        provenance,
        assets,
        toc,
        chapter_ops,
        footnotes,
        facsimile_fallbacks,
    })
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
/// `[4B "RBK1"][4B schema_ver LE][32B SHA-256(cbor)][compact deterministic CBOR payload]`.
pub fn encode_rbook(book: &CanonicalBook) -> Result<Vec<u8>, CanonicalError> {
    let finalized_owned;
    let target = if book.edition_id.trim().is_empty() || book.schema_version != RBOOK_SCHEMA_VERSION
    {
        let mut copy = book.clone();
        copy.finalize_edition_id()?;
        finalized_owned = copy;
        &finalized_owned
    } else {
        book
    };

    let mut frame = Vec::with_capacity(RBOOK_HEADER_LEN + 1024);
    frame.extend_from_slice(RBOOK_MAGIC);
    frame.extend_from_slice(&target.schema_version.to_le_bytes());
    frame.extend_from_slice(&[0u8; 32]);
    encode_canonical_book_cbor_into(target, true, &mut frame)?;
    let digest: [u8; 32] = Sha256::digest(&frame[RBOOK_HEADER_LEN..]).into();
    frame[8..40].copy_from_slice(&digest);
    Ok(frame)
}

/// Decodes and strictly verifies a standalone `.rbook` binary frame (magic, schema version,
/// outer payload SHA-256, strict canonical CBOR, and zero-clone inner `edition_id` digest).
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
    let book = decode_canonical_book_cbor(payload)?;
    if book.schema_version != schema_ver {
        return Err(CanonicalError::InvalidFrame(format!(
            "inner .rbook schema_version {} does not match header version {schema_ver}",
            book.schema_version
        )));
    }
    book.verify_edition_id()?;
    Ok(book)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{compute_edition_delta, decode_edition_delta, encode_edition_delta};

    fn rich_sample_book() -> CanonicalBook {
        let sha_a = "11".repeat(32);
        let sha_b = "22".repeat(32);
        let md5_a = "ab".repeat(16);
        let mut footnotes = BTreeMap::new();
        footnotes.insert(
            "10".into(),
            vec![Block::Paragraph {
                c: vec![Inline::Text {
                    v: "Tenth footnote.".into(),
                }],
                align: None,
            }],
        );
        footnotes.insert(
            "2".into(),
            vec![Block::Paragraph {
                c: vec![Inline::Text {
                    v: "Second footnote.".into(),
                }],
                align: None,
            }],
        );
        let mut book = CanonicalBook {
            schema_version: RBOOK_SCHEMA_VERSION,
            work_cluster_id: "isbn:9780140449136".into(),
            edition_id: String::new(),
            metadata: BookMetadata {
                title: "Crime and Punishment".into(),
                subtitle: Some("Annotated Edition".into()),
                authors: vec!["Fyodor Dostoevsky".into()],
                language: Some("en".into()),
                year: Some(-44), // exercise negative CBOR integer encoding
                publisher: Some("Archival Press".into()),
                edition_label: Some("2nd".into()),
                isbn13: Some("9780140449136".into()),
                doi: Some("10.1000/test".into()),
                subjects: vec!["literature".into(), "philosophy".into()],
                domain: Some("literature".into()),
                is_stem: true,
                cover_asset_sha256: Some(sha_a.clone()),
            },
            style_preset: StylePreset::ClassicalCriticalEdition,
            style_overrides: vec![StyleOverride {
                selector: "p".into(),
                property: "line-height".into(),
                value: "1.5".into(),
            }],
            provenance: ProvenanceRecord {
                source_format: "epub".into(),
                source_sha256: Some(sha_a.clone()),
                source_md5: Some(md5_a),
                source_byte_len: 123_456,
                ocr_engine: Some("olmocr-0.2".into()),
                overall_confidence: 92,
                needs_vlm_ocr: true,
                tier3_facsimile_infohash: Some("deadbeef".repeat(5)),
            },
            assets: vec![AssetRef {
                sha256: sha_b.clone(),
                kind: AssetKind::FigureImage,
                mime_type: "image/png".into(),
                byte_len: 4096,
                width: Some(640),
                height: Some(480),
                original_name: Some("plate1.png".into()),
                font_family_token: Some("serif:garamond".into()),
            }],
            toc: vec![
                TocEntry {
                    title: "Part I".into(),
                    level: 1,
                    chapter_index: 0,
                    block_index: Some(0),
                },
                TocEntry {
                    title: "Notes".into(),
                    level: 2,
                    chapter_index: 0,
                    block_index: None,
                },
            ],
            chapters: vec![CanonicalChapter {
                id: "ch1".into(),
                title: "Part I".into(),
                blocks: vec![
                    Block::PageBreak {
                        print_label: "1".into(),
                        facsimile_page: Some(1),
                        ocr_confidence: Some(100),
                    },
                    Block::PageBreak {
                        print_label: "2".into(),
                        facsimile_page: None,
                        ocr_confidence: Some(80),
                    },
                    Block::PageBreak {
                        print_label: "3".into(),
                        facsimile_page: None,
                        ocr_confidence: None,
                    },
                    Block::Heading {
                        level: 1,
                        id: Some("p1".into()),
                        c: vec![Inline::Text {
                            v: "Part I".into(),
                        }],
                    },
                    Block::Paragraph {
                        c: vec![Inline::Text {
                            v: "Plain fast-path paragraph.".into(),
                        }],
                        align: None,
                    },
                    Block::Paragraph {
                        c: vec![Inline::Text {
                            v: "Centered plain paragraph.".into(),
                        }],
                        align: Some(TextAlign::Center),
                    },
                    Block::Paragraph {
                        c: vec![
                            Inline::Text { v: "On an ".into() },
                            Inline::Emphasis {
                                c: vec![Inline::Text { v: "hot".into() }],
                            },
                            Inline::Strong {
                                c: vec![Inline::Text { v: " day".into() }],
                            },
                            Inline::Code { v: "x=1".into() },
                            Inline::Superscript {
                                c: vec![Inline::Text { v: "2".into() }],
                            },
                            Inline::Subscript {
                                c: vec![Inline::Text { v: "i".into() }],
                            },
                            Inline::MathInline {
                                syntax: MathSyntax::Latex,
                                source: "E=mc^2".into(),
                            },
                            Inline::FootnoteRef { id: "2".into() },
                            Inline::Link {
                                href: "https://example.org".into(),
                                c: vec![Inline::Text { v: "link".into() }],
                            },
                            Inline::InlineImage {
                                asset_sha256: sha_b.clone(),
                                alt: "glyph".into(),
                            },
                            Inline::SoftBreak,
                        ],
                        align: None,
                    },
                    Block::BlockQuote {
                        blocks: vec![Block::Paragraph {
                            c: vec![Inline::Text { v: "Quote.".into() }],
                            align: None,
                        }],
                    },
                    Block::Poem {
                        title: Some(vec![Inline::Text { v: "Ode".into() }]),
                        stanzas: vec![vec![vec![Inline::Text { v: "Line 1".into() }]]],
                    },
                    Block::CodeBlock {
                        language: Some("rust".into()),
                        code: "fn main() {}".into(),
                    },
                    Block::MathBlock {
                        syntax: MathSyntax::Typst,
                        source: "sum_i x_i".into(),
                        label: Some("1.1".into()),
                    },
                    Block::Table {
                        caption: Some(vec![Inline::Text { v: "Tbl".into() }]),
                        headers: vec![vec![vec![Inline::Text { v: "H".into() }]]],
                        rows: vec![vec![vec![Inline::Text { v: "V".into() }]]],
                    },
                    Block::List {
                        ordered: false,
                        start: 1,
                        items: vec![vec![Block::Paragraph {
                            c: vec![Inline::Text { v: "Item".into() }],
                            align: None,
                        }]],
                    },
                    Block::List {
                        ordered: true,
                        start: 3,
                        items: vec![vec![Block::Paragraph {
                            c: vec![Inline::Text { v: "Item 3".into() }],
                            align: None,
                        }]],
                    },
                    Block::Figure {
                        asset_sha256: sha_b,
                        alt: "fig".into(),
                        caption: None,
                        width_pct: Some(75),
                    },
                    Block::Figure {
                        asset_sha256: "non-hex-id".into(),
                        alt: "fig2".into(),
                        caption: None,
                        width_pct: None,
                    },
                    Block::ThematicBreak,
                ],
            }],
            footnotes,
            facsimile_fallbacks: vec![FacsimilePageRef {
                page_number: 2,
                print_label: Some("ii".into()),
                confidence: 70,
                reason: "low_ocr_confidence".into(),
                facsimile_asset_sha256: Some(sha_a),
            }],
        };
        book.finalize_edition_id().unwrap();
        book
    }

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
        assert_eq!(b1, vec![0xa3, 0x61, b'a', 0x03, 0x61, b'b', 0x02, 0x62, b'a', b'a', 0x01]);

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

        let book = rich_sample_book();
        let encoded = encode_rbook(&book).unwrap();
        let decoded_book = decode_rbook(&encoded).unwrap();
        assert_eq!(decoded_book, book);
        assert_eq!(encode_rbook(&decoded_book).unwrap(), encoded);

        // Verify SHA-256 encoded as 32-byte bstr (not 64-byte ASCII text)
        let raw_payload = &encoded[RBOOK_HEADER_LEN..];
        let needle = [0x11u8; 32];
        assert!(raw_payload.windows(32).any(|w| w == needle));

        // Verify EditionDelta streaming round-trip
        let mut revised = book.clone();
        revised.chapters[0].blocks[4] = Block::Paragraph {
            c: vec![Inline::Text {
                v: "Revised plain paragraph.".into(),
            }],
            align: None,
        };
        revised.finalize_edition_id().unwrap();
        let delta = compute_edition_delta(&book, &revised).unwrap();
        let delta_frame = encode_edition_delta(&delta).unwrap();
        let decoded_delta = decode_edition_delta(&delta_frame).unwrap();
        assert_eq!(decoded_delta, delta);

        // Tampering a single byte must trigger IntegrityMismatch
        let mut tampered = encoded;
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(matches!(
            decode_rbook(&tampered),
            Err(CanonicalError::IntegrityMismatch { .. })
        ));
    }

    #[test]
    fn compact_rbook_prose_is_much_smaller_than_json() {
        let mut blocks = Vec::new();
        for i in 0..80 {
            blocks.push(Block::Paragraph {
                c: vec![Inline::Text {
                    v: format!(
                        "Paragraph {i}: The archive stores semantic prose without repeated JSON map keys."
                    ),
                }],
                align: None,
            });
        }
        let mut book = CanonicalBook {
            schema_version: RBOOK_SCHEMA_VERSION,
            work_cluster_id: "w:compact".into(),
            edition_id: String::new(),
            metadata: BookMetadata {
                title: "Compact Prose".into(),
                ..Default::default()
            },
            style_preset: StylePreset::TradeNovel,
            style_overrides: vec![],
            provenance: ProvenanceRecord {
                source_format: "txt".into(),
                source_byte_len: 8000,
                overall_confidence: 100,
                ..Default::default()
            },
            assets: vec![],
            toc: vec![],
            chapters: vec![CanonicalChapter {
                id: "ch1".into(),
                title: "Chapter 1".into(),
                blocks,
            }],
            footnotes: BTreeMap::new(),
            facsimile_fallbacks: vec![],
        };
        book.finalize_edition_id().unwrap();
        let rbk_payload_len = encode_rbook(&book).unwrap().len() - RBOOK_HEADER_LEN;
        let json_len = serde_json::to_vec(&book).unwrap().len();
        let raw_prose_len: usize = book
            .chapters
            .iter()
            .flat_map(|c| c.blocks.iter())
            .map(|b| match b {
                Block::Paragraph { c, .. } => match c.as_slice() {
                    [Inline::Text { v }] => v.len(),
                    _ => 0,
                },
                _ => 0,
            })
            .sum();
        let cbor_overhead = rbk_payload_len - raw_prose_len;
        let json_overhead = json_len - raw_prose_len;
        assert!(
            rbk_payload_len * 100 < json_len * 70,
            "expected compact CBOR < 70% of JSON (cbor={rbk_payload_len}, json={json_len})"
        );
        assert!(
            cbor_overhead * 5 < json_overhead,
            "expected > 5x smaller framing overhead vs JSON (cbor_overhead={cbor_overhead}, json_overhead={json_overhead})"
        );
    }

    #[test]
    fn strict_rfc8949_decode_rejects_non_canonical_encodings() {
        // Non-minimal 1-byte unsigned integer for 5 (0x18 0x05 instead of 0x05)
        assert!(CborValue::from_bytes(&[0x18, 0x05]).is_err());
        // Non-minimal 2-byte unsigned integer for 200 (0x19 0x00 0xc8 instead of 0x18 0xc8)
        assert!(CborValue::from_bytes(&[0x19, 0x00, 0xc8]).is_err());
        // Indefinite-length array (0x9f ... 0xff)
        assert!(CborValue::from_bytes(&[0x9f, 0x01, 0xff]).is_err());
        // Unsorted map keys: {"aa": 1, "b": 2}
        assert!(CborValue::from_bytes(&[0xa2, 0x62, b'a', b'a', 0x01, 0x61, b'b', 0x02]).is_err());
        // Duplicate map keys: {"a": 1, "a": 2}
        assert!(CborValue::from_bytes(&[0xa2, 0x61, b'a', 0x01, 0x61, b'a', 0x02]).is_err());

        // Non-canonical rich-wrapped plain paragraph: [1, ["plain"]]
        let mut buf = Vec::new();
        write_head(&mut buf, 4, 2);
        write_u64(&mut buf, 1);
        write_head(&mut buf, 4, 1);
        write_text(&mut buf, "plain");
        let mut pos = 0;
        assert!(read_block(&buf, &mut pos, 0).is_err());

        // Non-canonical 64-hex text string for SHA-256 digest
        let mut hbuf = Vec::new();
        write_text(&mut hbuf, &"ab".repeat(32));
        let mut hpos = 0;
        assert!(read_hex_bstr::<32>(&hbuf, &mut hpos).is_err());

        // Non-canonical footnote key ordering ("10" before "2")
        let mut fbuf = Vec::new();
        write_head(&mut fbuf, 5, 2);
        write_text(&mut fbuf, "10");
        write_blocks(&mut fbuf, &[], 1).unwrap();
        write_text(&mut fbuf, "2");
        write_blocks(&mut fbuf, &[], 1).unwrap();
        let mut fpos = 0;
        assert!(read_footnotes(&fbuf, &mut fpos, 0).is_err());
    }

    #[test]
    fn decode_rbook_rejects_empty_edition_id_and_mismatched_inner_schema_version() {
        let build_raw_frame = |book: &CanonicalBook| {
            let mut frame = Vec::with_capacity(RBOOK_HEADER_LEN + 256);
            frame.extend_from_slice(RBOOK_MAGIC);
            frame.extend_from_slice(&RBOOK_SCHEMA_VERSION.to_le_bytes());
            frame.extend_from_slice(&[0u8; 32]);
            encode_canonical_book_cbor_into(book, true, &mut frame).unwrap();
            let digest: [u8; 32] = Sha256::digest(&frame[RBOOK_HEADER_LEN..]).into();
            frame[8..40].copy_from_slice(&digest);
            frame
        };

        let mut empty_id_book = rich_sample_book();
        empty_id_book.edition_id = String::new();
        let empty_frame = build_raw_frame(&empty_id_book);
        let empty_err = decode_rbook(&empty_frame).unwrap_err().to_string();
        assert!(empty_err.contains("edition_id"), "unexpected err: {empty_err}");

        let mut bad_ver_book = rich_sample_book();
        bad_ver_book.schema_version = 99;
        bad_ver_book.edition_id.clear();
        let mut digest_buf = Vec::new();
        encode_canonical_book_cbor_into(&bad_ver_book, false, &mut digest_buf).unwrap();
        bad_ver_book.edition_id = hex::encode(Sha256::digest(&digest_buf));
        let bad_ver_frame = build_raw_frame(&bad_ver_book);
        let ver_err = decode_rbook(&bad_ver_frame).unwrap_err().to_string();
        assert!(
            ver_err.contains("schema_version"),
            "unexpected err: {ver_err}"
        );
        assert!(bad_ver_book.verify_edition_id().is_err());
    }
}
