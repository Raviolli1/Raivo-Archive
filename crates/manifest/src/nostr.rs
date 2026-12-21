//! Standard NIP-01 / BIP-340 Schnorr Nostr event signing, verification, NIP-11 relay probing,
//! and general-purpose WebSocket (`ws://` / `wss://`, direct or via Tor `SOCKS5h`) relay client.
//!
//! Powers both:
//! - Decentralized **Nostr Community Curator Directory** (`NIP-78` `kind: 30078`)
//! - **NIP-35 Torrent Feeds** (`kind: 2003` + optional `NIP-50` relay search)

use std::time::{Duration, Instant};

use k256::schnorr::{Signature as SchnorrSignature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ManifestError;
use crate::transport::{compute_nip01_event_id, fetch_url_bytes, WsClient};

/// Maximum NIP-11 relay metadata response size (`512 KiB`).
const MAX_NIP11_BYTES: usize = 512 * 1024;

/// Standard NIP-01 Nostr event signed with BIP-340 Schnorr (`secp256k1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NostrEvent {
    pub id: String,
    pub pubkey: String,
    pub created_at: u64,
    pub kind: u32,
    pub tags: Vec<Vec<String>>,
    pub content: String,
    pub sig: String,
}

impl NostrEvent {
    /// Returns the first tag value matching `tag_name` (e.g. `"title"`, `"x"`, `"d"`).
    pub fn first_tag_value(&self, tag_name: &str) -> Option<&str> {
        self.tags
            .iter()
            .find(|t| t.first().map(String::as_str) == Some(tag_name))
            .and_then(|t| t.get(1))
            .map(String::as_str)
    }

    /// Returns all tag entries whose name (`tag[0]`) equals `tag_name`.
    pub fn tags_named<'a>(&'a self, tag_name: &'a str) -> impl Iterator<Item = &'a [String]> {
        self.tags
            .iter()
            .filter(move |t| t.first().map(String::as_str) == Some(tag_name))
            .map(Vec::as_slice)
    }
}

/// Subset of NIP-11 relay information document used to discover relay name and capabilities.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NostrNip11Info {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub supported_nips: Vec<u32>,
    #[serde(default)]
    pub payment_required: bool,
    #[serde(default)]
    pub auth_required: bool,
}

impl NostrNip11Info {
    /// Returns `true` if the relay advertises NIP-50 full-text search support.
    pub fn supports_nip50(&self) -> bool {
        self.supported_nips.contains(&50)
    }
}

/// Generates a fresh, valid 32-byte secp256k1 secret key using the OS CSPRNG.
pub fn generate_nostr_secret_key() -> Result<[u8; 32], ManifestError> {
    for _ in 0..16 {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| ManifestError::Rng(e.to_string()))?;
        if SigningKey::from_bytes(&bytes).is_ok() {
            return Ok(bytes);
        }
    }
    Err(ManifestError::Rng(
        "failed to generate valid secp256k1 secret key".into(),
    ))
}

/// Derives the 64-character lowercase hex BIP-340 x-only Nostr public key from a 32-byte secret key.
pub fn nostr_pubkey_hex(secret_key: &[u8; 32]) -> Result<String, ManifestError> {
    let signing_key = SigningKey::from_bytes(secret_key)
        .map_err(|e| ManifestError::InvalidSecretKey(format!("invalid secp256k1 key: {e}")))?;
    let vk = signing_key.verifying_key();
    Ok(hex::encode(vk.to_bytes()))
}

/// Creates and BIP-340 Schnorr-signs a canonical NIP-01 [`NostrEvent`].
pub fn sign_nostr_event(
    secret_key: &[u8; 32],
    kind: u32,
    tags: Vec<Vec<String>>,
    content: String,
    created_at: u64,
) -> Result<NostrEvent, ManifestError> {
    let signing_key = SigningKey::from_bytes(secret_key)
        .map_err(|e| ManifestError::InvalidSecretKey(format!("invalid secp256k1 key: {e}")))?;
    let pubkey = hex::encode(signing_key.verifying_key().to_bytes());
    let id = compute_nip01_event_id(&pubkey, created_at, kind, &tags, &content)?;
    let id_bytes = hex::decode(&id).map_err(|e| ManifestError::Transport {
        transport: "nostr".into(),
        message: format!("invalid computed NIP-01 event id: {e}"),
    })?;
    let mut aux_rand = [0u8; 32];
    getrandom::fill(&mut aux_rand).map_err(|e| ManifestError::Rng(e.to_string()))?;
    let sig = signing_key
        .sign_raw(&id_bytes, &aux_rand)
        .map_err(|e| ManifestError::InvalidSignature {
            signer: pubkey.clone(),
            reason: format!("BIP-340 Schnorr signing failed: {e}"),
        })?;

    Ok(NostrEvent {
        id,
        pubkey,
        created_at,
        kind,
        tags,
        content,
        sig: hex::encode(sig.to_bytes()),
    })
}

