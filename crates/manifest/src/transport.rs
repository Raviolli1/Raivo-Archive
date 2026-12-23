//! Multi-transport serverless manifest publication & anti-rollback resolution:
//! - Primary: [`LibtorrentBep44Transport`] over BitTorrent Mainline DHT (`BEP 44` / `PKARR`, `<1000` bytes)
//! - Secondary: [`NostrEnvelopeTransport`] (`NIP-01` / `NIP-33` `kind: 30078` over RFC 6455 WebSocket)
//! - Secondary: [`TorOnionHttpTransport`] (HTTP/1.1 over RFC 1928 `SOCKS5h` `ATYP=0x03` for `.onion` mirrors,
//!   preventing any clearnet DNS leakage, plus direct HTTP mirror fallback for non-`.onion` hosts)
//! - Mirror/Offline: [`LocalFileMirrorTransport`]
//! - Coordinator: [`MultiTransportResolver`] with persisted [`AntiRollbackWatermarkStore`]

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use libtorrent_bridge::LibtorrentSession;
use native_tls::{TlsConnector, TlsStream};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::bep44::{CompactDhtPointer, SignedBep44Record, BEP44_DEFAULT_SALT};
use crate::error::ManifestError;
use crate::keygen::CuratorKeypair;
use crate::model::{
    GovernancePolicy, KeyRotationNotice, SignedRootManifest, VerifiedManifestReport,
};

/// NIP-78 / NIP-33 parameterized replaceable event kind used to mirror signed library manifests.
pub const NOSTR_MANIFEST_KIND: u32 = 30078;
/// Hard safety cap on downloaded manifest JSON size (`4 MiB`) to prevent OOM DoS from untrusted mirrors.
pub const MAX_MANIFEST_DOWNLOAD_BYTES: usize = 4 * 1024 * 1024;
const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Persisted monotonic sequence watermark store protecting clients against rollback attacks
/// across restarts and untrusted mirrors/relays.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AntiRollbackWatermarkStore {
    pub schema_version: u32,
    pub watermarks: HashMap<String, u64>,
}

impl AntiRollbackWatermarkStore {
    pub fn load_or_default(path: &Path) -> Result<Self, ManifestError> {
        if !path.exists() {
            return Ok(Self {
                schema_version: 1,
                watermarks: HashMap::new(),
            });
        }
        let raw = fs::read(path)?;
        let mut store: Self = serde_json::from_slice(&raw)?;
        if store.schema_version == 0 {
            store.schema_version = 1;
        }
        Ok(store)
    }

    pub fn min_sequence_for(&self, curator_id: &str) -> Option<u64> {
        self.watermarks.get(curator_id).copied()
    }

    /// Advances the stored watermark monotonically; rejects any regression.
    pub fn advance(&mut self, curator_id: &str, sequence: u64) -> Result<(), ManifestError> {
        if let Some(&prev) = self.watermarks.get(curator_id) {
            if sequence < prev {
                return Err(ManifestError::RollbackDetected {
                    received: sequence,
                    min_expected: prev,
                });
            }
        }
        self.watermarks.insert(curator_id.to_owned(), sequence);
        Ok(())
    }

    /// Atomically writes the watermark file (write temp + rename).
    pub fn save_atomic(&self, path: &Path) -> Result<(), ManifestError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Summary returned after publishing a `<1000`-byte `BEP 44` mutable pointer to Mainline DHT.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bep44PublishReport {
    pub pkarr_uri: String,
    pub salt: String,
    pub sequence: u64,
    pub bencoded_bytes: usize,
    pub dht_nodes_stored: u32,
}

/// Primary transport: publishes and resolves `<1000`-byte `BEP 44` mutable pointers
/// directly over `libtorrent-rasterbar` 2.0's Mainline DHT.
pub struct LibtorrentBep44Transport {
    session: Arc<LibtorrentSession>,
    salt: String,
    timeout: Duration,
}

impl LibtorrentBep44Transport {
    pub fn new(session: Arc<LibtorrentSession>, salt: impl Into<String>, timeout: Duration) -> Self {
        Self {
            session,
            salt: salt.into(),
            timeout,
        }
    }

    pub fn with_default_salt(session: Arc<LibtorrentSession>, timeout: Duration) -> Self {
        Self::new(session, BEP44_DEFAULT_SALT, timeout)
    }

    pub fn salt(&self) -> &str {
        &self.salt
    }

    /// Compacts `manifest` into a `<1000`-byte [`CompactDhtPointer`], signs it per `BEP 44`,
    /// and pushes it into the live `libtorrent-rasterbar` Mainline DHT.
    pub fn publish(
        &self,
        keypair: &CuratorKeypair,
        manifest: &SignedRootManifest,
        mirror_hint: Option<String>,
    ) -> Result<Bep44PublishReport, ManifestError> {
        let pointer = CompactDhtPointer::from_manifest(manifest, mirror_hint)?;
        let record = SignedBep44Record::sign(keypair, &self.salt, &pointer)?;
        let nodes = self.session.dht_put_mutable_bep44(
            &record.public_key,
            &record.salt,
            record.seq,
            &record.bencoded_value,
            &record.signature,
            self.timeout,
        )?;
        Ok(Bep44PublishReport {
            pkarr_uri: keypair.pkarr_uri(),
            salt: record.salt,
            sequence: pointer.sequence,
            bencoded_bytes: record.bencoded_value.len(),
            dht_nodes_stored: nodes,
        })
    }

    /// Resolves and strictly Ed25519-verifies a `BEP 44` mutable pointer from the Mainline DHT.
    pub fn resolve_verified(
        &self,
        policy: &GovernancePolicy,
        min_sequence: Option<u64>,
    ) -> Result<Option<(CompactDhtPointer, SignedBep44Record)>, ManifestError> {
        let pk = policy.dht_slot_pubkey()?;
        let raw = self
            .session
            .dht_get_mutable_bep44(&pk, &self.salt, self.timeout)?;
        if !raw.found {
            return Ok(None);
        }
        let pubkey_arr: [u8; 32] = raw.public_key.try_into().map_err(|v: Vec<u8>| {
            ManifestError::Bep44Decode(format!("DHT returned {}-byte public key", v.len()))
        })?;
        let sig_arr: [u8; 64] = raw.signature.try_into().map_err(|v: Vec<u8>| {
            ManifestError::Bep44Decode(format!("DHT returned {}-byte signature", v.len()))
        })?;
        let record = SignedBep44Record {
            public_key: pubkey_arr,
            salt: raw.salt,
            seq: raw.seq,
            bencoded_value: raw.bencoded_value,
            signature: sig_arr,
        };
        let pointer = record.verify(Some(&pk), min_sequence)?;
        Ok(Some((pointer, record)))
    }
}

/// NIP-01 / NIP-33 (`kind: 30078`) Nostr relay envelope carrying a full [`SignedRootManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NostrManifestEvent {
    pub id: String,
    pub pubkey: String,
    pub created_at: u64,
    pub kind: u32,
    pub tags: Vec<Vec<String>>,
    pub content: String,
    pub sig: String,
}

impl NostrManifestEvent {
    /// Wraps a verified [`SignedRootManifest`] inside a canonical NIP-01 / NIP-33 `kind: 30078` event.
    pub fn wrap_manifest(
        curator_id: &str,
        publisher_keypair: &CuratorKeypair,
        manifest: &SignedRootManifest,
    ) -> Result<Self, ManifestError> {
        let pubkey = publisher_keypair.public_key_hex();
        let created_at = if manifest.payload.timestamp > 0 {
            manifest.payload.timestamp
        } else {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        };
        let tags = vec![
            vec!["d".into(), curator_id.to_owned()],
            vec!["seq".into(), manifest.payload.sequence.to_string()],
            vec!["t".into(), "decentralized-library-manifest".into()],
        ];
        let content = serde_json::to_string(manifest)?;
        let id = compute_nip01_event_id(&pubkey, created_at, NOSTR_MANIFEST_KIND, &tags, &content)?;
        let sig = hex::encode(publisher_keypair.sign_bytes(id.as_bytes()));

        Ok(Self {
            id,
            pubkey,
            created_at,
            kind: NOSTR_MANIFEST_KIND,
            tags,
            content,
            sig,
        })
    }

    /// Recomputes and validates the NIP-01 SHA-256 event ID, then parses the inner manifest.
    pub fn extract_manifest(&self) -> Result<SignedRootManifest, ManifestError> {
        if self.kind != NOSTR_MANIFEST_KIND {
            return Err(ManifestError::Transport {
                transport: "nostr".into(),
                message: format!("unexpected event kind {}", self.kind),
            });
        }
        let expected_id = compute_nip01_event_id(
            &self.pubkey,
            self.created_at,
            self.kind,
            &self.tags,
            &self.content,
        )?;
        if !expected_id.eq_ignore_ascii_case(&self.id) {
            return Err(ManifestError::Transport {
                transport: "nostr".into(),
                message: "Nostr event id SHA-256 mismatch".into(),
            });
        }
        let manifest: SignedRootManifest = serde_json::from_str(&self.content)?;
        Ok(manifest)
    }
}

pub(crate) fn compute_nip01_event_id(
    pubkey: &str,
    created_at: u64,
    kind: u32,
    tags: &[Vec<String>],
    content: &str,
) -> Result<String, ManifestError> {
    let serialized = serde_json::to_string(&(0u8, pubkey, created_at, kind, tags, content))?;
    let mut h = Sha256::new();
    h.update(serialized.as_bytes());
    Ok(hex::encode(h.finalize()))
}

/// Secondary fallback transport over a Nostr relay (`ws://host:port/path`).
///
/// Trust invariant: the Nostr relay is completely untrusted. Every event returned by
/// the relay has its inner [`SignedRootManifest`] strictly verified against the pinned
/// [`GovernancePolicy`] and anti-rollback `min_sequence`.
#[derive(Debug, Clone)]
pub struct NostrEnvelopeTransport {
    relay_url: String,
    socks5_proxy: Option<String>,
    timeout: Duration,
}

impl NostrEnvelopeTransport {
    pub fn new(relay_url: impl Into<String>, timeout: Duration) -> Self {
        Self {
            relay_url: relay_url.into(),
            socks5_proxy: None,
            timeout,
        }
    }

    pub fn with_socks5_proxy(
        relay_url: impl Into<String>,
        socks5_proxy: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            relay_url: relay_url.into(),
            socks5_proxy: Some(socks5_proxy.into()),
            timeout,
        }
    }

    pub fn relay_url(&self) -> &str {
        &self.relay_url
    }

    /// Publishes a [`NostrManifestEvent`] to the relay via `["EVENT", event]` and waits for `["OK", ...]`.
    pub fn publish_event(&self, event: &NostrManifestEvent) -> Result<String, ManifestError> {
        let mut ws = WsClient::connect(&self.relay_url, self.socks5_proxy.as_deref(), self.timeout)?;
        let wire = serde_json::to_string(&serde_json::json!(["EVENT", event]))?;
        ws.send_text(&wire)?;

        while let Some(msg) = ws.read_text()? {
            if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&msg) {
                if arr.first().and_then(|v| v.as_str()) == Some("OK")
                    && arr.get(1).and_then(|v| v.as_str()) == Some(event.id.as_str())
                {
                    let accepted = arr.get(2).and_then(|v| v.as_bool()).unwrap_or(false);
                    let reason = arr
                        .get(3)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let _ = ws.send_close();
                    if accepted {
                        return Ok(reason);
                    }
                    return Err(ManifestError::Transport {
                        transport: format!("nostr:{}", self.relay_url),
                        message: format!("relay rejected event: {reason}"),
                    });
                }
            }
        }
        Err(ManifestError::Transport {
            transport: format!("nostr:{}", self.relay_url),
            message: "relay closed connection before sending OK".into(),
        })
    }

    /// Queries the Nostr relay for `kind: 30078` events tagged `#d = curator_id`, strictly
    /// verifies every candidate against `policy` and `min_sequence`, and returns the highest
    /// verified sequence (ignoring forged, tampered, or rolled-back relay spam).
    pub fn fetch_latest_verified(
        &self,
        policy: &GovernancePolicy,
        min_sequence: Option<u64>,
    ) -> Result<Option<(SignedRootManifest, VerifiedManifestReport)>, ManifestError> {
        self.fetch_latest_verified_with_rotation(policy, None, min_sequence)
    }

    /// Queries the Nostr relay for `kind: 30078` events tagged `#d = curator_id` (and the pending
    /// rotated curator ID when `pending_rotation` is set), verifying every candidate via
    /// [`SignedRootManifest::verify_with_rotation`].
    pub fn fetch_latest_verified_with_rotation(
        &self,
        policy: &GovernancePolicy,
        pending_rotation: Option<&KeyRotationNotice>,
        min_sequence: Option<u64>,
    ) -> Result<Option<(SignedRootManifest, VerifiedManifestReport)>, ManifestError> {
        let curator_id = policy.canonical_id()?;
        let mut d_tags = vec![curator_id.clone()];
        if let Some(rot) = pending_rotation {
            let next_id = rot.next_governance.canonical_id()?;
            if next_id != curator_id {
                d_tags.push(next_id);
            }
        }
        let mut ws = WsClient::connect(&self.relay_url, self.socks5_proxy.as_deref(), self.timeout)?;

        let sub_id = "dlib-manifest-sub";
        let req = serde_json::json!([
            "REQ",
            sub_id,
            {
                "kinds": [NOSTR_MANIFEST_KIND],
                "#d": d_tags,
                "limit": 32
            }
        ]);
        ws.send_text(&req.to_string())?;

        let mut best: Option<(SignedRootManifest, VerifiedManifestReport)> = None;
        while let Some(msg) = ws.read_text()? {
            let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&msg) else {
                continue;
            };
            match arr.first().and_then(|v| v.as_str()) {
                Some("EVENT") if arr.get(1).and_then(|v| v.as_str()) == Some(sub_id) => {
                    if let Some(ev_val) = arr.get(2) {
                        if let Ok(ev) = serde_json::from_value::<NostrManifestEvent>(ev_val.clone()) {
                            if let Ok(manifest) = ev.extract_manifest() {
                                if let Ok((report, _)) = manifest.verify_with_rotation(
                                    policy,
                                    pending_rotation,
                                    min_sequence,
                                ) {
                                    let replace = match &best {
                                        None => true,
                                        Some((_, prev)) => report.sequence > prev.sequence,
                                    };
                                    if replace {
                                        best = Some((manifest, report));
                                    }
                                }
                            }
                        }
                    }
                }
                Some("EOSE") if arr.get(1).and_then(|v| v.as_str()) == Some(sub_id) => {
                    let close_req = serde_json::json!(["CLOSE", sub_id]);
                    let _ = ws.send_text(&close_req.to_string());
                    let _ = ws.send_close();
                    break;
                }
                _ => {}
            }
        }

        Ok(best)
    }
}

