//! Strict, zero-copy bencode parser with exact raw byte-span tracking.
//!
//! Tracking raw byte spans is critical for BitTorrent infohash calculation:
//! `v1_infohash = SHA-1(raw_info_bytes)` and `v2_infohash = SHA-256(raw_info_bytes)`
//! must always hash the exact bytes from the `.torrent` file rather than
//! re-encoding a parsed map.

use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum BencodeError {
    #[error("unexpected end of input at byte offset {0}")]
    UnexpectedEof(usize),
    #[error("invalid bencode token 0x{byte:02x} at offset {offset}")]
    InvalidToken { byte: u8, offset: usize },
    #[error("invalid integer encoding at offset {0}")]
    InvalidInteger(usize),
    #[error("invalid byte string length at offset {0}")]
    InvalidStringLength(usize),
    #[error("dictionary key must be a byte string at offset {0}")]
    NonStringDictKey(usize),
    #[error("maximum nesting depth ({0}) exceeded")]
    MaxDepthExceeded(usize),
    #[error("trailing bytes ({0}) after root bencode value")]
    TrailingBytes(usize),
}

const MAX_DEPTH: usize = 64;

/// A parsed bencode value alongside its exact `[start..end)` byte span in the
/// source buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BencodeNode<'a> {
    pub kind: BencodeKind<'a>,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BencodeKind<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<BencodeNode<'a>>),
    Dict(Vec<(&'a [u8], BencodeNode<'a>)>),
}

