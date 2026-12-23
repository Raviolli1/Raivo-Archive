//! Portable Reading State Backup & Encrypted Nostr NIP-78 Cross-Device Sync.
//!
//! Zero external crypto crates added to `Cargo.lock` — builds authenticated encryption directly
//! from existing workspace primitives (`sha2`, `getrandom`, `base64`, `flate2`):
//! - Gzip-compresses canonical [`ReadingStateBackup`] JSON.
//! - Derives 64 key bytes (`enc_key || mac_key`) using RFC 2898 **PBKDF2-HMAC-SHA256**
//!   with a 16-byte OS-CSPRNG salt (`100,000` default iterations).
//! - Encrypts with **SHA-256 CTR** (`SHA256(enc_key || nonce[16] || counter_be_u32)`).
//! - Authenticates with Encrypt-then-MAC **HMAC-SHA256** verified in constant time before decrypt.
//! - Explicitly strips OPDS Basic Auth passwords and curator private keys from every export.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use manifest::{
    sign_nostr_event, verify_nostr_event, CuratorInvite, NostrEvent,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::annotations::BookAnnotation;
use crate::error::ReaderCoreError;
use crate::nostr::NostrRelaySubscription;
use crate::seeder::{BookLibraryMetadata, ReadingProgress};

pub const SYNC_BACKUP_SCHEMA_VERSION: u32 = 1;
pub const ENCRYPTED_BACKUP_FORMAT: &str = "raivo-encrypted-backup-v1";
pub const ENCRYPTED_BACKUP_KDF: &str = "pbkdf2-hmac-sha256";
pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 100_000;
pub const NOSTR_SYNC_KIND: u32 = 30078;
pub const NOSTR_SYNC_D_TAG: &str = "raivo-reading-state-v1";
const MAC_DOMAIN_TAG: &[u8] = b"raivo-sync-v1";
const MAX_DECOMPRESSED_BACKUP_BYTES: usize = 32 * 1024 * 1024;

/// Password-free OPDS subscription snapshot included in backups and cross-device sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpdsSyncEntry {
    pub id: String,
    pub alias: String,
    pub url: String,
    #[serde(default)]
    pub search_template: Option<String>,
    pub feed_format: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_opds_priority")]
    pub trust_priority: u32,
}

fn default_true() -> bool {
    true
}

fn default_opds_priority() -> u32 {
    60
}

/// Complete portable backup of user reading state and subscriptions (zero passwords/keys).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadingStateBackup {
    pub schema_version: u32,
    pub exported_at: u64,
    pub app_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_label: Option<String>,
    #[serde(default)]
    pub reading_progress: HashMap<String, ReadingProgress>,
    #[serde(default)]
    pub annotations: HashMap<String, Vec<BookAnnotation>>,
    #[serde(default)]
    pub book_metadata: HashMap<String, BookLibraryMetadata>,
    #[serde(default)]
    pub custom_shelves: Vec<String>,
    #[serde(default)]
    pub curators: Vec<CuratorInvite>,
    #[serde(default)]
    pub opds_catalogs: Vec<OpdsSyncEntry>,
    #[serde(default)]
    pub nostr_relays: Vec<NostrRelaySubscription>,
}

/// Self-describing authenticated encrypted backup envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedBackupEnvelope {
    pub format: String,
    pub kdf: String,
    pub iterations: u32,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub mac_b64: String,
}

/// Result returned when exporting a plain or encrypted reading-state backup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupExportResult {
    pub encrypted: bool,
    pub output_path: Option<PathBuf>,
    pub byte_len: u64,
    pub progress_count: usize,
    pub annotation_count: usize,
    pub metadata_count: usize,
    pub shelf_count: usize,
    pub curator_count: usize,
    pub content: String,
}

/// Summary returned after merging a plain or encrypted backup into local state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupImportReport {
    pub was_encrypted: bool,
    pub progress_merged: usize,
    pub annotations_merged: usize,
    pub metadata_merged: usize,
    pub shelves_total: usize,
    pub curators_added: usize,
    pub opds_added: usize,
    pub relays_added: usize,
}