/// Secondary fallback transport for Tor `.onion` mirrors (via RFC 1928 `SOCKS5h` `ATYP=0x03`,
/// e.g. local Tor daemon or embedded `arti` proxy on `127.0.0.1:9050`) and plain HTTP mirrors.
///
/// Safety invariant: `.onion` hosts are STRICTLY forbidden without a `SOCKS5h` proxy so
/// Tor onion hostnames can NEVER leak to local clearnet DNS resolvers.
#[derive(Debug, Clone)]
pub struct TorOnionHttpTransport {
    url: String,
    socks5_proxy: Option<String>,
    timeout: Duration,
}

impl TorOnionHttpTransport {
    /// Connects to a Tor `.onion` (or clearnet) HTTP mirror strictly via a `SOCKS5h` proxy.
    pub fn via_socks5h(
        socks5_proxy: impl Into<String>,
        url: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            url: url.into(),
            socks5_proxy: Some(socks5_proxy.into()),
            timeout,
        }
    }

    /// Connects directly over clearnet/local HTTP (refuses `.onion` hosts).
    pub fn direct_http(url: impl Into<String>, timeout: Duration) -> Self {
        Self {
            url: url.into(),
            socks5_proxy: None,
            timeout,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn fetch_verified(
        &self,
        policy: &GovernancePolicy,
        min_sequence: Option<u64>,
    ) -> Result<(SignedRootManifest, VerifiedManifestReport), ManifestError> {
        self.fetch_verified_with_rotation(policy, None, min_sequence)
    }

    pub fn fetch_verified_with_rotation(
        &self,
        policy: &GovernancePolicy,
        pending_rotation: Option<&KeyRotationNotice>,
        min_sequence: Option<u64>,
    ) -> Result<(SignedRootManifest, VerifiedManifestReport), ManifestError> {
        let trimmed = self.url.trim();
        let path_part = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
        let already_json = path_part.to_ascii_lowercase().ends_with(".json");

        let manifest: SignedRootManifest = if already_json {
            let body = fetch_http_bytes(
                trimmed,
                self.socks5_proxy.as_deref(),
                self.timeout,
                MAX_MANIFEST_DOWNLOAD_BYTES,
            )?;
            serde_json::from_slice(&body)?
        } else {
            let base = path_part.trim_end_matches('/');
            let suffix = &trimmed[path_part.len()..];
            let candidate = format!("{base}/root_manifest.json{suffix}");
            match fetch_http_bytes(
                &candidate,
                self.socks5_proxy.as_deref(),
                self.timeout,
                MAX_MANIFEST_DOWNLOAD_BYTES,
            )
            .and_then(|body| Ok(serde_json::from_slice::<SignedRootManifest>(&body)?))
            {
                Ok(m) => m,
                Err(primary_err) => {
                    match fetch_http_bytes(
                        trimmed,
                        self.socks5_proxy.as_deref(),
                        self.timeout,
                        MAX_MANIFEST_DOWNLOAD_BYTES,
                    )
                    .and_then(|body| Ok(serde_json::from_slice::<SignedRootManifest>(&body)?))
                    {
                        Ok(m) => m,
                        Err(_) => return Err(primary_err),
                    }
                }
            }
        };
        let (report, _) = manifest.verify_with_rotation(policy, pending_rotation, min_sequence)?;
        Ok((manifest, report))
    }
}

fn is_onion_host(host: &str) -> bool {
    let norm = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    norm == "onion" || norm.ends_with(".onion")
}

fn redact_proxy_for_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            let _ = parsed.set_username("***");
            if parsed.password().is_some() {
                let _ = parsed.set_password(Some("***"));
            }
            return parsed.to_string();
        }
        return trimmed.to_owned();
    }
    if let Some((_, rhs)) = trimmed.rsplit_once('@') {
        return format!("***@{rhs}");
    }
    trimmed.to_owned()
}

fn percent_decode_component(input: &str, transport_label: &str) -> Result<String, ManifestError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ManifestError::Transport {
                    transport: transport_label.to_owned(),
                    message: "truncated percent-encoding in proxy credentials".into(),
                });
            }
            let nibble = |b: u8| -> Result<u8, ManifestError> {
                match b {
                    b'0'..=b'9' => Ok(b - b'0'),
                    b'a'..=b'f' => Ok(b - b'a' + 10),
                    b'A'..=b'F' => Ok(b - b'A' + 10),
                    _ => Err(ManifestError::Transport {
                        transport: transport_label.to_owned(),
                        message: "invalid hex digit in proxy credentials".into(),
                    }),
                }
            };
            let hi = nibble(bytes[i + 1])?;
            let lo = nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ManifestError::Transport {
        transport: transport_label.to_owned(),
        message: "non-UTF-8 percent-encoded proxy credentials".into(),
    })
}

fn auth_origin_matches(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    let host_a = a.host_str().map(|h| h.to_ascii_lowercase());
    let host_b = b.host_str().map(|h| h.to_ascii_lowercase());
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && host_a.is_some()
        && host_a == host_b
        && a.port_or_known_default() == b.port_or_known_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedProxy {
    reqwest_url: String,
    is_socks5h: bool,
    /// `host:port` (IPv6 bracketed) for raw RFC 1928 / RFC 1929 `open_tcp_or_socks5h`.
    raw_socks5_addr: Option<String>,
    /// Decoded optional `(username, password)` for RFC 1929 SOCKS5 auth.
    socks5_auth: Option<(String, String)>,
}

impl NormalizedProxy {
    fn parse(raw: Option<&str>, transport_label: &str) -> Result<Option<Self>, ManifestError> {
        let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let redacted = redact_proxy_for_error(trimmed);
        if trimmed.contains('\\') {
            return Err(ManifestError::Transport {
                transport: transport_label.to_owned(),
                message: format!("invalid proxy '{redacted}': backslashes are not allowed"),
            });
        }
        let (reqwest_url, is_socks5h) = if let Some(rest) = trimmed
            .get(..10)
            .filter(|p| p.eq_ignore_ascii_case("socks5h://"))
            .map(|_| &trimmed[10..])
        {
            (format!("socks5h://{rest}"), true)
        } else if let Some(rest) = trimmed
            .get(..9)
            .filter(|p| p.eq_ignore_ascii_case("socks5://"))
            .map(|_| &trimmed[9..])
        {
            // Upgrade socks5:// -> socks5h:// so reqwest never resolves DNS locally.
            (format!("socks5h://{rest}"), true)
        } else if let Some(rest) = trimmed
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("http://"))
            .map(|_| &trimmed[7..])
        {
            (format!("http://{rest}"), false)
        } else if let Some(rest) = trimmed
            .get(..8)
            .filter(|p| p.eq_ignore_ascii_case("https://"))
            .map(|_| &trimmed[8..])
        {
            (format!("https://{rest}"), false)
        } else if trimmed.contains("://") {
            return Err(ManifestError::Transport {
                transport: transport_label.to_owned(),
                message: format!("unsupported proxy scheme in '{redacted}'"),
            });
        } else {
            (format!("socks5h://{trimmed}"), true)
        };

        let parsed = reqwest::Url::parse(&reqwest_url).map_err(|e| ManifestError::Transport {
            transport: transport_label.to_owned(),
            message: format!("invalid proxy '{redacted}': {e}"),
        })?;
        let Some(host) = parsed.host_str() else {
            return Err(ManifestError::Transport {
                transport: transport_label.to_owned(),
                message: format!("proxy '{redacted}' is missing a host"),
            });
        };
        let host_fmt = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        let raw_socks5_addr = if is_socks5h {
            parsed.port().map(|p| format!("{host_fmt}:{p}"))
        } else {
            None
        };
        let socks5_auth = if is_socks5h
            && (!parsed.username().is_empty() || parsed.password().is_some())
        {
            let user = percent_decode_component(parsed.username(), transport_label)?;
            let pass = match parsed.password() {
                Some(p) => percent_decode_component(p, transport_label)?,
                None => String::new(),
            };
            Some((user, pass))
        } else {
            None
        };
        Ok(Some(Self {
            reqwest_url,
            is_socks5h,
            raw_socks5_addr,
            socks5_auth,
        }))
    }
}

fn parse_and_guard_http_url(
    raw_url: &str,
    proxy: Option<&NormalizedProxy>,
) -> Result<reqwest::Url, ManifestError> {
    let trimmed = raw_url.trim();
    if trimmed.contains('\\') {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: "URL must not contain backslashes".into(),
        });
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|e| ManifestError::Transport {
        transport: trimmed.to_owned(),
        message: format!("invalid HTTP URL: {e}"),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: "expected http:// or https:// URL scheme".into(),
        });
    }
    let Some(host) = parsed.host_str() else {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: "empty host in URL".into(),
        });
    };
    if is_onion_host(host) && !proxy.is_some_and(|p| p.is_socks5h) {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: "refusing to resolve .onion host without a SOCKS5h proxy (DNS leak protection)"
                .into(),
        });
    }
    Ok(parsed)
}

fn build_guarded_http_client(
    transport_label: &str,
    proxy: Option<&NormalizedProxy>,
    timeout: Duration,
    user_agent: &str,
    follow_redirects: bool,
) -> Result<reqwest::blocking::Client, ManifestError> {
    let redirect_policy = if follow_redirects {
        let has_socks5h = proxy.is_some_and(|p| p.is_socks5h);
        reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many HTTP redirects");
            }
            let target = attempt.url();
            if !matches!(target.scheme(), "http" | "https") {
                return attempt.error("refusing HTTP redirect to non-http/https scheme");
            }
            if !has_socks5h && target.host_str().is_some_and(is_onion_host) {
                return attempt.error(
                    "refusing HTTP redirect to .onion host without a SOCKS5h proxy (DNS leak protection)",
                );
            }
            attempt.follow()
        })
    } else {
        reqwest::redirect::Policy::none()
    };
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .redirect(redirect_policy)
        .user_agent(user_agent);
    if let Some(p) = proxy {
        let reqwest_proxy =
            reqwest::Proxy::all(&p.reqwest_url).map_err(|e| ManifestError::Transport {
                transport: transport_label.to_owned(),
                message: format!(
                    "invalid SOCKS5h proxy '{}': {e}",
                    redact_proxy_for_error(&p.reqwest_url)
                ),
            })?;
        builder = builder.proxy(reqwest_proxy);
    }
    builder.build().map_err(|e| ManifestError::Transport {
        transport: transport_label.to_owned(),
        message: format!("failed to build HTTP client: {e}"),
    })
}

fn format_reqwest_error(err: &reqwest::Error) -> String {
    let mut msg = err.to_string();
    let mut cur: Option<&dyn std::error::Error> = std::error::Error::source(err);
    while let Some(src) = cur {
        msg.push_str(": ");
        msg.push_str(&src.to_string());
        cur = src.source();
    }
    msg
}