impl<'a> BencodeNode<'a> {
    /// Returns the exact raw bencoded slice from the original buffer.
    pub fn raw_slice<'b>(&self, source: &'b [u8]) -> &'b [u8] {
        &source[self.start..self.end]
    }

    pub fn as_int(&self) -> Option<i64> {
        match self.kind {
            BencodeKind::Int(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match self.kind {
            BencodeKind::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&'a str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn as_list(&self) -> Option<&[BencodeNode<'a>]> {
        match &self.kind {
            BencodeKind::List(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&[(&'a [u8], BencodeNode<'a>)]> {
        match &self.kind {
            BencodeKind::Dict(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn dict_get(&self, key: &[u8]) -> Option<&BencodeNode<'a>> {
        self.as_dict()?
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    }
}

/// Parses a single root bencode value from `input`.
pub fn parse(input: &[u8]) -> Result<BencodeNode<'_>, BencodeError> {
    let mut pos = 0usize;
    let node = parse_value(input, &mut pos, 0)?;
    if pos != input.len() {
        return Err(BencodeError::TrailingBytes(input.len() - pos));
    }
    Ok(node)
}

fn parse_value<'a>(
    input: &'a [u8],
    pos: &mut usize,
    depth: usize,
) -> Result<BencodeNode<'a>, BencodeError> {
    if depth > MAX_DEPTH {
        return Err(BencodeError::MaxDepthExceeded(MAX_DEPTH));
    }
    let start = *pos;
    let &byte = input.get(*pos).ok_or(BencodeError::UnexpectedEof(*pos))?;

    match byte {
        b'i' => {
            *pos += 1;
            let num_start = *pos;
            let rel_end = input[*pos..]
                .iter()
                .position(|&b| b == b'e')
                .ok_or(BencodeError::UnexpectedEof(*pos))?;
            let num_slice = &input[num_start..num_start + rel_end];
            if num_slice.is_empty() {
                return Err(BencodeError::InvalidInteger(start));
            }
            // Reject "-0" and leading zeros like "03" or "-03".
            if num_slice == b"-0"
                || (num_slice.len() > 1 && num_slice[0] == b'0')
                || (num_slice.len() > 2 && num_slice[0] == b'-' && num_slice[1] == b'0')
            {
                return Err(BencodeError::InvalidInteger(start));
            }
            let num_str =
                std::str::from_utf8(num_slice).map_err(|_| BencodeError::InvalidInteger(start))?;
            let val: i64 = num_str
                .parse()
                .map_err(|_| BencodeError::InvalidInteger(start))?;
            *pos = num_start + rel_end + 1;
            Ok(BencodeNode {
                kind: BencodeKind::Int(val),
                start,
                end: *pos,
            })
        }
        b'l' => {
            *pos += 1;
            let mut items = Vec::new();
            loop {
                let &next = input.get(*pos).ok_or(BencodeError::UnexpectedEof(*pos))?;
                if next == b'e' {
                    *pos += 1;
                    break;
                }
                items.push(parse_value(input, pos, depth + 1)?);
            }
            Ok(BencodeNode {
                kind: BencodeKind::List(items),
                start,
                end: *pos,
            })
        }
        b'd' => {
            *pos += 1;
            let mut entries = Vec::new();
            loop {
                let &next = input.get(*pos).ok_or(BencodeError::UnexpectedEof(*pos))?;
                if next == b'e' {
                    *pos += 1;
                    break;
                }
                let key_pos = *pos;
                let key_node = parse_value(input, pos, depth + 1)?;
                let key = key_node
                    .as_bytes()
                    .ok_or(BencodeError::NonStringDictKey(key_pos))?;
                let val_node = parse_value(input, pos, depth + 1)?;
                entries.push((key, val_node));
            }
            Ok(BencodeNode {
                kind: BencodeKind::Dict(entries),
                start,
                end: *pos,
            })
        }
        b'0'..=b'9' => {
            let rel_colon = input[*pos..]
                .iter()
                .position(|&b| b == b':')
                .ok_or(BencodeError::InvalidStringLength(start))?;
            let len_slice = &input[*pos..*pos + rel_colon];
            if len_slice.len() > 1 && len_slice[0] == b'0' {
                return Err(BencodeError::InvalidStringLength(start));
            }
            let len_str = std::str::from_utf8(len_slice)
                .map_err(|_| BencodeError::InvalidStringLength(start))?;
            let len: usize = len_str
                .parse()
                .map_err(|_| BencodeError::InvalidStringLength(start))?;
            let data_start = *pos + rel_colon + 1;
            let data_end = data_start
                .checked_add(len)
                .ok_or(BencodeError::InvalidStringLength(start))?;
            if data_end > input.len() {
                return Err(BencodeError::UnexpectedEof(input.len()));
            }
            *pos = data_end;
            Ok(BencodeNode {
                kind: BencodeKind::Bytes(&input[data_start..data_end]),
                start,
                end: *pos,
            })
        }
        other => Err(BencodeError::InvalidToken {
            byte: other,
            offset: start,
        }),
    }
}

/// Owned bencode value for canonical encoding (used in torrent generation and tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedBencode {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<OwnedBencode>),
    Dict(Vec<(Vec<u8>, OwnedBencode)>),
}

impl OwnedBencode {
    pub fn bytes<T: Into<Vec<u8>>>(v: T) -> Self {
        Self::Bytes(v.into())
    }

    /// Encodes into canonical bencode (dictionary keys sorted lexicographically by raw bytes).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Int(v) => {
                out.push(b'i');
                out.extend_from_slice(v.to_string().as_bytes());
                out.push(b'e');
            }
            Self::Bytes(b) => {
                out.extend_from_slice(b.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(b);
            }
            Self::List(items) => {
                out.push(b'l');
                for item in items {
                    item.encode_into(out);
                }
                out.push(b'e');
            }
            Self::Dict(entries) => {
                let mut sorted: Vec<(&[u8], &OwnedBencode)> =
                    entries.iter().map(|(k, v)| (k.as_slice(), v)).collect();
                sorted.sort_by_key(|(a, _)| *a);
                out.push(b'd');
                for (k, v) in sorted {
                    out.extend_from_slice(k.len().to_string().as_bytes());
                    out.push(b':');
                    out.extend_from_slice(k);
                    v.encode_into(out);
                }
                out.push(b'e');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dict_and_preserves_exact_raw_span() {
        // Deliberately unsorted key order to prove raw slice is preserved unmodified
        let raw = b"d4:infod4:name4:test6:lengthi42ee8:announce3:abce";
        let root = parse(raw).unwrap();
        let info = root.dict_get(b"info").unwrap();
        assert_eq!(info.raw_slice(raw), b"d4:name4:test6:lengthi42ee");
        assert_eq!(info.dict_get(b"name").unwrap().as_str(), Some("test"));
        assert_eq!(info.dict_get(b"length").unwrap().as_int(), Some(42));
    }

    #[test]
    fn rejects_invalid_integers() {
        assert!(matches!(parse(b"i-0e"), Err(BencodeError::InvalidInteger(_))));
        assert!(matches!(parse(b"i03e"), Err(BencodeError::InvalidInteger(_))));
        assert!(matches!(parse(b"ie"), Err(BencodeError::InvalidInteger(_))));
    }

    #[test]
    fn encodes_canonical_sorted_dict() {
        let val = OwnedBencode::Dict(vec![
            (b"z".to_vec(), OwnedBencode::Int(1)),
            (b"a".to_vec(), OwnedBencode::bytes("hi")),
        ]);
        assert_eq!(val.encode(), b"d1:a2:hi1:zi1ee");
    }
}