/// Result returned after pushing an encrypted reading-state snapshot to Nostr NIP-78 relays.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrSyncPushReport {
    pub event_id: String,
    pub publisher_pubkey: String,
    pub byte_len: usize,
    pub accepted_relays: Vec<String>,
    pub rejected_relays: Vec<String>,
}

/// Result returned after pulling & merging the newest encrypted reading-state snapshot from Nostr.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrSyncPullReport {
    pub relays_queried: usize,
    pub relays_failed: Vec<String>,
    pub event_id: Option<String>,
    pub event_created_at: Option<u64>,
    pub import_report: Option<BackupImportReport>,
}

/// Exported Nostr sync secret key bundle (only emitted when user explicitly chooses to link a device).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrSyncKeyBundle {
    pub pubkey_hex: String,
    pub secret_key_hex: String,
}

// ============================================================================
// Authenticated Encryption: Gzip + PBKDF2-HMAC-SHA256 + SHA256-CTR + HMAC-SHA256
// ============================================================================

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let h = Sha256::digest(key);
        k_block[..32].copy_from_slice(&h);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn pbkdf2_hmac_sha256_64(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 64] {
    let mut out = [0u8; 64];
    let iters = iterations.max(1);
    for block_idx in 1u32..=2 {
        let mut salt_block = Vec::with_capacity(salt.len() + 4);
        salt_block.extend_from_slice(salt);
        salt_block.extend_from_slice(&block_idx.to_be_bytes());
        let mut u = hmac_sha256(password, &salt_block);
        let mut t = u;
        for _ in 1..iters {
            u = hmac_sha256(password, &u);
            for i in 0..32 {
                t[i] ^= u[i];
            }
        }
        let off = ((block_idx - 1) as usize) * 32;
        out[off..off + 32].copy_from_slice(&t);
    }
    out
}

fn sha256_ctr_apply(enc_key: &[u8; 32], nonce: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut counter: u32 = 0;
    let mut pos = 0;
    while pos < data.len() {
        let mut h = Sha256::new();
        h.update(enc_key);
        h.update(nonce);
        h.update(counter.to_be_bytes());
        let ks: [u8; 32] = h.finalize().into();
        let take = (data.len() - pos).min(32);
        for i in 0..take {
            out.push(data[pos + i] ^ ks[i]);
        }
        pos += take;
        counter = counter.wrapping_add(1);
    }
    out
}

fn compute_envelope_mac(
    mac_key: &[u8; 32],
    salt: &[u8; 16],
    nonce: &[u8; 16],
    ciphertext: &[u8],
) -> [u8; 32] {
    let mut msg = Vec::with_capacity(MAC_DOMAIN_TAG.len() + salt.len() + nonce.len() + ciphertext.len());
    msg.extend_from_slice(MAC_DOMAIN_TAG);
    msg.extend_from_slice(salt);
    msg.extend_from_slice(nonce);
    msg.extend_from_slice(ciphertext);
    hmac_sha256(mac_key, &msg)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(*x ^ *y);
    }
    std::hint::black_box(diff) == 0
}

pub fn encrypt_backup_envelope(
    backup: &ReadingStateBackup,
    passphrase: &str,
    iterations: u32,
) -> Result<EncryptedBackupEnvelope, ReaderCoreError> {
    if passphrase.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "encryption passphrase cannot be empty".into(),
        ));
    }
    let json_bytes = serde_json::to_vec(backup)?;
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&json_bytes)?;
    let compressed = gz.finish()?;

    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| ReaderCoreError::InvalidRequest(format!("CSPRNG error: {e}")))?;
    getrandom::fill(&mut nonce).map_err(|e| ReaderCoreError::InvalidRequest(format!("CSPRNG error: {e}")))?;

    let derived = pbkdf2_hmac_sha256_64(passphrase.as_bytes(), &salt, iterations);
    let mut enc_key = [0u8; 32];
    let mut mac_key = [0u8; 32];
    enc_key.copy_from_slice(&derived[..32]);
    mac_key.copy_from_slice(&derived[32..]);

    let ciphertext = sha256_ctr_apply(&enc_key, &nonce, &compressed);
    let mac = compute_envelope_mac(&mac_key, &salt, &nonce, &ciphertext);

    Ok(EncryptedBackupEnvelope {
        format: ENCRYPTED_BACKUP_FORMAT.to_owned(),
        kdf: ENCRYPTED_BACKUP_KDF.to_owned(),
        iterations: iterations.max(1),
        salt_b64: BASE64.encode(salt),
        nonce_b64: BASE64.encode(nonce),
        ciphertext_b64: BASE64.encode(ciphertext),
        mac_b64: BASE64.encode(mac),
    })
}