/// Downloads raw bytes from an `http://`, `https://`, or Tor `.onion` URL with a hard byte cap.
/// Refuses `.onion` hosts unless a `SOCKS5h` proxy (`host:port` or `socks5[h]://...`) is provided
/// (preventing clearnet DNS leaks).
pub fn fetch_http_bytes(
    url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, ManifestError> {
    let trimmed = url.trim();
    let proxy = NormalizedProxy::parse(socks5_proxy, trimmed)?;
    let parsed_url = parse_and_guard_http_url(trimmed, proxy.as_ref())?;
    let use_reqwest = parsed_url.scheme() == "https"
        || proxy
            .as_ref()
            .is_some_and(|p| p.raw_socks5_addr.is_none());

    if use_reqwest {
        let client = build_guarded_http_client(
            trimmed,
            proxy.as_ref(),
            timeout,
            "raivo-archive/0.2",
            true,
        )?;
        let resp = client
            .get(parsed_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .map_err(|e| ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("HTTP request failed: {}", format_reqwest_error(&e)),
            })?;
        if !resp.status().is_success() {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("HTTP status {}", resp.status()),
            });
        }
        let mut buf = Vec::new();
        let mut limited = resp.take((max_bytes + 1) as u64);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("failed reading HTTP response body: {e}"),
            })?;
        if buf.len() > max_bytes {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("HTTP payload exceeded safety cap of {max_bytes} bytes"),
            });
        }
        return Ok(buf);
    }

    let parsed = ParsedUrl::parse(trimmed, "http")?;
    if is_onion_host(&parsed.host) && !proxy.as_ref().is_some_and(|p| p.is_socks5h) {
        return Err(ManifestError::Transport {
            transport: format!("tor-http:{trimmed}"),
            message: "refusing to resolve .onion host without a SOCKS5h proxy (DNS leak protection)".into(),
        });
    }

    let mut stream =
        open_tcp_or_socks5h_with_proxy(&parsed.host, parsed.port, proxy.as_ref(), timeout)?;

    let host_header = if parsed.port == 80 {
        parsed.host.clone()
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: raivo-archive/0.2\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        parsed.path, host_header
    );
    stream.write_all(req.as_bytes()).map_err(|e| ManifestError::Transport {
        transport: trimmed.to_owned(),
        message: format!("HTTP write failed: {e}"),
    })?;
    stream.flush().map_err(|e| ManifestError::Transport {
        transport: trimmed.to_owned(),
        message: format!("HTTP flush failed: {e}"),
    })?;

    let body = read_http_response_body(&mut stream, trimmed)?;
    if body.len() > max_bytes {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: format!("HTTP payload exceeded safety cap of {max_bytes} bytes"),
        });
    }
    Ok(body)
}

/// Downloads arbitrary binary or JSON bytes over `http://` or `https://` using `reqwest`
/// (with automatic redirect following, HTTP/2 pooling, optional `SOCKS5h` proxy, and strict
/// `.onion` DNS-leak protection). Ideal for open-access EPUB/PDF fetches and `index_manifest.json`.
pub fn fetch_url_bytes(
    url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
    accept: Option<&str>,
) -> Result<Vec<u8>, ManifestError> {
    fetch_url_bytes_with_auth(url, socks5_proxy, timeout, max_bytes, accept, None)
}

fn send_get_with_auth_redirects(
    parsed_url: reqwest::Url,
    proxy: Option<&NormalizedProxy>,
    timeout: Duration,
    user_agent: &str,
    accept: Option<&str>,
    basic_auth: Option<(&str, Option<&str>)>,
    transport_label: &str,
) -> Result<reqwest::blocking::Response, ManifestError> {
    if basic_auth.is_none() {
        let client = build_guarded_http_client(transport_label, proxy, timeout, user_agent, true)?;
        let mut req = client.get(parsed_url);
        if let Some(acc) = accept {
            req = req.header(reqwest::header::ACCEPT, acc);
        }
        return req.send().map_err(|e| ManifestError::Transport {
            transport: transport_label.to_owned(),
            message: format!("HTTP request failed: {}", format_reqwest_error(&e)),
        });
    }

    let client = build_guarded_http_client(transport_label, proxy, timeout, user_agent, false)?;
    let initial_url = parsed_url.clone();
    let mut current_url = parsed_url;
    let mut current_auth = basic_auth;

    for hop in 0..=10 {
        let mut req = client.get(current_url.clone());
        if let Some(acc) = accept {
            req = req.header(reqwest::header::ACCEPT, acc);
        }
        if let Some((user, pass)) = current_auth {
            req = req.basic_auth(user, pass);
        }
        let resp = req.send().map_err(|e| ManifestError::Transport {
            transport: transport_label.to_owned(),
            message: format!("HTTP request failed: {}", format_reqwest_error(&e)),
        })?;
        let status = resp.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop == 10 {
                return Err(ManifestError::Transport {
                    transport: transport_label.to_owned(),
                    message: "too many HTTP redirects".into(),
                });
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| ManifestError::Transport {
                    transport: transport_label.to_owned(),
                    message: format!("HTTP redirect {status} missing valid Location header"),
                })?;
            let joined = current_url
                .join(loc)
                .map_err(|e| ManifestError::Transport {
                    transport: transport_label.to_owned(),
                    message: format!("invalid redirect Location '{loc}': {e}"),
                })?;
            let next_url = parse_and_guard_http_url(joined.as_str(), proxy)?;
            if (initial_url.scheme() == "https" || current_url.scheme() == "https")
                && next_url.scheme() == "http"
            {
                return Err(ManifestError::Transport {
                    transport: transport_label.to_owned(),
                    message: "refusing HTTPS-to-HTTP redirect downgrade on authenticated request"
                        .into(),
                });
            }
            if !auth_origin_matches(&initial_url, &next_url) {
                current_auth = None;
            }
            current_url = next_url;
            continue;
        }
        return Ok(resp);
    }

    Err(ManifestError::Transport {
        transport: transport_label.to_owned(),
        message: "too many HTTP redirects".into(),
    })
}

/// Downloads arbitrary binary, JSON, or XML bytes over `http://` or `https://` with optional
/// HTTP Basic Auth credentials (for authenticated OPDS 1.2/2.0 catalogs such as Calibre-Web,
/// Kavita, Komga, or Standard Ebooks Patrons), optional `SOCKS5h` proxy, and `.onion` DNS-leak guard.
pub fn fetch_url_bytes_with_auth(
    url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
    accept: Option<&str>,
    basic_auth: Option<(&str, Option<&str>)>,
) -> Result<Vec<u8>, ManifestError> {
    let trimmed = url.trim();
    let proxy = NormalizedProxy::parse(socks5_proxy, trimmed)?;
    let parsed_url = parse_and_guard_http_url(trimmed, proxy.as_ref())?;
    let resp = send_get_with_auth_redirects(
        parsed_url,
        proxy.as_ref(),
        timeout,
        "raivo-archive/0.5",
        accept,
        basic_auth,
        trimmed,
    )?;
    if !resp.status().is_success() {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: format!("HTTP status {}", resp.status()),
        });
    }

    let mut buf = Vec::new();
    let mut limited = resp.take((max_bytes + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: format!("failed reading HTTP response body: {e}"),
        })?;
    if buf.len() > max_bytes {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: format!("HTTP payload exceeded safety cap of {max_bytes} bytes"),
        });
    }
    Ok(buf)
}

/// Downloads arbitrary binary, JSON, or XML bytes over `http://` or `https://` in `16 KiB`
/// chunks while invoking `on_progress(bytes_downloaded, total_bytes)` for live UI telemetry,
/// pause gating, and instant cancellation (returning `Err(msg)` from the callback aborts cleanly).
pub fn fetch_url_bytes_with_progress(
    url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
    accept: Option<&str>,
    basic_auth: Option<(&str, Option<&str>)>,
    on_progress: &mut dyn FnMut(u64, Option<u64>) -> Result<(), String>,
) -> Result<Vec<u8>, ManifestError> {
    let trimmed = url.trim();
    let proxy = NormalizedProxy::parse(socks5_proxy, trimmed)?;
    let parsed_url = parse_and_guard_http_url(trimmed, proxy.as_ref())?;
    let mut resp = send_get_with_auth_redirects(
        parsed_url,
        proxy.as_ref(),
        timeout,
        "raivo-archive/0.14",
        accept,
        basic_auth,
        trimmed,
    )?;
    if !resp.status().is_success() {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: format!("HTTP status {}", resp.status()),
        });
    }

    let total_len = resp.content_length();
    let mut buf = Vec::with_capacity(
        total_len
            .map(|l| (l as usize).min(max_bytes).min(4 * 1024 * 1024))
            .unwrap_or(0),
    );
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if let Err(cancel_msg) = on_progress(buf.len() as u64, total_len) {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: cancel_msg,
            });
        }
        let n = resp.read(&mut chunk).map_err(|e| ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: format!("failed reading HTTP response body: {e}"),
        })?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("HTTP payload exceeded safety cap of {max_bytes} bytes"),
            });
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    if let Err(cancel_msg) = on_progress(buf.len() as u64, total_len.or(Some(buf.len() as u64))) {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: cancel_msg,
        });
    }
    Ok(buf)
}

/// Downloads an inclusive byte range `[range_start..=range_end_inclusive]` over `http://` or
/// `https://` using HTTP `Range: bytes=...` (RFC 9110) with optional `SOCKS5h` proxy and strict
/// `.onion` DNS-leak protection. Enables 1-piece `.rpk` / container streaming from static mirrors
/// (GitHub Pages, R2, S3, Tor Onion) with zero backend server.
pub fn fetch_url_range_bytes(
    url: &str,
    range_start: u64,
    range_end_inclusive: u64,
    socks5_proxy: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, ManifestError> {
    if range_end_inclusive < range_start {
        return Err(ManifestError::Transport {
            transport: url.trim().to_owned(),
            message: format!(
                "invalid HTTP byte range {range_start}-{range_end_inclusive}"
            ),
        });
    }
    let expected_len = (range_end_inclusive - range_start + 1) as usize;
    if expected_len > max_bytes {
        return Err(ManifestError::Transport {
            transport: url.trim().to_owned(),
            message: format!(
                "requested HTTP byte range ({expected_len} bytes) exceeds cap ({max_bytes} bytes)"
            ),
        });
    }

    let trimmed = url.trim();
    let proxy = NormalizedProxy::parse(socks5_proxy, trimmed)?;
    let parsed_url = parse_and_guard_http_url(trimmed, proxy.as_ref())?;
    let client =
        build_guarded_http_client(trimmed, proxy.as_ref(), timeout, "raivo-archive/0.12", true)?;

    let range_header = format!("bytes={range_start}-{range_end_inclusive}");
    let resp = client
        .get(parsed_url)
        .header(reqwest::header::RANGE, &range_header)
        .send()
        .map_err(|e| ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: format!("HTTP range request failed: {}", format_reqwest_error(&e)),
        })?;

    let status = resp.status();
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let mut buf = Vec::with_capacity(expected_len.min(max_bytes));
        let mut limited = resp.take((max_bytes + 1) as u64);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("failed reading HTTP 206 range body: {e}"),
            })?;
        if buf.len() > max_bytes {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("HTTP 206 payload exceeded safety cap of {max_bytes} bytes"),
            });
        }
        return Ok(buf);
    }

    if status.is_success() {
        // Fallback for static servers that ignore Range and return 200 OK (bounded by safety cap).
        let full_cap = max_bytes.max(32 * 1024 * 1024);
        let mut buf = Vec::new();
        let mut limited = resp.take((full_cap + 1) as u64);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("failed reading HTTP 200 body: {e}"),
            })?;
        if buf.len() > full_cap {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!(
                    "mirror ignored HTTP Range header and exceeded {full_cap}-byte fallback cap"
                ),
            });
        }
        let s = range_start as usize;
        let e_excl = ((range_end_inclusive + 1) as usize).min(buf.len());
        if s >= buf.len() || e_excl <= s {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!(
                    "HTTP 200 body ({} bytes) smaller than requested range {range_start}-{range_end_inclusive}",
                    buf.len()
                ),
            });
        }
        return Ok(buf[s..e_excl].to_vec());
    }

    Err(ManifestError::Transport {
        transport: trimmed.to_owned(),
        message: format!("HTTP status {status} for Range {range_header}"),
    })
}

/// Local/synced filesystem mirror transport (e.g. offline USB, Syncthing, or static web root).
#[derive(Debug, Clone)]
pub struct LocalFileMirrorTransport {
    path: PathBuf,
}

impl LocalFileMirrorTransport {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn publish(&self, manifest: &SignedRootManifest) -> Result<(), ManifestError> {
        manifest.save_json(&self.path)
    }

    pub fn fetch_verified(
        &self,
        policy: &GovernancePolicy,
        min_sequence: Option<u64>,
    ) -> Result<(SignedRootManifest, VerifiedManifestReport), ManifestError> {
        self.fetch_verified_with_rotation(policy, None, min_sequence)
    }

    pub fn fetch_verified_with_rotation(
        &self,
        policy: &GovernancePolicy,
        pending_rotation: Option<&KeyRotationNotice>,
        min_sequence: Option<u64>,
    ) -> Result<(SignedRootManifest, VerifiedManifestReport), ManifestError> {
        let manifest = SignedRootManifest::load_json(&self.path)?;
        let (report, _) = manifest.verify_with_rotation(policy, pending_rotation, min_sequence)?;
        Ok((manifest, report))
    }
}

/// Diagnostic trace entry for each transport queried during multi-transport resolution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportOutcome {
    pub transport: String,
    pub verified: bool,
    pub sequence: Option<u64>,
    pub detail: String,
}