/// Strictly verifies a NIP-01 [`NostrEvent`]:
/// 1. Validates `pubkey` (32-byte x-only hex), `id` (32-byte hex), and `sig` (64-byte hex).
/// 2. Recomputes the canonical NIP-01 SHA-256 event `id`.
/// 3. Verifies the BIP-340 Schnorr signature over the 32-byte `id` digest.
pub fn verify_nostr_event(event: &NostrEvent) -> Result<(), ManifestError> {
    let pubkey_lower = event.pubkey.trim().to_ascii_lowercase();
    let expected_id = compute_nip01_event_id(
        &pubkey_lower,
        event.created_at,
        event.kind,
        &event.tags,
        &event.content,
    )?;
    if !expected_id.eq_ignore_ascii_case(event.id.trim()) {
        return Err(ManifestError::InvalidSignature {
            signer: event.pubkey.clone(),
            reason: "NIP-01 event id SHA-256 mismatch".into(),
        });
    }

    let pk_bytes = hex::decode(&pubkey_lower)
        .map_err(|e| ManifestError::InvalidPublicKey(format!("invalid Nostr pubkey hex: {e}")))?;
    let vk = VerifyingKey::from_bytes(&pk_bytes).map_err(|e| {
        ManifestError::InvalidPublicKey(format!("invalid BIP-340 x-only pubkey: {e}"))
    })?;

    let sig_bytes = hex::decode(event.sig.trim()).map_err(|e| {
        ManifestError::InvalidSignatureEncoding(format!("invalid Nostr signature hex: {e}"))
    })?;
    let sig = SchnorrSignature::try_from(sig_bytes.as_slice()).map_err(|e| {
        ManifestError::InvalidSignatureEncoding(format!("invalid BIP-340 signature length: {e}"))
    })?;

    let id_bytes = hex::decode(&expected_id).map_err(|e| {
        ManifestError::InvalidSignatureEncoding(format!("invalid NIP-01 id hex: {e}"))
    })?;

    vk.verify_raw(&id_bytes, &sig)
        .map_err(|e| ManifestError::InvalidSignature {
            signer: pubkey_lower,
            reason: format!("BIP-340 Schnorr verification failed: {e}"),
        })
}