pub fn decrypt_backup_envelope(
    env: &EncryptedBackupEnvelope,
    passphrase: &str,
) -> Result<ReadingStateBackup, ReaderCoreError> {
    if env.format != ENCRYPTED_BACKUP_FORMAT || env.kdf != ENCRYPTED_BACKUP_KDF {
        return Err(ReaderCoreError::InvalidRequest(
            "unsupported encrypted backup format".into(),
        ));
    }
    if passphrase.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "passphrase is required to decrypt this backup".into(),
        ));
    }
    if env.iterations == 0 || env.iterations > 2_000_000 {
        return Err(ReaderCoreError::InvalidRequest(
            "encrypted backup KDF iteration count out of safe bounds".into(),
        ));
    }

    let salt_vec = BASE64
        .decode(env.salt_b64.trim())
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("invalid salt base64: {e}")))?;
    let nonce_vec = BASE64
        .decode(env.nonce_b64.trim())
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("invalid nonce base64: {e}")))?;
    let ciphertext = BASE64
        .decode(env.ciphertext_b64.trim())
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("invalid ciphertext base64: {e}")))?;
    let expected_mac = BASE64
        .decode(env.mac_b64.trim())
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("invalid MAC base64: {e}")))?;

    let salt: [u8; 16] = salt_vec.try_into().map_err(|_| {
        ReaderCoreError::InvalidRequest("encrypted backup salt must be 16 bytes".into())
    })?;
    let nonce: [u8; 16] = nonce_vec.try_into().map_err(|_| {
        ReaderCoreError::InvalidRequest("encrypted backup nonce must be 16 bytes".into())
    })?;

    let derived = pbkdf2_hmac_sha256_64(passphrase.as_bytes(), &salt, env.iterations);
    let mut enc_key = [0u8; 32];
    let mut mac_key = [0u8; 32];
    enc_key.copy_from_slice(&derived[..32]);
    mac_key.copy_from_slice(&derived[32..]);

    let actual_mac = compute_envelope_mac(&mac_key, &salt, &nonce, &ciphertext);
    if !constant_time_eq(&actual_mac, &expected_mac) {
        return Err(ReaderCoreError::InvalidRequest(
            "incorrect passphrase or tampered backup file (MAC verification failed)".into(),
        ));
    }

    let compressed = sha256_ctr_apply(&enc_key, &nonce, &ciphertext);
    let decoder = GzDecoder::new(compressed.as_slice());
    let mut limited = decoder.take((MAX_DECOMPRESSED_BACKUP_BYTES + 1) as u64);
    let mut json_bytes = Vec::new();
    limited.read_to_end(&mut json_bytes)?;
    if json_bytes.len() > MAX_DECOMPRESSED_BACKUP_BYTES {
        return Err(ReaderCoreError::InvalidRequest(
            "decrypted backup exceeded 32 MiB safety limit".into(),
        ));
    }

    let parsed: ReadingStateBackup = serde_json::from_slice(&json_bytes)?;
    Ok(parsed)
}

/// Auto-detects plain [`ReadingStateBackup`] JSON vs [`EncryptedBackupEnvelope`] JSON and decodes it.
pub fn parse_backup_bytes(
    bytes: &[u8],
    passphrase: Option<&str>,
) -> Result<(ReadingStateBackup, bool), ReaderCoreError> {
    let val: serde_json::Value = serde_json::from_slice(bytes)?;
    if val.get("format").and_then(|v| v.as_str()) == Some(ENCRYPTED_BACKUP_FORMAT) {
        let env: EncryptedBackupEnvelope = serde_json::from_value(val)?;
        let pw = passphrase.unwrap_or("");
        let backup = decrypt_backup_envelope(&env, pw)?;
        Ok((backup, true))
    } else {
        let backup: ReadingStateBackup = serde_json::from_value(val)?;
        Ok((backup, false))
    }
}