/// Final cryptographically verified outcome from [`MultiTransportResolver::resolve`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiTransportResolution {
    pub curator_id: String,
    pub winning_transport: String,
    pub winning_sequence: u64,
    /// Full verified manifest when available from Nostr / Tor `.onion` / HTTP / file mirror.
    pub manifest: Option<SignedRootManifest>,
    pub manifest_report: Option<VerifiedManifestReport>,
    /// Verified compact `<1000`-byte `BEP 44` DHT pointer when resolved from Mainline DHT.
    pub dht_base_index_bt2: Option<String>,
    pub dht_sequence: Option<u64>,
    pub dht_payload_sha256: Option<String>,
    /// True if Mainline DHT carried a verified pointer with a strictly newer sequence than mirrors.
    pub dht_ahead_of_mirrors: bool,
    pub outcomes: Vec<TransportOutcome>,
}

/// Multi-transport anti-rollback manifest resolver fanning out across:
/// Mainline DHT (`BEP 44`), Nostr relays (`kind: 30078`), Tor `.onion`/HTTP mirrors,
/// and local mirrors — accepting ONLY strictly verified non-rollback results.
#[derive(Default)]
pub struct MultiTransportResolver {
    dht: Option<LibtorrentBep44Transport>,
    nostr_relays: Vec<NostrEnvelopeTransport>,
    http_mirrors: Vec<TorOnionHttpTransport>,
    file_mirrors: Vec<LocalFileMirrorTransport>,
    watermark_path: Option<PathBuf>,
}

impl MultiTransportResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_dht(mut self, dht: LibtorrentBep44Transport) -> Self {
        self.dht = Some(dht);
        self
    }

    pub fn add_nostr_relay(mut self, relay: NostrEnvelopeTransport) -> Self {
        self.nostr_relays.push(relay);
        self
    }

    pub fn add_http_mirror(mut self, mirror: TorOnionHttpTransport) -> Self {
        self.http_mirrors.push(mirror);
        self
    }

    pub fn add_file_mirror(mut self, mirror: LocalFileMirrorTransport) -> Self {
        self.file_mirrors.push(mirror);
        self
    }

    pub fn with_watermark_store(mut self, path: impl Into<PathBuf>) -> Self {
        self.watermark_path = Some(path.into());
        self
    }

    /// Queries all configured transports, enforces `policy` + anti-rollback watermark,
    /// selects the highest cryptographically verified sequence, and advances the watermark store.
    pub fn resolve(
        &self,
        policy: &GovernancePolicy,
        min_sequence: Option<u64>,
    ) -> Result<MultiTransportResolution, ManifestError> {
        self.resolve_with_rotation(policy, None, min_sequence)
    }

    /// Same as [`Self::resolve`], but additionally enforces an irrevocable `pending_rotation`:
    /// - Full manifests at `sequence >= effective_sequence` are verified exclusively against
    ///   `pending_rotation.next_governance`.
    /// - Non-authoritative 1-of-1 `BEP 44` DHT pointers on M-of-N quorums (and retiring-key
    ///   pointers at/after `effective_sequence`) can NEVER win resolution or advance anti-rollback
    ///   watermarks.
    pub fn resolve_with_rotation(
        &self,
        policy: &GovernancePolicy,
        pending_rotation: Option<&KeyRotationNotice>,
        min_sequence: Option<u64>,
    ) -> Result<MultiTransportResolution, ManifestError> {
        let curator_id = policy.canonical_id()?;
        let next_curator_id = pending_rotation
            .map(|r| r.next_governance.canonical_id())
            .transpose()?;
        let mut watermarks = match &self.watermark_path {
            Some(p) => Some(AntiRollbackWatermarkStore::load_or_default(p)?),
            None => None,
        };
        let stored_min = watermarks.as_ref().and_then(|w| {
            let cur = w.min_sequence_for(&curator_id);
            let next = next_curator_id
                .as_deref()
                .and_then(|nid| w.min_sequence_for(nid));
            match (cur, next) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        });
        let effective_min = match (min_sequence, stored_min) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let dht_authoritative = policy.bep44_is_authoritative()?;

        let mut outcomes = Vec::new();
        let mut best_manifest: Option<(String, SignedRootManifest, VerifiedManifestReport)> = None;
        let mut authoritative_dht: Option<CompactDhtPointer> = None;
        let mut advisory_dht: Option<CompactDhtPointer> = None;

        // 1. Primary: Mainline DHT BEP 44 / PKARR
        if let Some(ref dht) = self.dht {
            match dht.resolve_verified(policy, effective_min) {
                Ok(Some((ptr, _))) => {
                    if let Some(rot) = pending_rotation {
                        if ptr.sequence >= rot.effective_sequence {
                            outcomes.push(TransportOutcome {
                                transport: "bep44-dht".into(),
                                verified: false,
                                sequence: Some(ptr.sequence),
                                detail: format!(
                                    "ignored superseded retiring-key BEP 44 pointer at seq {} >= key rotation effective_sequence {}",
                                    ptr.sequence, rot.effective_sequence
                                ),
                            });
                        } else if !dht_authoritative {
                            outcomes.push(TransportOutcome {
                                transport: "bep44-dht".into(),
                                verified: false,
                                sequence: Some(ptr.sequence),
                                detail: format!(
                                    "advisory 1-of-1 BEP 44 pointer cannot satisfy {}-of-N quorum or advance anti-rollback watermark",
                                    policy.required_threshold()
                                ),
                            });
                            advisory_dht = Some(ptr);
                        } else {
                            outcomes.push(TransportOutcome {
                                transport: "bep44-dht".into(),
                                verified: true,
                                sequence: Some(ptr.sequence),
                                detail: format!(
                                    "verified BEP 44 pointer (base={})",
                                    ptr.base_index_bt2_uri()
                                ),
                            });
                            authoritative_dht = Some(ptr);
                        }
                    } else if !dht_authoritative {
                        outcomes.push(TransportOutcome {
                            transport: "bep44-dht".into(),
                            verified: false,
                            sequence: Some(ptr.sequence),
                            detail: format!(
                                "advisory 1-of-1 BEP 44 pointer cannot satisfy {}-of-N quorum or advance anti-rollback watermark",
                                policy.required_threshold()
                            ),
                        });
                        advisory_dht = Some(ptr);
                    } else {
                        outcomes.push(TransportOutcome {
                            transport: "bep44-dht".into(),
                            verified: true,
                            sequence: Some(ptr.sequence),
                            detail: format!(
                                "verified BEP 44 pointer (base={})",
                                ptr.base_index_bt2_uri()
                            ),
                        });
                        authoritative_dht = Some(ptr);
                    }
                }
                Ok(None) => {
                    outcomes.push(TransportOutcome {
                        transport: "bep44-dht".into(),
                        verified: false,
                        sequence: None,
                        detail: "not found on DHT".into(),
                    });
                }
                Err(err) => {
                    outcomes.push(TransportOutcome {
                        transport: "bep44-dht".into(),
                        verified: false,
                        sequence: None,
                        detail: err.to_string(),
                    });
                }
            }
        }

        // 2. Secondary: Nostr relays (kind: 30078)
        for relay in &self.nostr_relays {
            let label = format!("nostr:{}", relay.relay_url());
            match relay.fetch_latest_verified_with_rotation(
                policy,
                pending_rotation,
                effective_min,
            ) {
                Ok(Some((m, rep))) => {
                    outcomes.push(TransportOutcome {
                        transport: label.clone(),
                        verified: true,
                        sequence: Some(rep.sequence),
                        detail: format!(
                            "verified {} signer(s), payload={}",
                            rep.valid_signers.len(),
                            &rep.payload_sha256_hex[..16]
                        ),
                    });
                    consider_best(&mut best_manifest, label, m, rep);
                }
                Ok(None) => {
                    outcomes.push(TransportOutcome {
                        transport: label,
                        verified: false,
                        sequence: None,
                        detail: "no verified non-rollback manifest found on relay".into(),
                    });
                }
                Err(err) => {
                    outcomes.push(TransportOutcome {
                        transport: label,
                        verified: false,
                        sequence: None,
                        detail: err.to_string(),
                    });
                }
            }
        }

        // 3. Secondary: Tor .onion (SOCKS5h) / HTTP mirrors
        for mirror in &self.http_mirrors {
            let label = format!("http:{}", mirror.url());
            match mirror.fetch_verified_with_rotation(policy, pending_rotation, effective_min) {
                Ok((m, rep)) => {
                    outcomes.push(TransportOutcome {
                        transport: label.clone(),
                        verified: true,
                        sequence: Some(rep.sequence),
                        detail: format!(
                            "verified {} signer(s), payload={}",
                            rep.valid_signers.len(),
                            &rep.payload_sha256_hex[..16]
                        ),
                    });
                    consider_best(&mut best_manifest, label, m, rep);
                }
                Err(err) => {
                    outcomes.push(TransportOutcome {
                        transport: label,
                        verified: false,
                        sequence: None,
                        detail: err.to_string(),
                    });
                }
            }
        }

        // 4. Local/synced file mirrors
        for mirror in &self.file_mirrors {
            let label = format!("file:{}", mirror.path().display());
            match mirror.fetch_verified_with_rotation(policy, pending_rotation, effective_min) {
                Ok((m, rep)) => {
                    outcomes.push(TransportOutcome {
                        transport: label.clone(),
                        verified: true,
                        sequence: Some(rep.sequence),
                        detail: format!(
                            "verified {} signer(s), payload={}",
                            rep.valid_signers.len(),
                            &rep.payload_sha256_hex[..16]
                        ),
                    });
                    consider_best(&mut best_manifest, label, m, rep);
                }
                Err(err) => {
                    outcomes.push(TransportOutcome {
                        transport: label,
                        verified: false,
                        sequence: None,
                        detail: err.to_string(),
                    });
                }
            }
        }

        let (
            winning_transport,
            winning_sequence,
            manifest,
            manifest_report,
            exposed_dht,
            dht_ahead,
        ) = match (best_manifest, authoritative_dht) {
            (Some((t, m, rep)), Some(ptr)) => {
                if ptr.sequence > rep.sequence {
                    ("bep44-dht".to_owned(), ptr.sequence, Some(m), Some(rep), Some(ptr), true)
                } else {
                    (t, rep.sequence, Some(m), Some(rep), Some(ptr), false)
                }
            }
            (Some((t, m, rep)), None) => {
                // Only expose an advisory non-authoritative DHT pointer if it matches the
                // quorum-verified manifest verbatim (same sequence and payload SHA-256).
                let matching_advisory = advisory_dht.filter(|ptr| {
                    ptr.sequence == rep.sequence
                        && ptr.manifest_payload_sha256_hex() == rep.payload_sha256_hex
                });
                (t, rep.sequence, Some(m), Some(rep), matching_advisory, false)
            }
            (None, Some(ptr)) => ("bep44-dht".to_owned(), ptr.sequence, None, None, Some(ptr), true),
            (None, None) => return Err(ManifestError::Unresolvable),
        };

        let winning_curator_id = manifest_report
            .as_ref()
            .map(|r| r.curator_id.clone())
            .unwrap_or_else(|| curator_id.clone());

        if let (Some(ref mut wm), Some(ref path)) = (&mut watermarks, &self.watermark_path) {
            wm.advance(&curator_id, winning_sequence)?;
            if winning_curator_id != curator_id {
                wm.advance(&winning_curator_id, winning_sequence)?;
            }
            wm.save_atomic(path)?;
        }

        Ok(MultiTransportResolution {
            curator_id: winning_curator_id,
            winning_transport,
            winning_sequence,
            manifest,
            manifest_report,
            dht_base_index_bt2: exposed_dht.as_ref().map(CompactDhtPointer::base_index_bt2_uri),
            dht_sequence: exposed_dht.as_ref().map(|p| p.sequence),
            dht_payload_sha256: exposed_dht
                .as_ref()
                .map(CompactDhtPointer::manifest_payload_sha256_hex),
            dht_ahead_of_mirrors: dht_ahead,
            outcomes,
        })
    }
}

fn consider_best(
    best: &mut Option<(String, SignedRootManifest, VerifiedManifestReport)>,
    transport: String,
    manifest: SignedRootManifest,
    report: VerifiedManifestReport,
) {
    let replace = match best {
        None => true,
        Some((_, _, prev)) => report.sequence > prev.sequence,
    };
    if replace {
        *best = Some((transport, manifest, report));
    }
}

// ============================================================================
// Internal URL, RFC 1928 SOCKS5h (ATYP=0x03), HTTP/1.1, & RFC 6455 WebSocket
// ============================================================================

#[derive(Debug, Clone)]
struct ParsedUrl {
    host: String,
    port: u16,
    path: String,
}

impl ParsedUrl {
    fn parse(raw: &str, expected_scheme: &str) -> Result<Self, ManifestError> {
        let trimmed = raw.trim();
        if trimmed.contains('\\') {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: "URL must not contain backslashes".into(),
            });
        }
        let parsed = reqwest::Url::parse(trimmed).map_err(|e| ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: format!("invalid URL: {e}"),
        })?;
        if !parsed.scheme().eq_ignore_ascii_case(expected_scheme) {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("expected '{expected_scheme}://' URL scheme"),
            });
        }
        let host = parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: "empty host in URL".into(),
            })?
            .to_owned();
        let port = parsed.port_or_known_default().unwrap_or(match expected_scheme {
            "https" | "wss" => 443,
            _ => 80,
        });
        let mut path = parsed.path().to_owned();
        if path.is_empty() {
            path.push('/');
        }
        if let Some(q) = parsed.query() {
            path.push('?');
            path.push_str(q);
        }
        Ok(Self { host, port, path })
    }
}

