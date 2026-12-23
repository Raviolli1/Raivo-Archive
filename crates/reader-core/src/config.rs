//! Configuration and persisted settings for the Phase 6 native reader app.

use std::fs;
use std::path::{Path, PathBuf};

use pin_daemon::PrivacyTransport;
use serde::{Deserialize, Serialize};

use crate::error::ReaderCoreError;

/// Default gentle rolling cache size (`10 GiB`) for casual readers strengthening the Hot tier.
pub const DEFAULT_ROLLING_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// Default gentle upload rate cap (`256 KiB/s`) so background seeding never saturates home broadband.
pub const DEFAULT_UPLOAD_LIMIT_KBPS: u32 = 256;
/// Default UI locale preference (`"auto"` resolves from the OS/WebView language with English fallback).
pub const DEFAULT_UI_LOCALE: &str = "auto";

/// Normalizes a persisted UI locale preference (`"auto"` or lowercase BCP-47 tag like `"en"`, `"es"`, `"zh"`, `"ar"`).
pub fn normalize_ui_locale(raw: &str) -> String {
    let cleaned = raw.trim().to_ascii_lowercase().replace('_', "-");
    if cleaned.is_empty() || cleaned == "auto" {
        return DEFAULT_UI_LOCALE.to_owned();
    }
    if cleaned.len() <= 16
        && cleaned
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        cleaned
    } else {
        DEFAULT_UI_LOCALE.to_owned()
    }
}

/// Persisted user-tunable settings for `reader-core` (saved atomically in `reader_settings.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReaderSettings {
    pub schema_version: u32,
    /// Maximum disk space allocated to rolling cached books (pinned favorites are never evicted).
    pub rolling_cache_budget_bytes: u64,
    /// Gentle background upload cap in KiB/s (`0` = unlimited).
    pub upload_rate_limit_kbps: u32,
    /// Optional download cap in KiB/s (`0` = unlimited).
    pub download_rate_limit_kbps: u32,
    /// Automatically promote acquired books to the Hot BitTorrent v2 swarm and seed gently.
    pub background_seeding_enabled: bool,
    /// Opt-in: canonically transcode deterministic reflowable downloads (`EPUB`, `FB2`, `TXT`, `MD`)
    /// into compact `.rbk` before promoting them into the Hot BitTorrent v2 swarm.
    #[serde(default)]
    pub canonicalize_on_promote: bool,
    /// Privacy transport mode (`Clearnet`, `I2pSam`, `Socks5`, or `WireGuardInterface`).
    pub privacy_transport: PrivacyTransport,
    /// Optional custom directory where downloaded books are stored (defaults to `<data_dir>/books`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub books_storage_dir: Option<PathBuf>,
    /// Optional local offline SQLite FTS5 catalog path for 100% air-gapped instant search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_sqlite_path: Option<PathBuf>,
    /// Preferred TCP port for local KOReader/OPDS Wi-Fi sync (`0` = OS-assigned ephemeral port).
    #[serde(default)]
    pub wifi_sync_port: u16,
    /// Require a 6-digit pairing PIN on the local Wi-Fi sync server.
    #[serde(default = "default_true")]
    pub wifi_sync_require_pin: bool,
    /// Preferred UI display locale (`"auto"` or ISO/BCP-47 tag such as `"en"`, `"es"`, `"zh"`, `"ar"`).
    #[serde(default = "default_ui_locale")]
    pub ui_locale: String,
}

fn default_true() -> bool {
    true
}

fn default_ui_locale() -> String {
    DEFAULT_UI_LOCALE.to_owned()
}

impl Default for ReaderSettings {
    fn default() -> Self {
        Self {
            schema_version: 1,
            rolling_cache_budget_bytes: DEFAULT_ROLLING_CACHE_BYTES,
            upload_rate_limit_kbps: DEFAULT_UPLOAD_LIMIT_KBPS,
            download_rate_limit_kbps: 0,
            background_seeding_enabled: true,
            canonicalize_on_promote: false,
            privacy_transport: PrivacyTransport::Clearnet {
                listen_interfaces: "0.0.0.0:0".to_owned(),
                enable_dht: true,
                dht_loopback_mode: false,
            },
            books_storage_dir: None,
            offline_sqlite_path: None,
            wifi_sync_port: 0,
            wifi_sync_require_pin: true,
            ui_locale: DEFAULT_UI_LOCALE.to_owned(),
        }
    }
}

impl ReaderSettings {
    /// Deterministic isolated loopback defaults for automated tests.
    pub fn loopback_defaults() -> Self {
        Self {
            privacy_transport: PrivacyTransport::Clearnet {
                listen_interfaces: "127.0.0.1:0".to_owned(),
                enable_dht: false,
                dht_loopback_mode: false,
            },
            wifi_sync_port: 0,
            wifi_sync_require_pin: false,
            ..Self::default()
        }
    }

    pub fn load_or_default(path: &Path, fallback: Self) -> Result<Self, ReaderCoreError> {
        if !path.exists() {
            return Ok(fallback);
        }
        let raw = fs::read(path)?;
        let mut cfg: Self = serde_json::from_slice(&raw)?;
        if cfg.schema_version == 0 {
            cfg.schema_version = 1;
        }
        Ok(cfg)
    }

    /// Returns a copy safe to expose to UI IPC responses without plaintext SOCKS5 passwords.
    pub fn redacted_for_ui(&self) -> Self {
        let mut copy = self.clone();
        if let PrivacyTransport::Socks5 { password, .. } = &mut copy.privacy_transport {
            *password = None;
        }
        copy
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ReaderCoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            file.flush()?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(not(unix))]
        {
            fs::write(&tmp, &bytes)?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_atomic_sets_0600_and_redacted_for_ui_strips_socks5_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reader_settings.json");
        let mut settings = ReaderSettings::loopback_defaults();
        settings.privacy_transport = PrivacyTransport::Socks5 {
            host: "127.0.0.1".into(),
            port: 9050,
            username: Some("alice".into()),
            password: Some("s3cr3t!".into()),
            enable_dht: false,
        };
        settings.save_atomic(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "reader_settings.json must be mode 0600");
        }

        let redacted = settings.redacted_for_ui();
        match redacted.privacy_transport {
            PrivacyTransport::Socks5 {
                username, password, ..
            } => {
                assert_eq!(username.as_deref(), Some("alice"));
                assert_eq!(password, None);
            }
            other => panic!("unexpected transport: {other:?}"),
        }
    }
}