/// Derives the key material used for Nostr NIP-78 self-sync from the user's Nostr secret key
/// and an optional secondary passphrase.
pub fn derive_nostr_sync_passphrase(secret_key_hex: &str, passphrase: Option<&str>) -> String {
    let extra = passphrase.unwrap_or("").trim();
    format!("{}:{extra}", secret_key_hex.trim().to_ascii_lowercase())
}

/// Builds a BIP-340 signed NIP-78 (`kind: 30078`) replaceable event carrying an encrypted backup.
pub fn build_nostr_sync_event(
    secret_key: &[u8; 32],
    backup: &ReadingStateBackup,
    passphrase: Option<&str>,
    iterations: u32,
    created_at: u64,
) -> Result<(NostrEvent, usize), ReaderCoreError> {
    let key_mat = derive_nostr_sync_passphrase(&hex::encode(secret_key), passphrase);
    let env = encrypt_backup_envelope(backup, &key_mat, iterations)?;
    let content = serde_json::to_string(&env)?;
    let byte_len = content.len();
    let tags = vec![
        vec!["d".to_owned(), NOSTR_SYNC_D_TAG.to_owned()],
        vec!["t".to_owned(), "raivo-sync".to_owned()],
    ];
    let ev = sign_nostr_event(secret_key, NOSTR_SYNC_KIND, tags, content, created_at)?;
    Ok((ev, byte_len))
}