fn connect_tcp_with_timeout(
    addr_spec: &str,
    timeout: Duration,
) -> Result<TcpStream, ManifestError> {
    let addrs: Vec<_> = addr_spec
        .to_socket_addrs()
        .map_err(|e| ManifestError::Transport {
            transport: addr_spec.to_owned(),
            message: format!("DNS/address resolution failed: {e}"),
        })?
        .collect();
    if addrs.is_empty() {
        return Err(ManifestError::Transport {
            transport: addr_spec.to_owned(),
            message: "host resolved to zero socket addresses".into(),
        });
    }
    let mut last_err = None;
    for sa in addrs {
        match TcpStream::connect_timeout(&sa, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(ManifestError::Transport {
        transport: addr_spec.to_owned(),
        message: format!(
            "TCP connect failed: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unreachable".into())
        ),
    })
}

/// Opens a TCP connection either directly or via an RFC 1928 `SOCKS5h` proxy (`ATYP = 0x03`,
/// remote hostname resolution so `.onion` addresses never touch local DNS).
#[cfg(test)]
fn open_tcp_or_socks5h(
    target_host: &str,
    target_port: u16,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<TcpStream, ManifestError> {
    let normalized = NormalizedProxy::parse(socks5_proxy, target_host)?;
    open_tcp_or_socks5h_with_proxy(target_host, target_port, normalized.as_ref(), timeout)
}

fn open_tcp_or_socks5h_with_proxy(
    target_host: &str,
    target_port: u16,
    normalized: Option<&NormalizedProxy>,
    timeout: Duration,
) -> Result<TcpStream, ManifestError> {
    let (raw_proxy, socks5_auth) = match normalized {
        None => (None, None),
        Some(p) if p.is_socks5h => {
            if let Some(ref addr) = p.raw_socks5_addr {
                (Some(addr.as_str()), p.socks5_auth.as_ref())
            } else {
                return Err(ManifestError::Transport {
                    transport: target_host.to_owned(),
                    message: "SOCKS5h proxy URL is missing an explicit port".into(),
                });
            }
        }
        Some(_) => {
            return Err(ManifestError::Transport {
                transport: target_host.to_owned(),
                message: "refusing non-SOCKS5h proxy for raw TCP/WebSocket tunnel (DNS leak protection)"
                    .into(),
            });
        }
    };
    if is_onion_host(target_host) && raw_proxy.is_none() {
        return Err(ManifestError::Transport {
            transport: target_host.to_owned(),
            message: "refusing to resolve .onion host without a SOCKS5h proxy (DNS leak protection)"
                .into(),
        });
    }
    match raw_proxy {
        None => {
            let addr_spec = format!("{target_host}:{target_port}");
            let stream = connect_tcp_with_timeout(&addr_spec, timeout)?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            Ok(stream)
        }
        Some(proxy_addr) => {
            let mut stream =
                connect_tcp_with_timeout(proxy_addr, timeout).map_err(|e| ManifestError::Transport {
                    transport: format!("socks5h://{proxy_addr}"),
                    message: format!("failed to connect to SOCKS5h proxy: {e}"),
                })?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;

            // 1. SOCKS5 greeting: offer NO_AUTH (0x00) and USERNAME/PASSWORD (0x02) when auth is configured.
            let greeting: &[u8] = if socks5_auth.is_some() {
                &[0x05, 0x02, 0x00, 0x02]
            } else {
                &[0x05, 0x01, 0x00]
            };
            stream.write_all(greeting)?;
            let mut resp = [0u8; 2];
            stream.read_exact(&mut resp)?;
            if resp[0] != 0x05 {
                return Err(ManifestError::Transport {
                    transport: format!("socks5h://{proxy_addr}"),
                    message: format!("SOCKS5h proxy returned invalid version 0x{:02x}", resp[0]),
                });
            }
            match resp[1] {
                0x00 => {}
                0x02 => {
                    let Some((user, pass)) = socks5_auth else {
                        return Err(ManifestError::Transport {
                            transport: format!("socks5h://{proxy_addr}"),
                            message: "SOCKS5h proxy requires username/password authentication"
                                .into(),
                        });
                    };
                    let u_bytes = user.as_bytes();
                    let p_bytes = pass.as_bytes();
                    if u_bytes.len() > 255 || p_bytes.len() > 255 {
                        return Err(ManifestError::Transport {
                            transport: format!("socks5h://{proxy_addr}"),
                            message: "SOCKS5h username or password exceeds 255-byte RFC 1929 limit"
                                .into(),
                        });
                    }
                    let mut auth_pkt = Vec::with_capacity(3 + u_bytes.len() + p_bytes.len());
                    auth_pkt.push(0x01);
                    auth_pkt.push(u_bytes.len() as u8);
                    auth_pkt.extend_from_slice(u_bytes);
                    auth_pkt.push(p_bytes.len() as u8);
                    auth_pkt.extend_from_slice(p_bytes);
                    stream.write_all(&auth_pkt)?;
                    let mut auth_resp = [0u8; 2];
                    stream.read_exact(&mut auth_resp)?;
                    if auth_resp[0] != 0x01 || auth_resp[1] != 0x00 {
                        return Err(ManifestError::Transport {
                            transport: format!("socks5h://{proxy_addr}"),
                            message: format!(
                                "SOCKS5h proxy rejected credentials (status 0x{:02x})",
                                auth_resp[1]
                            ),
                        });
                    }
                }
                method => {
                    return Err(ManifestError::Transport {
                        transport: format!("socks5h://{proxy_addr}"),
                        message: format!(
                            "SOCKS5h proxy selected unacceptable auth method 0x{method:02x}"
                        ),
                    });
                }
            }

            // 2. CONNECT with ATYP=0x03 (DOMAINNAME) -> remote DNS inside Tor/arti!
            let host_bytes = target_host.as_bytes();
            if host_bytes.len() > 255 {
                return Err(ManifestError::Transport {
                    transport: target_host.to_owned(),
                    message: "hostname exceeds SOCKS5 255-byte limit".into(),
                });
            }
            let mut req = Vec::with_capacity(7 + host_bytes.len());
            req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
            req.extend_from_slice(host_bytes);
            req.extend_from_slice(&target_port.to_be_bytes());
            stream.write_all(&req)?;

            let mut head = [0u8; 4];
            stream.read_exact(&mut head)?;
            if head[0] != 0x05 || head[1] != 0x00 {
                return Err(ManifestError::Transport {
                    transport: format!("socks5h://{proxy_addr}->{target_host}:{target_port}"),
                    message: format!("SOCKS5h CONNECT failed with reply code 0x{:02x}", head[1]),
                });
            }
            // Drain BND.ADDR + BND.PORT per RFC 1928 section 6
            match head[3] {
                0x01 => {
                    let mut skip = [0u8; 6];
                    stream.read_exact(&mut skip)?;
                }
                0x03 => {
                    let mut len = [0u8; 1];
                    stream.read_exact(&mut len)?;
                    let mut skip = vec![0u8; usize::from(len[0]) + 2];
                    stream.read_exact(&mut skip)?;
                }
                0x04 => {
                    let mut skip = [0u8; 18];
                    stream.read_exact(&mut skip)?;
                }
                atyp => {
                    return Err(ManifestError::Transport {
                        transport: format!("socks5h://{proxy_addr}"),
                        message: format!("unknown SOCKS5 ATYP 0x{atyp:02x} in reply"),
                    });
                }
            }
            Ok(stream)
        }
    }
}

fn read_http_response_body(stream: &mut TcpStream, label: &str) -> Result<Vec<u8>, ManifestError> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| ManifestError::Transport {
            transport: label.to_owned(),
            message: format!("malformed HTTP status line: '{}'", status_line.trim()),
        })?;
    if status_code != 200 {
        return Err(ManifestError::Transport {
            transport: label.to_owned(),
            message: format!("HTTP mirror returned status {status_code}"),
        });
    }

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k_low = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            if k_low == "content-length" {
                content_length = v_trim.parse::<usize>().ok();
            } else if k_low == "transfer-encoding"
                && v_trim.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    if chunked {
        let mut body = Vec::new();
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line)?;
            let hex_size = size_line.split(';').next().unwrap_or("").trim();
            let chunk_len = usize::from_str_radix(hex_size, 16).map_err(|e| {
                ManifestError::Transport {
                    transport: label.to_owned(),
                    message: format!("invalid HTTP chunk size '{hex_size}': {e}"),
                }
            })?;
            if chunk_len == 0 {
                break;
            }
            if body.len().saturating_add(chunk_len) > MAX_MANIFEST_DOWNLOAD_BYTES {
                return Err(ManifestError::Transport {
                    transport: label.to_owned(),
                    message: "HTTP manifest exceeds maximum allowed size".into(),
                });
            }
            let start = body.len();
            body.resize(start + chunk_len, 0);
            reader.read_exact(&mut body[start..])?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
        return Ok(body);
    }

    if let Some(cl) = content_length {
        if cl > MAX_MANIFEST_DOWNLOAD_BYTES {
            return Err(ManifestError::Transport {
                transport: label.to_owned(),
                message: format!("HTTP Content-Length {cl} exceeds limit"),
            });
        }
        let mut body = vec![0u8; cl];
        reader.read_exact(&mut body)?;
        return Ok(body);
    }

    let mut body = Vec::new();
    let mut limited = reader.take((MAX_MANIFEST_DOWNLOAD_BYTES + 1) as u64);
    limited.read_to_end(&mut body)?;
    if body.len() > MAX_MANIFEST_DOWNLOAD_BYTES {
        return Err(ManifestError::Transport {
            transport: label.to_owned(),
            message: "HTTP manifest exceeds maximum allowed size".into(),
        });
    }
    Ok(body)
}

enum WsStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

/// Minimal, strict RFC 6455 WebSocket client (`ws://` and `wss://`, direct or via `SOCKS5h`)
/// for Nostr relay communication, including fragmented message reassembly.
pub(crate) struct WsClient {
    reader: BufReader<WsStream>,
    url: String,
}