/// Fetches a relay's NIP-11 Information Document (`Accept: application/nostr+json`) by converting
/// `wss://` -> `https://` or `ws://` -> `http://`.
pub fn fetch_relay_nip11_info(
    relay_url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<NostrNip11Info, ManifestError> {
    let trimmed = relay_url.trim();
    let http_url = if let Some(rest) = trimmed.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        return Err(ManifestError::Transport {
            transport: trimmed.to_owned(),
            message: "Nostr relay URL must start with wss:// or ws://".into(),
        });
    };

    let bytes = fetch_url_bytes(
        &http_url,
        socks5_proxy,
        timeout,
        MAX_NIP11_BYTES,
        Some("application/nostr+json"),
    )?;
    let val: Value = serde_json::from_slice(&bytes)?;
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let description = val
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let supported_nips = val
        .get("supported_nips")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                .collect()
        })
        .unwrap_or_default();
    let limitation = val.get("limitation");
    let payment_required = limitation
        .and_then(|l| l.get("payment_required"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auth_required = limitation
        .and_then(|l| l.get("auth_required"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(NostrNip11Info {
        name,
        description,
        supported_nips,
        payment_required,
        auth_required,
    })
}

/// General-purpose NIP-01 Nostr WebSocket client (`wss://` and `ws://`, direct or via `SOCKS5h`).
#[derive(Debug, Clone)]
pub struct NostrRelayClient {
    relay_url: String,
    socks5_proxy: Option<String>,
    timeout: Duration,
}

impl NostrRelayClient {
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

    /// Probes the relay's NIP-11 metadata document over HTTP(S).
    pub fn fetch_nip11_info(&self) -> Result<NostrNip11Info, ManifestError> {
        fetch_relay_nip11_info(&self.relay_url, self.socks5_proxy.as_deref(), self.timeout)
    }

    /// Sends a NIP-01 `["REQ", sub_id, ...filters]` query, collects all matching `EVENT` frames
    /// until `EOSE`, `CLOSED`, `max_events`, or `self.timeout`, and closes the subscription cleanly.
    ///
    /// Note: Every returned event has its NIP-01 `id` and BIP-340 Schnorr `sig` strictly verified;
    /// invalid or forged relay spam is silently dropped.
    pub fn query_events(
        &self,
        filters: &[Value],
        max_events: usize,
    ) -> Result<Vec<NostrEvent>, ManifestError> {
        if filters.is_empty() {
            return Ok(Vec::new());
        }
        let deadline = Instant::now() + self.timeout;
        let mut ws = WsClient::connect(&self.relay_url, self.socks5_proxy.as_deref(), self.timeout)?;

        let mut nonce = [0u8; 4];
        let _ = getrandom::fill(&mut nonce);
        let sub_id = format!("raivo-{}", hex::encode(nonce));

        let mut req_arr = Vec::with_capacity(2 + filters.len());
        req_arr.push(Value::String("REQ".into()));
        req_arr.push(Value::String(sub_id.clone()));
        req_arr.extend(filters.iter().cloned());
        ws.send_text(&Value::Array(req_arr).to_string())?;

        let cap = max_events.clamp(1, 500);
        let mut events: Vec<NostrEvent> = Vec::new();
        while Instant::now() < deadline && events.len() < cap {
            let msg = match ws.read_text() {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(ManifestError::Io(ref io_err))
                    if matches!(
                        io_err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(err) => {
                    if !events.is_empty() {
                        break;
                    }
                    return Err(err);
                }
            };

            let Ok(arr) = serde_json::from_str::<Vec<Value>>(&msg) else {
                continue;
            };
            match arr.first().and_then(Value::as_str) {
                Some("EVENT") if arr.get(1).and_then(Value::as_str) == Some(sub_id.as_str()) => {
                    if let Some(ev_val) = arr.get(2) {
                        if let Ok(ev) = serde_json::from_value::<NostrEvent>(ev_val.clone()) {
                            if verify_nostr_event(&ev).is_ok() {
                                events.push(ev);
                            }
                        }
                    }
                }
                Some("EOSE") | Some("CLOSED")
                    if arr.get(1).and_then(Value::as_str) == Some(sub_id.as_str()) =>
                {
                    break;
                }
                _ => {}
            }
        }

        let _ = ws.send_text(&serde_json::json!(["CLOSE", sub_id]).to_string());
        let _ = ws.send_close();
        Ok(events)
    }

    /// Publishes a BIP-340 signed [`NostrEvent`] via `["EVENT", event]` and waits for `["OK", ...]`.
    pub fn publish_event(&self, event: &NostrEvent) -> Result<String, ManifestError> {
        verify_nostr_event(event)?;
        let deadline = Instant::now() + self.timeout;
        let mut ws = WsClient::connect(&self.relay_url, self.socks5_proxy.as_deref(), self.timeout)?;
        let wire = serde_json::to_string(&serde_json::json!(["EVENT", event]))?;
        ws.send_text(&wire)?;

        while Instant::now() < deadline {
            let Some(msg) = ws.read_text()? else {
                break;
            };
            if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&msg) {
                if arr.first().and_then(Value::as_str) == Some("OK")
                    && arr.get(1).and_then(Value::as_str) == Some(event.id.as_str())
                {
                    let accepted = arr.get(2).and_then(Value::as_bool).unwrap_or(false);
                    let reason = arr
                        .get(3)
                        .and_then(Value::as_str)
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
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;
    use crate::transport::compute_ws_accept;

    fn send_ws_frame(stream: &mut TcpStream, fin: bool, opcode: u8, payload: &[u8]) {
        let mut frame = Vec::new();
        frame.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        let _ = stream.write_all(&frame);
        let _ = stream.flush();
    }

    fn read_ws_client_frame(reader: &mut BufReader<TcpStream>) -> Option<(u8, Vec<u8>)> {
        let mut h2 = [0u8; 2];
        reader.read_exact(&mut h2).ok()?;
        let opcode = h2[0] & 0x0f;
        let masked = (h2[1] & 0x80) != 0;
        let len_code = h2[1] & 0x7f;
        let payload_len = match len_code {
            0..=125 => usize::from(len_code),
            126 => {
                let mut b = [0u8; 2];
                reader.read_exact(&mut b).ok()?;
                usize::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                reader.read_exact(&mut b).ok()?;
                u64::from_be_bytes(b) as usize
            }
            _ => return None,
        };
        let mask = if masked {
            let mut m = [0u8; 4];
            reader.read_exact(&mut m).ok()?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; payload_len];
        reader.read_exact(&mut payload).ok()?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Some((opcode, payload))
    }

    fn spawn_test_relay(initial: Vec<NostrEvent>, fragment_events: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let store = Arc::new(Mutex::new(initial));
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let store = Arc::clone(&store);
                thread::spawn(move || {
                    let mut reader = BufReader::new(conn);
                    let mut key = None;
                    let mut first_line = String::new();
                    if reader.read_line(&mut first_line).is_err() {
                        return;
                    }
                    let mut is_ws = false;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0
                            || line == "\r\n"
                            || line == "\n"
                        {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                                key = Some(v.trim().to_owned());
                                is_ws = true;
                            }
                        }
                    }
                    if !is_ws {
                        let nip11 = r#"{"name":"Test Loopback Relay","supported_nips":[1,11,35,50,78]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/nostr+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            nip11.len(),
                            nip11
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes());
                        return;
                    }
                    let Some(k) = key else { return };
                    let accept = compute_ws_accept(&k);
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if reader.get_mut().write_all(resp.as_bytes()).is_err() {
                        return;
                    }

                    while let Some((op, payload)) = read_ws_client_frame(&mut reader) {
                        if op == 0x8 {
                            break;
                        }
                        if op != 0x1 {
                            continue;
                        }
                        let Ok(txt) = String::from_utf8(payload) else { continue };
                        let Ok(arr) = serde_json::from_str::<Vec<Value>>(&txt) else { continue };
                        match arr.first().and_then(Value::as_str) {
                            Some("EVENT") => {
                                if let Some(ev_val) = arr.get(1) {
                                    if let Ok(ev) = serde_json::from_value::<NostrEvent>(ev_val.clone()) {
                                        let id = ev.id.clone();
                                        store.lock().unwrap().push(ev);
                                        let ok = serde_json::json!(["OK", id, true, ""]).to_string();
                                        send_ws_frame(reader.get_mut(), true, 0x1, ok.as_bytes());
                                    }
                                }
                            }
                            Some("REQ") => {
                                let sub_id = arr.get(1).and_then(Value::as_str).unwrap_or("sub");
                                let wanted_kinds: Vec<u32> = arr
                                    .get(2)
                                    .and_then(|f| f.get("kinds"))
                                    .and_then(Value::as_array)
                                    .map(|ks| {
                                        ks.iter()
                                            .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let snapshot = store.lock().unwrap().clone();
                                for ev in snapshot {
                                    if !wanted_kinds.is_empty() && !wanted_kinds.contains(&ev.kind) {
                                        continue;
                                    }
                                    let msg = serde_json::json!(["EVENT", sub_id, ev]).to_string();
                                    let bytes = msg.as_bytes();
                                    if fragment_events && bytes.len() > 24 {
                                        let mid = bytes.len() / 2;
                                        send_ws_frame(reader.get_mut(), false, 0x1, &bytes[..mid]);
                                        send_ws_frame(reader.get_mut(), true, 0x9, b"hb");
                                        send_ws_frame(reader.get_mut(), true, 0x0, &bytes[mid..]);
                                    } else {
                                        send_ws_frame(reader.get_mut(), true, 0x1, bytes);
                                    }
                                }
                                let eose = serde_json::json!(["EOSE", sub_id]).to_string();
                                send_ws_frame(reader.get_mut(), true, 0x1, eose.as_bytes());
                            }
                            Some("CLOSE") => break,
                            _ => {}
                        }
                    }
                });
            }
        });
        format!("ws://127.0.0.1:{port}/")
    }

    #[test]
    fn bip340_nostr_event_signing_verification_and_relay_roundtrip_with_fragmentation() {
        let sk = generate_nostr_secret_key().unwrap();
        let pk = nostr_pubkey_hex(&sk).unwrap();
        assert_eq!(pk.len(), 64);

        let ev = sign_nostr_event(
            &sk,
            2003,
            vec![
                vec!["title".into(), "Frankenstein".into()],
                vec!["x".into(), "a".repeat(40)],
            ],
            "Public domain EPUB".into(),
            1_797_800_000,
        )
        .unwrap();
        verify_nostr_event(&ev).expect("fresh BIP-340 event must verify");

        // Tampered content must be rejected
        let mut bad_content = ev.clone();
        bad_content.content = "Tampered!".into();
        assert!(verify_nostr_event(&bad_content).is_err());

        // Recomputed ID with forged signature must be rejected
        let mut forged = ev.clone();
        forged.content = "Forged!".into();
        forged.id = compute_nip01_event_id(
            &forged.pubkey,
            forged.created_at,
            forged.kind,
            &forged.tags,
            &forged.content,
        )
        .unwrap();
        assert!(verify_nostr_event(&forged).is_err());

        // Relay stores a forged event initially; query must silently drop it while accepting genuine fragmented events
        let relay_url = spawn_test_relay(vec![forged], true);
        let client = NostrRelayClient::new(&relay_url, Duration::from_secs(5));

        let nip11 = client.fetch_nip11_info().unwrap();
        assert_eq!(nip11.name.as_deref(), Some("Test Loopback Relay"));
        assert!(nip11.supports_nip50());

        client.publish_event(&ev).unwrap();

        let got = client
            .query_events(&[serde_json::json!({"kinds": [2003], "limit": 10})], 10)
            .unwrap();
        assert_eq!(got.len(), 1, "forged event must be dropped, genuine fragmented event preserved");
        assert_eq!(got[0].id, ev.id);
        assert_eq!(got[0].first_tag_value("title"), Some("Frankenstein"));
    }
}