/// Verifies and decrypts a NIP-78 (`kind: 30078`) sync event created by `build_nostr_sync_event`.
pub fn decode_nostr_sync_event(
    event: &NostrEvent,
    secret_key: &[u8; 32],
    passphrase: Option<&str>,
) -> Result<ReadingStateBackup, ReaderCoreError> {
    verify_nostr_event(event)?;
    if event.kind != NOSTR_SYNC_KIND {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "unexpected Nostr sync event kind {}",
            event.kind
        )));
    }
    if event.first_tag_value("d") != Some(NOSTR_SYNC_D_TAG) {
        return Err(ReaderCoreError::InvalidRequest(
            "unexpected Nostr sync event d-tag".into(),
        ));
    }
    let expected_pubkey = manifest::nostr_pubkey_hex(secret_key)?;
    if !event.pubkey.eq_ignore_ascii_case(&expected_pubkey) {
        return Err(ReaderCoreError::InvalidRequest(
            "Nostr sync event author pubkey does not match local sync identity".into(),
        ));
    }
    let env: EncryptedBackupEnvelope = serde_json::from_str(&event.content)?;
    let key_mat = derive_nostr_sync_passphrase(&hex::encode(secret_key), passphrase);
    decrypt_backup_envelope(&env, &key_mat)
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::HighlightColor;
    use crate::seeder::ReadingStatus;
    use manifest::generate_nostr_secret_key;

    fn sample_backup() -> ReadingStateBackup {
        let mut reading_progress = HashMap::new();
        reading_progress.insert(
            "a".repeat(64),
            ReadingProgress {
                file_sha256: "a".repeat(64),
                chapter_index: 3,
                pdf_page: 1,
                scroll_ratio: 0.42,
                total_chapters: Some(10),
                total_pages: None,
                progress_percent: Some(34.2),
                updated_at: 1_700_000_123,
            },
        );
        let mut annotations = HashMap::new();
        annotations.insert(
            "a".repeat(64),
            vec![BookAnnotation {
                id: "ann-1".into(),
                file_sha256: "a".repeat(64),
                chapter_index: 3,
                chapter_title: "Chapter 4".into(),
                quote: "Decentralization prevents single points of failure.".into(),
                prefix_context: String::new(),
                suffix_context: String::new(),
                color: HighlightColor::Yellow,
                note: "Important quote".into(),
                page_number: None,
                pdf_rects: vec![],
                created_at: 1_700_000_100,
                updated_at: 1_700_000_120,
            }],
        );
        let mut book_metadata = HashMap::new();
        book_metadata.insert(
            "a".repeat(64),
            BookLibraryMetadata {
                file_sha256: "a".repeat(64),
                pinned_by_user: true,
                reading_status: ReadingStatus::Reading,
                shelves: vec!["Systems".into()],
                tags: vec!["p2p".into()],
                series_name: Some("Archives".into()),
                series_index: Some(1.0),
                isbn13: None,
                doi: None,
                updated_at: 1_700_000_125,
            },
        );
        ReadingStateBackup {
            schema_version: SYNC_BACKUP_SCHEMA_VERSION,
            exported_at: 1_700_000_200,
            app_version: "0.14.0".into(),
            device_label: Some("Laptop".into()),
            reading_progress,
            annotations,
            book_metadata,
            custom_shelves: vec!["Systems".into(), "Favorites".into()],
            curators: vec![],
            opds_catalogs: vec![OpdsSyncEntry {
                id: "opds-1".into(),
                alias: "My Calibre-Web".into(),
                url: "https://books.example/opds".into(),
                search_template: None,
                feed_format: "opds1".into(),
                enabled: true,
                trust_priority: 60,
            }],
            nostr_relays: vec![],
        }
    }

    #[test]
    fn encrypted_backup_roundtrip_rejects_wrong_passphrase_and_tampering() {
        let backup = sample_backup();
        let env = encrypt_backup_envelope(&backup, "correct horse battery staple", 2_000).unwrap();
        let json_bytes = serde_json::to_vec(&env).unwrap();

        let (decoded, was_enc) =
            parse_backup_bytes(&json_bytes, Some("correct horse battery staple")).unwrap();
        assert!(was_enc);
        assert_eq!(decoded.custom_shelves, vec!["Systems", "Favorites"]);
        assert_eq!(decoded.opds_catalogs[0].alias, "My Calibre-Web");

        // Wrong passphrase must fail MAC verification
        assert!(parse_backup_bytes(&json_bytes, Some("wrong passphrase")).is_err());

        // Tampered ciphertext must fail MAC verification
        let mut tampered = env.clone();
        let mut ct = BASE64.decode(&tampered.ciphertext_b64).unwrap();
        ct[0] ^= 0xff;
        tampered.ciphertext_b64 = BASE64.encode(ct);
        assert!(decrypt_backup_envelope(&tampered, "correct horse battery staple").is_err());

        // Plain JSON also decodes cleanly
        let plain_bytes = serde_json::to_vec(&backup).unwrap();
        let (plain_dec, plain_enc) = parse_backup_bytes(&plain_bytes, None).unwrap();
        assert!(!plain_enc);
        assert_eq!(plain_dec.app_version, "0.14.0");
    }

    #[test]
    fn nostr_nip78_sync_event_signs_encrypts_and_roundtrips() {
        let sk = generate_nostr_secret_key().unwrap();
        let backup = sample_backup();
        let (ev, byte_len) =
            build_nostr_sync_event(&sk, &backup, Some("pin-42"), 1_000, 1_700_000_500).unwrap();
        assert_eq!(ev.kind, NOSTR_SYNC_KIND);
        assert!(byte_len > 64);

        let decoded = decode_nostr_sync_event(&ev, &sk, Some("pin-42")).unwrap();
        assert_eq!(decoded.reading_progress.len(), 1);
        assert_eq!(decoded.annotations.len(), 1);
        assert!(decode_nostr_sync_event(&ev, &sk, Some("wrong-pin")).is_err());

        // Validly signed NIP-78 event from a different author keypair must be rejected
        // on pubkey mismatch before attempting MAC/decryption.
        let attacker_sk = generate_nostr_secret_key().unwrap();
        let (attacker_ev, _) = build_nostr_sync_event(
            &attacker_sk,
            &backup,
            Some("pin-42"),
            1_000,
            1_700_999_999,
        )
        .unwrap();
        let err = decode_nostr_sync_event(&attacker_ev, &sk, Some("pin-42"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("author pubkey does not match"),
            "unexpected error: {err}"
        );

        // Non-16-byte salt must be rejected cleanly.
        let mut short_salt_env = encrypt_backup_envelope(&backup, "pw", 1_000).unwrap();
        short_salt_env.salt_b64 = BASE64.encode([0x11u8; 8]);
        assert!(decrypt_backup_envelope(&short_salt_env, "pw").is_err());
    }
}