impl WsClient {
    pub(crate) fn connect(
        url: &str,
        socks5_proxy: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, ManifestError> {
        let trimmed = url.trim();
        let trimmed_low = trimmed.to_ascii_lowercase();
        let (use_tls, parsed) = if trimmed_low.starts_with("wss://") {
            (true, ParsedUrl::parse(trimmed, "wss")?)
        } else if trimmed_low.starts_with("ws://") {
            (false, ParsedUrl::parse(trimmed, "ws")?)
        } else {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: "expected 'ws://' or 'wss://' URL scheme".into(),
            });
        };
        let proxy = NormalizedProxy::parse(socks5_proxy, trimmed)?;
        if is_onion_host(&parsed.host) && !proxy.as_ref().is_some_and(|p| p.is_socks5h) {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: "refusing to connect to .onion WebSocket without a SOCKS5h proxy (DNS leak protection)".into(),
            });
        }
        let tcp =
            open_tcp_or_socks5h_with_proxy(&parsed.host, parsed.port, proxy.as_ref(), timeout)?;
        let mut stream = if use_tls {
            let connector = TlsConnector::new().map_err(|e| ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("TLS initialization failed: {e}"),
            })?;
            let tls_host = parsed.host.trim_start_matches('[').trim_end_matches(']');
            let tls = connector
                .connect(tls_host, tcp)
                .map_err(|e| ManifestError::Transport {
                    transport: trimmed.to_owned(),
                    message: format!("TLS handshake failed: {e}"),
                })?;
            WsStream::Tls(Box::new(tls))
        } else {
            WsStream::Plain(tcp)
        };

        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|e| ManifestError::Rng(e.to_string()))?;
        let ws_key = base64::engine::general_purpose::STANDARD.encode(nonce);

        let default_port = if use_tls { 443 } else { 80 };
        let host_header = if parsed.port == default_port {
            parsed.host.clone()
        } else {
            format!("{}:{}", parsed.host, parsed.port)
        };
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: RaivoArchive/0.6\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            parsed.path, host_header, ws_key
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status)?;
        if !status.contains(" 101 ") {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: format!("WebSocket upgrade failed: {}", status.trim()),
            });
        }

        let mut accept_header: Option<String> = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                    accept_header = Some(v.trim().to_owned());
                }
            }
        }

        let expected_accept = compute_ws_accept(&ws_key);
        if accept_header.as_deref() != Some(expected_accept.as_str()) {
            return Err(ManifestError::Transport {
                transport: trimmed.to_owned(),
                message: "invalid Sec-WebSocket-Accept digest from relay".into(),
            });
        }

        Ok(Self {
            reader,
            url: trimmed.to_owned(),
        })
    }

    pub(crate) fn send_text(&mut self, payload: &str) -> Result<(), ManifestError> {
        self.send_frame(0x1, payload.as_bytes())
    }

    pub(crate) fn send_close(&mut self) -> Result<(), ManifestError> {
        self.send_frame(0x8, &[])
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), ManifestError> {
        let mut mask = [0u8; 4];
        getrandom::fill(&mut mask).map_err(|e| ManifestError::Rng(e.to_string()))?;

        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0f)); // FIN=1
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }

        let stream = self.reader.get_mut();
        stream.write_all(&frame)?;
        stream.flush()?;
        Ok(())
    }

    pub(crate) fn read_text(&mut self) -> Result<Option<String>, ManifestError> {
        let mut assembled: Vec<u8> = Vec::new();
        let mut in_text_fragment = false;
        loop {
            let mut h2 = [0u8; 2];
            match self.reader.read_exact(&mut h2) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(ManifestError::Io(e)),
            }
            let fin = (h2[0] & 0x80) != 0;
            let opcode = h2[0] & 0x0f;
            let masked = (h2[1] & 0x80) != 0;
            let len_code = h2[1] & 0x7f;
            let payload_len: usize = match len_code {
                0..=125 => usize::from(len_code),
                126 => {
                    let mut b = [0u8; 2];
                    self.reader.read_exact(&mut b)?;
                    usize::from(u16::from_be_bytes(b))
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.reader.read_exact(&mut b)?;
                    u64::from_be_bytes(b) as usize
                }
                _ => unreachable!(),
            };
            if payload_len > MAX_MANIFEST_DOWNLOAD_BYTES
                || assembled.len().saturating_add(payload_len) > MAX_MANIFEST_DOWNLOAD_BYTES
            {
                return Err(ManifestError::Transport {
                    transport: self.url.clone(),
                    message: "WebSocket frame exceeds maximum allowed size".into(),
                });
            }
            let mask_key = if masked {
                let mut m = [0u8; 4];
                self.reader.read_exact(&mut m)?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len];
            self.reader.read_exact(&mut payload)?;
            if let Some(m) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }

            match opcode {
                0x1 => {
                    if fin {
                        let text = String::from_utf8(payload).map_err(|e| ManifestError::Transport {
                            transport: self.url.clone(),
                            message: format!("non-UTF-8 WebSocket text frame: {e}"),
                        })?;
                        return Ok(Some(text));
                    } else {
                        assembled.clear();
                        assembled.extend_from_slice(&payload);
                        in_text_fragment = true;
                    }
                }
                0x0 if in_text_fragment => {
                    assembled.extend_from_slice(&payload);
                    if fin {
                        let text = String::from_utf8(std::mem::take(&mut assembled)).map_err(
                            |e| ManifestError::Transport {
                                transport: self.url.clone(),
                                message: format!("non-UTF-8 fragmented WebSocket text frame: {e}"),
                            },
                        )?;
                        return Ok(Some(text));
                    }
                }
                0x8 => return Ok(None), // Close
                0x9 => {
                    // Ping -> reply with Pong (allowed mid-fragmentation per RFC 6455)
                    self.send_frame(0xA, &payload)?;
                }
                _ => continue,
            }
        }
    }
}

