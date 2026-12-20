//! Canonical `z-base-32` encoding for PKARR / BEP 44 Ed25519 public keys.
//!
//! PKARR represents 32-byte Ed25519 public keys as 52-character lowercase
//! `z-base-32` strings (`pk:<52 chars>`) using Zooko's human-oriented alphabet
//! `ybndrfg8ejkmcpqxot1uwisza345h769` with big-endian bit packing (MSB first)
//! and zero-padded trailing bits.

use crate::error::ManifestError;

/// Standard `z-base-32` alphabet (RFC/Zooko / PKARR).
const ALPHABET: &[u8; 32] = b"ybndrfg8ejkmcpqxot1uwisza345h769";

/// Encodes arbitrary bytes into canonical lowercase `z-base-32` without padding.
pub fn encode_zbase32(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let out_len = (input.len() * 8).div_ceil(5);
    let mut out = String::with_capacity(out_len);

    let mut buffer: u32 = 0;
    let mut bits_in_buf: u8 = 0;

    for &byte in input {
        buffer = (buffer << 8) | u32::from(byte);
        bits_in_buf += 8;
        while bits_in_buf >= 5 {
            bits_in_buf -= 5;
            let idx = ((buffer >> bits_in_buf) & 0x1f) as usize;
            out.push(ALPHABET[idx] as char);
        }
    }

    if bits_in_buf > 0 {
        let idx = ((buffer << (5 - bits_in_buf)) & 0x1f) as usize;
        out.push(ALPHABET[idx] as char);
    }

    out
}

/// Decodes a canonical `z-base-32` string into exact bytes, rejecting invalid
/// characters and non-zero trailing padding bits.
pub fn decode_zbase32(encoded: &str) -> Result<Vec<u8>, ManifestError> {
    let s = encoded.trim();
    if s.is_empty() {
        return Ok(Vec::new());
    }

    let mut rev = [0xffu8; 128];
    for (i, &ch) in ALPHABET.iter().enumerate() {
        rev[ch as usize] = i as u8;
        rev[ch.to_ascii_uppercase() as usize] = i as u8;
    }

    let mut out = Vec::with_capacity((s.len() * 5) / 8);
    let mut buffer: u32 = 0;
    let mut bits_in_buf: u8 = 0;

    for (pos, byte) in s.bytes().enumerate() {
        if byte >= 128 || rev[byte as usize] == 0xff {
            return Err(ManifestError::ZBase32(format!(
                "invalid z-base-32 character '{}' at index {pos}",
                byte as char
            )));
        }
        let val = rev[byte as usize];
        buffer = (buffer << 5) | u32::from(val);
        bits_in_buf += 5;
        if bits_in_buf >= 8 {
            bits_in_buf -= 8;
            out.push(((buffer >> bits_in_buf) & 0xff) as u8);
        }
    }

    if bits_in_buf >= 5 {
        return Err(ManifestError::ZBase32(
            "non-canonical trailing characters in z-base-32 string".into(),
        ));
    }
    if bits_in_buf > 0 {
        let rem_mask = (1u32 << bits_in_buf) - 1;
        if (buffer & rem_mask) != 0 {
            return Err(ManifestError::ZBase32(
                "non-zero trailing padding bits in z-base-32 string".into(),
            ));
        }
    }

    Ok(out)
}

/// Formats a 32-byte Ed25519 public key as a PKARR URI (`pk:<52-char-zbase32>`).
pub fn format_pkarr_uri(pubkey: &[u8; 32]) -> String {
    format!("pk:{}", encode_zbase32(pubkey))
}

/// Parses a 32-byte Ed25519 public key from:
/// - `pk:<52-char z-base-32>` (PKARR URI),
/// - bare 52-char `z-base-32`,
/// - `ed25519:<64-char hex>`, or
/// - bare 64-char hex.
pub fn parse_ed25519_pubkey(input: &str) -> Result<[u8; 32], ManifestError> {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("pk:") {
        let bytes = decode_zbase32(rest)?;
        return bytes.try_into().map_err(|v: Vec<u8>| {
            ManifestError::InvalidPublicKey(format!(
                "PKARR key must decode to 32 bytes, got {}",
                v.len()
            ))
        });
    }
    if let Some(rest) = trimmed.strip_prefix("ed25519:") {
        return parse_hex_32(rest);
    }
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return parse_hex_32(trimmed);
    }
    if trimmed.len() == 52 {
        let bytes = decode_zbase32(trimmed)?;
        return bytes.try_into().map_err(|v: Vec<u8>| {
            ManifestError::InvalidPublicKey(format!(
                "z-base-32 key must decode to 32 bytes, got {}",
                v.len()
            ))
        });
    }
    Err(ManifestError::InvalidPublicKey(format!(
        "unrecognized Ed25519 key format '{trimmed}' (expected pk:<52-zbase32>, ed25519:<64-hex>, or 64-hex)"
    )))
}

fn parse_hex_32(s: &str) -> Result<[u8; 32], ManifestError> {
    let bytes = hex::decode(s.trim()).map_err(|e| {
        ManifestError::InvalidPublicKey(format!("invalid hex in public key: {e}"))
    })?;
    bytes.try_into().map_err(|v: Vec<u8>| {
        ManifestError::InvalidPublicKey(format!("expected 32-byte key, got {} bytes", v.len()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zbase32_roundtrip_32_byte_keys() {
        let zeros = [0u8; 32];
        let z_enc = encode_zbase32(&zeros);
        assert_eq!(z_enc.len(), 52);
        assert_eq!(z_enc, "y".repeat(52));
        assert_eq!(decode_zbase32(&z_enc).unwrap(), zeros);

        let pattern: [u8; 32] = std::array::from_fn(|i| ((i * 37 + 11) % 256) as u8);
        let uri = format_pkarr_uri(&pattern);
        assert!(uri.starts_with("pk:"));
        assert_eq!(uri.len(), 3 + 52);
        assert_eq!(parse_ed25519_pubkey(&uri).unwrap(), pattern);
        assert_eq!(parse_ed25519_pubkey(&uri[3..]).unwrap(), pattern);
        assert_eq!(
            parse_ed25519_pubkey(&format!("ed25519:{}", hex::encode(pattern))).unwrap(),
            pattern
        );
        assert_eq!(parse_ed25519_pubkey(&hex::encode(pattern)).unwrap(), pattern);
    }

    #[test]
    fn zbase32_rejects_bad_chars_and_nonzero_padding_bits() {
        // '0', 'l', 'v', '2' are excluded from z-base-32!
        assert!(decode_zbase32("0000").is_err());
        assert!(decode_zbase32("llll").is_err());

        // 32 bytes = 256 bits -> 52 chars = 260 bits; last 4 bits MUST be 0.
        // '9' has value 31 (0b11111), so ending a 52-char key with '9' sets non-zero pad bits.
        let bad = format!("{}9", "y".repeat(51));
        assert!(decode_zbase32(&bad).is_err());
    }
}