/// Computes RFC 6455 `Sec-WebSocket-Accept = Base64(SHA-1(key + GUID))`.
pub(crate) fn compute_ws_accept(sec_websocket_key: &str) -> String {
    let mut sha1 = Sha1::new();
    sha1.update(sec_websocket_key.as_bytes());
    sha1.update(WS_ACCEPT_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha1.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DeltaPointer, RootManifestPayload, MANIFEST_SCHEMA_VERSION};
    use libtorrent_bridge::loopback_dht_session_config;
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::thread;
    use tempfile::tempdir;

    fn make_manifest(
        curator_pubkey: String,
        sequence: u64,
        base_fill: u8,
        signers: &[&CuratorKeypair],
    ) -> SignedRootManifest {
        let payload = RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey,
            curator_name: "Open Science Collective".into(),
            sequence,
            timestamp: 1_797_724_800 + sequence,
            base_index_bt2: format!("btmh:1220{}", hex::encode([base_fill; 32])),
            base_manifest_sha256: hex::encode([base_fill.wrapping_add(1); 32]),
            delta_segments: vec![DeltaPointer {
                shard_id: format!("delta-{sequence}"),
                bt2_infohash: format!("btmh:1220{}", hex::encode([base_fill.wrapping_add(2); 32])),
                manifest_sha256: hex::encode([base_fill.wrapping_add(3); 32]),
                published_at: 1_797_724_800 + sequence,
                description: None,
            }],
            offline_sqlite_bt2: None,
            bootstrap_relays: vec!["onion:testlibrary.onion/manifest.json".into()],
            key_rotation: None,
            recommended_curators: vec![],
            codec_artifacts: vec![],
        };
        let mut m = SignedRootManifest::sign_new(payload, signers[0]).unwrap();
        for kp in &signers[1..] {
            m.co_sign(kp).unwrap();
        }
        m
    }

    /// Real 4-node live loopback `libtorrent-rasterbar` 2.0 `BEP 44` DHT mesh test!
    /// Proves that:
    /// 1. Our Rust `ed25519-dalek` BEP 44 signature is cryptographically accepted by
    ///    real C++ `libtorrent-rasterbar` DHT nodes over UDP KRPC (`dht_nodes_stored >= 1`).
    /// 2. An independent DHT node resolves the `<1000`-byte pointer by public key + salt,
    ///    strictly verifies the Ed25519 signature in Rust, and sees monotonic updates (`seq 1 -> 2`).
    #[test]
    fn live_loopback_libtorrent_bep44_dht_mesh_publish_resolve_and_update() {
        let cfg = loopback_dht_session_config();
        let nodes: Vec<Arc<LibtorrentSession>> = (0..4)
            .map(|_| Arc::new(LibtorrentSession::new(&cfg).unwrap()))
            .collect();
        let ports: Vec<u16> = nodes.iter().map(|n| n.listen_port()).collect();

        // Cross-seed all 4 nodes into a live localhost Kademlia routing mesh
        for (i, node) in nodes.iter().enumerate() {
            for (j, &p) in ports.iter().enumerate() {
                if i != j {
                    node.add_dht_node("127.0.0.1", p).unwrap();
                }
            }
        }
        // Allow UDP KRPC ping/find_node routing table bootstrap on loopback
        thread::sleep(Duration::from_millis(800));

        let curator = CuratorKeypair::generate().unwrap();
        let policy = GovernancePolicy::single_key(&curator.public_key_bytes());
        let manifest_v1 = make_manifest(curator.ed25519_uri(), 1, 0xaa, &[&curator]);

        let publisher = LibtorrentBep44Transport::with_default_salt(
            Arc::clone(&nodes[0]),
            Duration::from_secs(10),
        );
        let pub_rep = publisher.publish(&curator, &manifest_v1, None).unwrap();
        assert!(
            pub_rep.bencoded_bytes <= 1000,
            "BEP 44 payload must be <= 1000 bytes"
        );
        assert!(
            pub_rep.dht_nodes_stored >= 1,
            "expected >= 1 live loopback libtorrent DHT node to verify & store BEP 44 item, got {}",
            pub_rep.dht_nodes_stored
        );

        let reader = LibtorrentBep44Transport::with_default_salt(
            Arc::clone(&nodes[3]),
            Duration::from_secs(10),
        );
        let (ptr_v1, _) = reader
            .resolve_verified(&policy, Some(1))
            .unwrap()
            .expect("node 3 must resolve BEP 44 pointer from loopback DHT mesh");
        assert_eq!(ptr_v1.sequence, 1);
        assert!(ptr_v1.matches_manifest(&manifest_v1).unwrap());

        // Publish monotonic update seq=2 on Node 0 and resolve from Node 2
        let manifest_v2 = make_manifest(curator.ed25519_uri(), 2, 0xbb, &[&curator]);
        let pub_rep2 = publisher.publish(&curator, &manifest_v2, None).unwrap();
        assert!(pub_rep2.dht_nodes_stored >= 1);

        let reader2 = LibtorrentBep44Transport::with_default_salt(
            Arc::clone(&nodes[2]),
            Duration::from_secs(10),
        );
        let (ptr_v2, _) = reader2
            .resolve_verified(&policy, Some(2))
            .unwrap()
            .expect("node 2 must resolve updated BEP 44 seq=2 pointer");
        assert_eq!(ptr_v2.sequence, 2);
        assert!(ptr_v2.matches_manifest(&manifest_v2).unwrap());
    }

    /// Embedded real RFC 6455 WebSocket Nostr relay used for deterministic loopback tests.
    fn spawn_local_nostr_relay(initial_events: Vec<NostrManifestEvent>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let store = Arc::new(Mutex::new(initial_events));

        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let store = Arc::clone(&store);
                thread::spawn(move || {
                    let _ = handle_test_ws_relay_conn(conn, store);
                });
            }
        });
        format!("ws://127.0.0.1:{}/", addr.port())
    }

    fn handle_test_ws_relay_conn(
        stream: TcpStream,
        store: Arc<Mutex<Vec<NostrManifestEvent>>>,
    ) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream);
        let mut ws_key = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                    ws_key = v.trim().to_owned();
                }
            }
        }
        let accept = compute_ws_accept(&ws_key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        reader.get_mut().write_all(resp.as_bytes())?;
        reader.get_mut().flush()?;

        loop {
            let mut h2 = [0u8; 2];
            if reader.read_exact(&mut h2).is_err() {
                break;
            }
            let opcode = h2[0] & 0x0f;
            if opcode == 0x8 {
                break;
            }
            let masked = (h2[1] & 0x80) != 0;
            let len = match h2[1] & 0x7f {
                l @ 0..=125 => usize::from(l),
                126 => {
                    let mut b = [0u8; 2];
                    reader.read_exact(&mut b)?;
                    usize::from(u16::from_be_bytes(b))
                }
                127 => {
                    let mut b = [0u8; 8];
                    reader.read_exact(&mut b)?;
                    u64::from_be_bytes(b) as usize
                }
                _ => unreachable!(),
            };
            let mask = if masked {
                let mut m = [0u8; 4];
                reader.read_exact(&mut m)?;
                Some(m)
            } else {
                None
            };
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf)?;
            if let Some(m) = mask {
                for (i, b) in buf.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            if opcode != 0x1 {
                continue;
            }
            let Ok(arr) = serde_json::from_slice::<Vec<serde_json::Value>>(&buf) else {
                continue;
            };
            match arr.first().and_then(|v| v.as_str()) {
                Some("EVENT") => {
                    if let Some(ev_val) = arr.get(1) {
                        if let Ok(ev) =
                            serde_json::from_value::<NostrManifestEvent>(ev_val.clone())
                        {
                            let id = ev.id.clone();
                            store.lock().unwrap().push(ev);
                            let ok_msg = serde_json::json!(["OK", id, true, "stored"]).to_string();
                            write_unmasked_ws_text(reader.get_mut(), &ok_msg)?;
                        }
                    }
                }
                Some("REQ") => {
                    let sub = arr
                        .get(1)
                        .and_then(|v| v.as_str())
                        .unwrap_or("sub")
                        .to_owned();
                    let d_filter = arr
                        .get(2)
                        .and_then(|f| f.get("#d"))
                        .and_then(|a| a.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    let events = store.lock().unwrap().clone();
                    for ev in events {
                        let matches_d = match &d_filter {
                            None => true,
                            Some(want) => ev.tags.iter().any(|t| {
                                t.first().map(String::as_str) == Some("d")
                                    && t.get(1).map(String::as_str) == Some(want.as_str())
                            }),
                        };
                        if matches_d {
                            let ev_msg = serde_json::json!(["EVENT", sub, ev]).to_string();
                            write_unmasked_ws_text(reader.get_mut(), &ev_msg)?;
                        }
                    }
                    let eose = serde_json::json!(["EOSE", sub]).to_string();
                    write_unmasked_ws_text(reader.get_mut(), &eose)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn write_unmasked_ws_text(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
        let bytes = text.as_bytes();
        let mut frame = Vec::with_capacity(10 + bytes.len());
        frame.push(0x81);
        if bytes.len() < 126 {
            frame.push(bytes.len() as u8);
        } else if bytes.len() <= u16::MAX as usize {
            frame.push(126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(bytes);
        stream.write_all(&frame)?;
        stream.flush()
    }

    #[test]
    fn nostr_ws_relay_publish_resolve_ignores_forged_and_rolled_back_events() {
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
        let cid = policy.canonical_id().unwrap();

        // Pre-populate relay with (a) stale seq=2 manifest and (b) forged seq=999 manifest
        let stale = make_manifest(cid.clone(), 2, 0x10, &[&k1, &k2]);
        let forged = make_manifest(cid.clone(), 999, 0xff, &[&rogue, &k1]);
        let ev_stale = NostrManifestEvent::wrap_manifest(&cid, &k1, &stale).unwrap();
        let ev_forged = NostrManifestEvent::wrap_manifest(&cid, &rogue, &forged).unwrap();

        let relay_url = spawn_local_nostr_relay(vec![ev_stale, ev_forged]);
        let transport = NostrEnvelopeTransport::new(&relay_url, Duration::from_secs(5));

        // Publish genuine 2-of-3 quorum manifest at seq=5
        let genuine = make_manifest(cid.clone(), 5, 0x55, &[&k1, &k3]);
        let ev_genuine = NostrManifestEvent::wrap_manifest(&cid, &k1, &genuine).unwrap();
        transport.publish_event(&ev_genuine).unwrap();

        // Client with watermark min_sequence=4 MUST ignore seq=2 (rollback) & seq=999 (rogue)
        // and return the genuine seq=5 manifest!
        let (resolved, report) = transport
            .fetch_latest_verified(&policy, Some(4))
            .unwrap()
            .expect("expected verified seq=5 manifest from Nostr relay");
        assert_eq!(report.sequence, 5);
        assert_eq!(resolved, genuine);
    }

    #[test]
    fn tor_socks5h_onion_tunnel_prevents_dns_leak_and_resolves_manifest() {
        let curator = CuratorKeypair::generate().unwrap();
        let policy = GovernancePolicy::single_key(&curator.public_key_bytes());
        let manifest = make_manifest(curator.ed25519_uri(), 14, 0x77, &[&curator]);
        let body = serde_json::to_vec(&manifest).unwrap();

        // Direct clearnet fetch of `.onion` MUST be refused immediately!
        let direct_onion = TorOnionHttpTransport::direct_http(
            "http://dlibtest77777777777777777777777777777777777777777777ad.onion/manifest.json",
            Duration::from_secs(2),
        );
        let err = direct_onion.fetch_verified(&policy, None).unwrap_err();
        assert!(err.to_string().contains("DNS leak protection"));

        // 1. Spawn local HTTP origin serving the signed manifest
        let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let body_clone = body.clone();
        thread::spawn(move || {
            if let Ok((mut s, _)) = http_listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = s.read(&mut req_buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body_clone.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.write_all(&body_clone);
                let _ = s.flush();
            }
        });

        // 2. Spawn embedded RFC 1928 SOCKS5h proxy asserting ATYP=0x03 (.onion hostname!)
        let socks_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        let observed_host = Arc::new(Mutex::new(String::new()));
        let observed_host_clone = Arc::clone(&observed_host);
        thread::spawn(move || {
            if let Ok((mut client, _)) = socks_listener.accept() {
                let mut greet = [0u8; 3];
                client.read_exact(&mut greet).unwrap();
                assert_eq!(greet, [0x05, 0x01, 0x00]);
                client.write_all(&[0x05, 0x00]).unwrap();

                let mut head = [0u8; 5];
                client.read_exact(&mut head).unwrap();
                assert_eq!(head[0], 0x05);
                assert_eq!(head[1], 0x01); // CONNECT
                assert_eq!(head[3], 0x03); // ATYP = DOMAINNAME (SOCKS5h!)
                let host_len = usize::from(head[4]);
                let mut hbytes = vec![0u8; host_len];
                client.read_exact(&mut hbytes).unwrap();
                let mut pbytes = [0u8; 2];
                client.read_exact(&mut pbytes).unwrap();
                *observed_host_clone.lock().unwrap() = String::from_utf8(hbytes).unwrap();

                // Reply success and proxy TCP bidirectionally to local HTTP origin
                client
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                    .unwrap();
                let mut upstream = TcpStream::connect(http_addr).unwrap();
                let mut c2 = client.try_clone().unwrap();
                let mut u2 = upstream.try_clone().unwrap();
                let t = thread::spawn(move || {
                    let _ = std::io::copy(&mut c2, &mut u2);
                    let _ = u2.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut upstream, &mut client);
                let _ = client.shutdown(std::net::Shutdown::Write);
                let _ = t.join();
            }
        });

        let onion_host = "dlibtest77777777777777777777777777777777777777777777ad.onion";
        let tor_transport = TorOnionHttpTransport::via_socks5h(
            socks_addr.to_string(),
            format!("http://{onion_host}/manifest.json"),
            Duration::from_secs(5),
        );
        let (resolved, report) = tor_transport.fetch_verified(&policy, Some(14)).unwrap();
        assert_eq!(report.sequence, 14);
        assert_eq!(resolved, manifest);
        assert_eq!(*observed_host.lock().unwrap(), onion_host);
    }

    #[test]
    fn multi_transport_resolver_picks_highest_verified_and_persists_anti_rollback_watermark() {
        let dir = tempdir().unwrap();
        let k1 = CuratorKeypair::generate().unwrap();
        let k2 = CuratorKeypair::generate().unwrap();
        let policy = GovernancePolicy::threshold_quorum(
            2,
            vec![k1.public_key_bytes(), k2.public_key_bytes()],
            None,
        )
        .unwrap();
        let cid = policy.canonical_id().unwrap();

        let wm_path = dir.path().join("watermarks.json");
        let mut wm = AntiRollbackWatermarkStore::load_or_default(&wm_path).unwrap();
        wm.advance(&cid, 11).unwrap();
        wm.save_atomic(&wm_path).unwrap();

        // Mirror 1: valid signature but stale rollback seq=10 (MUST be rejected!)
        let stale_path = dir.path().join("mirror_stale.json");
        make_manifest(cid.clone(), 10, 0x01, &[&k1, &k2])
            .save_json(&stale_path)
            .unwrap();

        // Mirror 2: seq=99 but tampered after signing (MUST be rejected!)
        let tampered_path = dir.path().join("mirror_tampered.json");
        let mut tampered = make_manifest(cid.clone(), 99, 0x02, &[&k1, &k2]);
        tampered.payload.curator_name = "Tampered".into();
        tampered.save_json(&tampered_path).unwrap();

        // Nostr relay: genuine 2-of-2 quorum seq=12
        let genuine = make_manifest(cid.clone(), 12, 0x03, &[&k1, &k2]);
        let ev = NostrManifestEvent::wrap_manifest(&cid, &k1, &genuine).unwrap();
        let relay_url = spawn_local_nostr_relay(vec![ev]);

        let resolver = MultiTransportResolver::new()
            .add_file_mirror(LocalFileMirrorTransport::new(&stale_path))
            .add_file_mirror(LocalFileMirrorTransport::new(&tampered_path))
            .add_nostr_relay(NostrEnvelopeTransport::new(&relay_url, Duration::from_secs(5)))
            .with_watermark_store(&wm_path);

        let res = resolver.resolve(&policy, None).unwrap();
        assert_eq!(res.winning_sequence, 12);
        assert!(res.winning_transport.starts_with("nostr:"));
        assert_eq!(res.manifest.as_ref(), Some(&genuine));

        // Watermark store must now have persisted seq=12
        let wm_after = AntiRollbackWatermarkStore::load_or_default(&wm_path).unwrap();
        assert_eq!(wm_after.min_sequence_for(&cid), Some(12));

        // Subsequent resolution against ONLY the stale seq=10 mirror MUST fail Unresolvable!
        let stale_only = MultiTransportResolver::new()
            .add_file_mirror(LocalFileMirrorTransport::new(&stale_path))
            .with_watermark_store(&wm_path);
        assert!(matches!(
            stale_only.resolve(&policy, None),
            Err(ManifestError::Unresolvable)
        ));
    }

    #[test]
    fn direct_http_directory_mirror_resolves_root_manifest_json() {
        let curator = CuratorKeypair::generate().unwrap();
        let policy = GovernancePolicy::single_key(&curator.public_key_bytes());
        let manifest = make_manifest(curator.ed25519_uri(), 7, 0x33, &[&curator]);
        let body = serde_json::to_vec(&manifest).unwrap();

        let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let requested_path = Arc::new(Mutex::new(String::new()));
        let requested_path_bg = Arc::clone(&requested_path);

        thread::spawn(move || {
            if let Ok((mut s, _)) = http_listener.accept() {
                let mut req_buf = [0u8; 2048];
                let n = s.read(&mut req_buf).unwrap_or(0);
                let first_line = String::from_utf8_lossy(&req_buf[..n])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                *requested_path_bg.lock().unwrap() = first_line;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.write_all(&body);
                let _ = s.flush();
            }
        });

        let tr = TorOnionHttpTransport::direct_http(
            format!("http://{http_addr}/catalog"),
            Duration::from_secs(5),
        );
        let (resolved, report) = tr.fetch_verified(&policy, Some(7)).unwrap();
        assert_eq!(report.sequence, 7);
        assert_eq!(resolved, manifest);
        assert!(
            requested_path
                .lock()
                .unwrap()
                .starts_with("GET /catalog/root_manifest.json "),
            "expected directory mirror to fetch /catalog/root_manifest.json, got: {}",
            requested_path.lock().unwrap()
        );
    }

    #[test]
    fn live_loopback_dht_single_key_cannot_bypass_m_of_n_quorum_or_brick_watermark() {
        let dir = tempdir().unwrap();
        let cfg = loopback_dht_session_config();
        let nodes: Vec<Arc<LibtorrentSession>> = (0..4)
            .map(|_| Arc::new(LibtorrentSession::new(&cfg).unwrap()))
            .collect();
        let ports: Vec<u16> = nodes.iter().map(|n| n.listen_port()).collect();
        for (i, node) in nodes.iter().enumerate() {
            for (j, &p) in ports.iter().enumerate() {
                if i != j {
                    node.add_dht_node("127.0.0.1", p).unwrap();
                }
            }
        }
        thread::sleep(Duration::from_millis(800));

        let k1 = CuratorKeypair::generate().unwrap();
        let k2 = CuratorKeypair::generate().unwrap();
        let k3 = CuratorKeypair::generate().unwrap();
        let policy = GovernancePolicy::threshold_quorum(
            2,
            vec![
                k1.public_key_bytes(),
                k2.public_key_bytes(),
                k3.public_key_bytes(),
            ],
            Some(k1.public_key_bytes()),
        )
        .unwrap();
        let cid = policy.canonical_id().unwrap();

        // Compromised single key k1 publishes a valid BEP 44 pointer with seq = i64::MAX
        // and a malicious base_index_bt2 directly to the live loopback DHT mesh.
        let evil_manifest = make_manifest(cid.clone(), i64::MAX as u64, 0xee, &[&k1]);
        let dht_pub = LibtorrentBep44Transport::with_default_salt(
            Arc::clone(&nodes[0]),
            Duration::from_secs(10),
        );
        let pub_rep = dht_pub.publish(&k1, &evil_manifest, None).unwrap();
        assert!(pub_rep.dht_nodes_stored >= 1);

        // Genuine 2-of-3 quorum manifest at seq=12 on a mirror.
        let genuine_12 = make_manifest(cid.clone(), 12, 0x12, &[&k2, &k3]);
        let mirror_path = dir.path().join("quorum_12.json");
        genuine_12.save_json(&mirror_path).unwrap();

        let wm_path = dir.path().join("watermarks.json");
        let dht_reader = LibtorrentBep44Transport::with_default_salt(
            Arc::clone(&nodes[3]),
            Duration::from_secs(10),
        );

        // 1. DHT-only resolution MUST fail Unresolvable and MUST NOT touch watermarks.json!
        let dht_only = MultiTransportResolver::new()
            .with_dht(LibtorrentBep44Transport::with_default_salt(
                Arc::clone(&nodes[2]),
                Duration::from_secs(10),
            ))
            .with_watermark_store(&wm_path);
        assert!(matches!(
            dht_only.resolve(&policy, None),
            Err(ManifestError::Unresolvable)
        ));
        let wm_empty = AntiRollbackWatermarkStore::load_or_default(&wm_path).unwrap();
        assert_eq!(wm_empty.min_sequence_for(&cid), None);

        // 2. DHT + mirror MUST select the 2-of-3 quorum manifest at seq=12, NOT i64::MAX,
        //    never leak the attacker's dht_base_index_bt2, and advance watermark only to 12.
        let resolver = MultiTransportResolver::new()
            .with_dht(dht_reader)
            .add_file_mirror(LocalFileMirrorTransport::new(&mirror_path))
            .with_watermark_store(&wm_path);
        let res = resolver.resolve(&policy, None).unwrap();
        assert_eq!(res.winning_sequence, 12);
        assert!(!res.dht_ahead_of_mirrors);
        assert!(res.dht_base_index_bt2.is_none());
        assert_eq!(res.manifest.as_ref(), Some(&genuine_12));
        let wm_after_12 = AntiRollbackWatermarkStore::load_or_default(&wm_path).unwrap();
        assert_eq!(wm_after_12.min_sequence_for(&cid), Some(12));

        // 3. Subsequent legitimate 2-of-3 manifest at seq=13 MUST still succeed!
        let genuine_13 = make_manifest(cid.clone(), 13, 0x13, &[&k2, &k3]);
        genuine_13.save_json(&mirror_path).unwrap();
        let res13 = MultiTransportResolver::new()
            .add_file_mirror(LocalFileMirrorTransport::new(&mirror_path))
            .with_watermark_store(&wm_path)
            .resolve(&policy, None)
            .unwrap();
        assert_eq!(res13.winning_sequence, 13);
    }

    #[test]
    fn resolve_with_rotation_rejects_retiring_key_at_cutoff_and_accepts_new_quorum() {
        let dir = tempdir().unwrap();
        let old_k = CuratorKeypair::generate().unwrap();
        let new_k1 = CuratorKeypair::generate().unwrap();
        let new_k2 = CuratorKeypair::generate().unwrap();
        let old_gov = GovernancePolicy::single_key(&old_k.public_key_bytes());
        let new_gov = GovernancePolicy::threshold_quorum(
            2,
            vec![new_k1.public_key_bytes(), new_k2.public_key_bytes()],
            None,
        )
        .unwrap();
        let old_id = old_gov.canonical_id().unwrap();
        let new_id = new_gov.canonical_id().unwrap();
        let rot = KeyRotationNotice {
            next_governance: new_gov.clone(),
            effective_sequence: 11,
            reason: Some("Rotate to 2-of-2".into()),
        };

        // Mirror A serves compromised retiring key's manifest at cutoff seq=11 (MUST be rejected).
        let old_m11_path = dir.path().join("old_11.json");
        make_manifest(old_k.ed25519_uri(), 11, 0xee, &[&old_k])
            .save_json(&old_m11_path)
            .unwrap();
        // Mirror B serves genuine new quorum manifest at cutoff seq=11 (MUST win).
        let new_m11 = make_manifest(new_id.clone(), 11, 0xaa, &[&new_k1, &new_k2]);
        let new_m11_path = dir.path().join("new_11.json");
        new_m11.save_json(&new_m11_path).unwrap();

        let wm_path = dir.path().join("wm.json");
        let res = MultiTransportResolver::new()
            .add_file_mirror(LocalFileMirrorTransport::new(&old_m11_path))
            .add_file_mirror(LocalFileMirrorTransport::new(&new_m11_path))
            .with_watermark_store(&wm_path)
            .resolve_with_rotation(&old_gov, Some(&rot), Some(10))
            .unwrap();

        assert_eq!(res.winning_sequence, 11);
        assert_eq!(res.curator_id, new_id);
        assert_eq!(res.manifest.as_ref(), Some(&new_m11));

        let wm = AntiRollbackWatermarkStore::load_or_default(&wm_path).unwrap();
        assert_eq!(wm.min_sequence_for(&old_id), Some(11));
        assert_eq!(wm.min_sequence_for(&new_id), Some(11));
    }

    #[test]
    fn onion_dns_leak_bypasses_and_redirect_are_blocked() {
        // 1. Proxy normalization checks
        assert_eq!(NormalizedProxy::parse(None, "test").unwrap(), None);
        assert_eq!(NormalizedProxy::parse(Some(""), "test").unwrap(), None);
        assert_eq!(NormalizedProxy::parse(Some("   "), "test").unwrap(), None);
        let upgraded = NormalizedProxy::parse(Some("socks5://127.0.0.1:9050"), "test")
            .unwrap()
            .unwrap();
        assert_eq!(upgraded.reqwest_url, "socks5h://127.0.0.1:9050");
        assert!(upgraded.is_socks5h);
        assert_eq!(upgraded.raw_socks5_addr.as_deref(), Some("127.0.0.1:9050"));

        // 2. All .onion obfuscation vectors blocked across fetch_http_bytes, fetch_url_bytes,
        //    fetch_url_bytes_with_progress, fetch_url_range_bytes, and WsClient::connect
        let bad_http_urls = [
            "https://EXAMPLE.ONION/m.json",
            "http://EXAMPLE.ONION/m.json",
            "https://example.onion./m.json",
            "http://example.onion../m.json",
            "https://user:pass@example.onion/m.json",
            "http://user:pass@example.onion/m.json",
        ];
        let bad_proxies = [None, Some(""), Some("   "), Some("http://127.0.0.1:8080")];
        for url in bad_http_urls {
            for proxy in bad_proxies {
                let err1 = fetch_http_bytes(url, proxy, Duration::from_secs(1), 1024).unwrap_err();
                assert!(
                    err1.to_string().contains("DNS leak protection"),
                    "fetch_http_bytes({url}, {proxy:?}) unexpected err: {err1}"
                );
                let err2 =
                    fetch_url_bytes(url, proxy, Duration::from_secs(1), 1024, None).unwrap_err();
                assert!(
                    err2.to_string().contains("DNS leak protection"),
                    "fetch_url_bytes({url}, {proxy:?}) unexpected err: {err2}"
                );
                let err3 = fetch_url_bytes_with_progress(
                    url,
                    proxy,
                    Duration::from_secs(1),
                    1024,
                    None,
                    None,
                    &mut |_, _| Ok(()),
                )
                .unwrap_err();
                assert!(
                    err3.to_string().contains("DNS leak protection"),
                    "fetch_url_bytes_with_progress({url}, {proxy:?}) unexpected err: {err3}"
                );
                let err4 = fetch_url_range_bytes(url, 0, 15, proxy, Duration::from_secs(1), 1024)
                    .unwrap_err();
                assert!(
                    err4.to_string().contains("DNS leak protection"),
                    "fetch_url_range_bytes({url}, {proxy:?}) unexpected err: {err4}"
                );
            }
        }

        let bad_ws_urls = [
            "ws://RELAY.ONION/",
            "wss://relay.onion./",
            "ws://user:pass@relay.onion/",
        ];
        for url in bad_ws_urls {
            for proxy in bad_proxies {
                let err = WsClient::connect(url, proxy, Duration::from_secs(1))
                    .err()
                    .expect("expected .onion WebSocket refusal");
                assert!(
                    err.to_string().contains("DNS leak protection"),
                    "WsClient::connect({url}, {proxy:?}) unexpected err: {err}"
                );
            }
        }

        // 3. Backslashes rejected everywhere
        assert!(fetch_url_bytes(
            "https://evil.com\\@127.0.0.1/m.json",
            None,
            Duration::from_secs(1),
            1024,
            None
        )
        .is_err());

        // 4. Real local HTTP server returning 302 -> http://leak-canary.onion/secret MUST be blocked
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    let resp = "HTTP/1.1 302 Found\r\nLocation: http://leak-canary.onion/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                }
            }
        });
        let redir_url = format!("http://{addr}/start");

        let e1 = fetch_url_bytes(&redir_url, None, Duration::from_secs(3), 1024, None).unwrap_err();
        assert!(
            e1.to_string().contains("DNS leak protection"),
            "redirect must be blocked in fetch_url_bytes, got: {e1}"
        );
        let e2 = fetch_url_bytes_with_progress(
            &redir_url,
            None,
            Duration::from_secs(3),
            1024,
            None,
            None,
            &mut |_, _| Ok(()),
        )
        .unwrap_err();
        assert!(
            e2.to_string().contains("DNS leak protection"),
            "redirect must be blocked in fetch_url_bytes_with_progress, got: {e2}"
        );
        let e3 = fetch_url_range_bytes(&redir_url, 0, 15, None, Duration::from_secs(3), 1024)
            .unwrap_err();
        assert!(
            e3.to_string().contains("DNS leak protection"),
            "redirect must be blocked in fetch_url_range_bytes, got: {e3}"
        );
        srv.join().unwrap();
    }

    #[test]
    fn authenticated_socks5h_tunnel_negotiates_rfc1929_and_redacts_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut greet = [0u8; 4];
            s.read_exact(&mut greet).unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            s.write_all(&[0x05, 0x02]).unwrap();

            let mut auth_head = [0u8; 2];
            s.read_exact(&mut auth_head).unwrap();
            assert_eq!(auth_head[0], 0x01);
            let mut user = vec![0u8; usize::from(auth_head[1])];
            s.read_exact(&mut user).unwrap();
            let mut plen = [0u8; 1];
            s.read_exact(&mut plen).unwrap();
            let mut pass = vec![0u8; usize::from(plen[0])];
            s.read_exact(&mut pass).unwrap();
            assert_eq!(String::from_utf8(user).unwrap(), "u:1");
            assert_eq!(String::from_utf8(pass).unwrap(), "p+w");
            s.write_all(&[0x01, 0x00]).unwrap();

            let mut req_head = [0u8; 5];
            s.read_exact(&mut req_head).unwrap();
            assert_eq!(&req_head[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut rest = vec![0u8; usize::from(req_head[4]) + 2];
            s.read_exact(&mut rest).unwrap();
            assert_eq!(&rest[..rest.len() - 2], b"example.onion");
            s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80])
                .unwrap();
        });

        let proxy_url = format!("socks5h://u%3A1:p%2Bw@{addr}");
        let stream =
            open_tcp_or_socks5h("example.onion", 80, Some(&proxy_url), Duration::from_secs(2))
                .unwrap();
        drop(stream);
        srv.join().unwrap();

        let bad_err = NormalizedProxy::parse(
            Some("socks5h://alice:ULTRASECRET@bad\\host:1080"),
            "test",
        )
        .unwrap_err()
        .to_string();
        assert!(!bad_err.contains("ULTRASECRET"), "password leaked in error: {bad_err}");

        // (a) fetch_http_bytes preserves RFC 1929 auth through open_tcp_or_socks5h_with_proxy
        let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_srv = thread::spawn(move || {
            let (mut s, _) = http_listener.accept().unwrap();
            let mut greet = [0u8; 4];
            s.read_exact(&mut greet).unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            s.write_all(&[0x05, 0x02]).unwrap();
            let mut auth_head = [0u8; 2];
            s.read_exact(&mut auth_head).unwrap();
            let mut user = vec![0u8; usize::from(auth_head[1])];
            s.read_exact(&mut user).unwrap();
            let mut plen = [0u8; 1];
            s.read_exact(&mut plen).unwrap();
            let mut pass = vec![0u8; usize::from(plen[0])];
            s.read_exact(&mut pass).unwrap();
            assert_eq!(String::from_utf8(user).unwrap(), "u:1");
            assert_eq!(String::from_utf8(pass).unwrap(), "p+w");
            s.write_all(&[0x01, 0x00]).unwrap();
            let mut req_head = [0u8; 5];
            s.read_exact(&mut req_head).unwrap();
            assert_eq!(&req_head[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut rest = vec![0u8; usize::from(req_head[4]) + 2];
            s.read_exact(&mut rest).unwrap();
            assert_eq!(&rest[..rest.len() - 2], b"example.onion");
            s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80])
                .unwrap();
            let mut http_req = [0u8; 512];
            let _ = s.read(&mut http_req);
            s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
            )
            .unwrap();
        });
        let http_proxy_url = format!("socks5h://u%3A1:p%2Bw@{http_addr}");
        let body = fetch_http_bytes(
            "http://example.onion/m.json",
            Some(&http_proxy_url),
            Duration::from_secs(2),
            1024,
        )
        .unwrap();
        assert_eq!(body, br#"{"ok":true}"#);
        http_srv.join().unwrap();

        // (b) WsClient::connect must fail closed on a non-SOCKS5h http:// proxy
        let ws_err = WsClient::connect(
            "ws://127.0.0.1:9999/",
            Some("http://127.0.0.1:8080"),
            Duration::from_secs(1),
        )
        .err()
        .expect("WsClient::connect must reject non-SOCKS5h proxy")
        .to_string();
        assert!(
            ws_err.contains("refusing non-SOCKS5h proxy"),
            "unexpected WsClient proxy error: {ws_err}"
        );
    }

    #[test]
    fn fetch_url_bytes_with_auth_keeps_same_origin_and_strips_cross_origin_redirects() {
        use std::sync::{Arc, Mutex};

        let target_auth: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let target_auth_srv = Arc::clone(&target_auth);
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target.local_addr().unwrap();
        let target_srv = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut s, _)) = target.accept() {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let auth = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                        .map(|l| l.to_owned());
                    target_auth_srv.lock().unwrap().push(auth);
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                }
            }
        });

        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_srv = thread::spawn(move || {
            // Request 1: same-origin redirect -> /final
            if let Ok((mut s, _)) = origin.accept() {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            // Request 1 follow-up: /final checks Authorization is kept
            if let Ok((mut s, _)) = origin.accept() {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let has_auth = req
                    .lines()
                    .any(|l| l.to_ascii_lowercase().starts_with("authorization: basic "));
                let body = if has_auth { "same-ok" } else { "missing" };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
            // Request 2: cross-origin redirect -> target_addr (different port = different origin)
            if let Ok((mut s, _)) = origin.accept() {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let body_same = fetch_url_bytes_with_auth(
            &format!("http://{origin_addr}/same"),
            None,
            Duration::from_secs(3),
            1024,
            None,
            Some(("alice", Some("pw"))),
        )
        .unwrap();
        assert_eq!(body_same, b"same-ok");

        let body_cross = fetch_url_bytes_with_auth(
            &format!("http://{origin_addr}/cross"),
            None,
            Duration::from_secs(3),
            1024,
            None,
            Some(("alice", Some("pw"))),
        )
        .unwrap();
        assert_eq!(body_cross, b"ok");
        assert_eq!(target_auth.lock().unwrap()[0], None, "Basic Auth must be stripped cross-origin");

        // Trigger second connection so target_srv exits cleanly.
        let _ = fetch_url_bytes(&format!("http://{target_addr}/done"), None, Duration::from_secs(2), 1024, None);

        origin_srv.join().unwrap();
        target_srv.join().unwrap();
    }
}
