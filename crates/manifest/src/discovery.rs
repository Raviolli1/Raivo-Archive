//! 1-Click `raivo://` invite links and OPML-style shareable Curator Packs.
//!
//! Enables non-technical users and volunteer hosters to subscribe to independent
//! curators via a single clickable URL (`raivo://subscribe?...`) or a community-mirrored
//! JSON Curator Pack (`raivo://pack?url=...`, `https://.../pack.json`, or local file),
//! without ever manually editing Ed25519 keys or M-of-N JSON policies.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::bep44::BEP44_DEFAULT_SALT;
use crate::error::ManifestError;
use crate::federation::CuratorSubscription;
use crate::model::{GovernancePolicy, RecommendedCurator};
use crate::transport::fetch_http_bytes;
use crate::zbase32::{format_pkarr_uri, parse_ed25519_pubkey};

pub const CURATOR_PACK_SCHEMA_VERSION: u32 = 1;
/// Hard safety cap on downloaded Curator Pack JSON (`2 MiB`).
pub const MAX_CURATOR_PACK_BYTES: usize = 2 * 1024 * 1024;

fn default_invite_priority() -> u32 {
    50
}

fn default_invite_salt() -> String {
    BEP44_DEFAULT_SALT.to_owned()
}

/// Self-contained curator subscription invitation exchangeable as a `raivo://subscribe?...` URI
/// or as an item inside a shareable [`CuratorPack`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuratorInvite {
    pub alias: String,
    pub governance: GovernancePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_invite_priority")]
    pub trust_priority: u32,
    #[serde(default = "default_invite_salt")]
    pub dht_salt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nostr_relays: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirror_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_shard_dir: Option<String>,
}

impl CuratorInvite {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.alias.trim().is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field: "alias",
                reason: "curator invite alias cannot be empty".into(),
            });
        }
        self.governance.validate()?;
        if self.dht_salt.len() > crate::bep44::BEP44_MAX_SALT_BYTES {
            return Err(ManifestError::InvalidManifestField {
                field: "dht_salt",
                reason: format!(
                    "dht_salt exceeds {} bytes",
                    crate::bep44::BEP44_MAX_SALT_BYTES
                ),
            });
        }
        Ok(())
    }

    pub fn canonical_id(&self) -> Result<String, ManifestError> {
        self.governance.canonical_id()
    }

    pub fn from_subscription(sub: &CuratorSubscription) -> Result<Self, ManifestError> {
        sub.governance.validate()?;
        let invite = Self {
            alias: sub.alias.clone(),
            governance: sub.governance.clone(),
            description: None,
            trust_priority: sub.trust_priority,
            dht_salt: sub.dht_salt.clone(),
            nostr_relays: sub.nostr_relays.clone(),
            mirror_urls: sub.mirror_urls.clone(),
            local_shard_dir: sub
                .local_shard_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
        };
        invite.validate()?;
        Ok(invite)
    }

    pub fn from_recommended(rec: &RecommendedCurator) -> Self {
        Self {
            alias: rec.alias.clone(),
            governance: rec.governance.clone(),
            description: rec.description.clone(),
            trust_priority: rec.suggested_priority,
            dht_salt: BEP44_DEFAULT_SALT.to_owned(),
            nostr_relays: rec.nostr_relays.clone(),
            mirror_urls: rec.mirror_urls.clone(),
            local_shard_dir: rec.local_shard_dir.clone(),
        }
    }

    pub fn to_subscription(&self) -> Result<CuratorSubscription, ManifestError> {
        self.validate()?;
        let mut sub =
            CuratorSubscription::new(self.alias.trim(), self.governance.clone(), self.trust_priority)?;
        sub.dht_salt = if self.dht_salt.trim().is_empty() {
            BEP44_DEFAULT_SALT.to_owned()
        } else {
            self.dht_salt.clone()
        };
        sub.nostr_relays = dedup_non_empty(&self.nostr_relays);
        sub.mirror_urls = dedup_non_empty(&self.mirror_urls);
        sub.local_shard_dir = self
            .local_shard_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Ok(sub)
    }

    /// Encodes this invite into a clickable `raivo://subscribe?...` deep-link URI.
    pub fn to_uri(&self) -> Result<String, ManifestError> {
        self.validate()?;
        let mut params: Vec<(&str, String)> = Vec::new();
        params.push(("alias", self.alias.trim().to_owned()));

        match &self.governance {
            GovernancePolicy::SingleKey { public_key } => {
                let pk = parse_ed25519_pubkey(public_key)?;
                params.push(("pk", format_pkarr_uri(&pk)));
            }
            GovernancePolicy::ThresholdQuorum { .. } => {
                let json = serde_json::to_vec(&self.governance)?;
                let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
                params.push(("policy", encoded));
            }
        }

        if self.trust_priority != default_invite_priority() {
            params.push(("priority", self.trust_priority.to_string()));
        }
        if !self.dht_salt.is_empty() && self.dht_salt != BEP44_DEFAULT_SALT {
            params.push(("salt", self.dht_salt.clone()));
        }
        if let Some(ref desc) = self.description {
            let trimmed = desc.trim();
            if !trimmed.is_empty() {
                params.push(("desc", trimmed.to_owned()));
            }
        }
        for relay in dedup_non_empty(&self.nostr_relays) {
            params.push(("relay", relay));
        }
        for mirror in dedup_non_empty(&self.mirror_urls) {
            params.push(("mirror", mirror));
        }

        let query = params
            .into_iter()
            .map(|(k, v)| format!("{k}={}", percent_encode(&v)))
            .collect::<Vec<_>>()
            .join("&");
        Ok(format!("raivo://subscribe?{query}"))
    }
}

/// Shareable OPML-style directory listing one or more curated [`CuratorInvite`] entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuratorPack {
    pub schema_version: u32,
    pub pack_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintainer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    pub curators: Vec<CuratorInvite>,
}

impl CuratorPack {
    pub fn from_subscriptions(
        pack_name: impl Into<String>,
        description: Option<String>,
        maintainer: Option<String>,
        subs: &[CuratorSubscription],
    ) -> Result<Self, ManifestError> {
        let mut curators = Vec::with_capacity(subs.len());
        for sub in subs {
            curators.push(CuratorInvite::from_subscription(sub)?);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let pack = Self {
            schema_version: CURATOR_PACK_SCHEMA_VERSION,
            pack_name: pack_name.into(),
            description,
            maintainer,
            updated_at: Some(now),
            curators,
        };
        pack.validate()?;
        Ok(pack)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != CURATOR_PACK_SCHEMA_VERSION {
            return Err(ManifestError::UnsupportedSchemaVersion(self.schema_version));
        }
        if self.pack_name.trim().is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field: "pack_name",
                reason: "curator pack name cannot be empty".into(),
            });
        }
        if self.curators.is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field: "curators",
                reason: "curator pack must include at least one curator".into(),
            });
        }
        for c in &self.curators {
            c.validate()?;
        }
        Ok(())
    }

    pub fn from_json_str(raw: &str) -> Result<Self, ManifestError> {
        let pack: Self = serde_json::from_str(raw)?;
        pack.validate()?;
        Ok(pack)
    }

    pub fn to_json_pretty(&self) -> Result<String, ManifestError> {
        self.validate()?;
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Encodes a compact pack inline into a `raivo://pack?data=<base64url-json>` URI.
    pub fn to_inline_uri(&self) -> Result<String, ManifestError> {
        self.validate()?;
        let json = serde_json::to_vec(self)?;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        Ok(format!("raivo://pack?data={encoded}"))
    }
}

/// Parsed representation of any `raivo://` deep link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RaivoLink {
    /// `raivo://subscribe?alias=...&pk=...` (single curator or M-of-N quorum).
    Subscribe(CuratorInvite),
    /// `raivo://pack?url=https://...` (remote Curator Pack JSON to fetch and confirm).
    PackUrl {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// `raivo://pack?data=<base64url-json>` (self-contained offline Curator Pack).
    PackInline(CuratorPack),
}

/// Parses and cryptographically validates any `raivo://subscribe?...` or `raivo://pack?...` URI.
pub fn parse_raivo_uri(raw: &str) -> Result<RaivoLink, ManifestError> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("raivo://")
        .or_else(|| trimmed.strip_prefix("RAIVO://"))
        .or_else(|| {
            trimmed
                .get(..8)
                .filter(|p| p.eq_ignore_ascii_case("raivo://"))
                .map(|_| &trimmed[8..])
        })
        .ok_or_else(|| ManifestError::InvalidManifestField {
            field: "uri",
            reason: "invite link must start with raivo://".into(),
        })?;

    let (action_raw, query_raw) = rest.split_once('?').ok_or_else(|| {
        ManifestError::InvalidManifestField {
            field: "uri",
            reason: "raivo:// URI is missing '?' query parameters".into(),
        }
    })?;
    let action = action_raw.trim_end_matches('/').to_ascii_lowercase();
    let params = parse_query_params(query_raw)?;

    match action.as_str() {
        "subscribe" | "curator" => parse_subscribe_params(&params).map(RaivoLink::Subscribe),
        "pack" => parse_pack_params(&params),
        other => Err(ManifestError::InvalidManifestField {
            field: "uri",
            reason: format!("unsupported raivo:// action '{other}' (expected 'subscribe' or 'pack')"),
        }),
    }
}

fn parse_subscribe_params(params: &[(String, String)]) -> Result<CuratorInvite, ManifestError> {
    let mut alias: Option<String> = None;
    let mut pk_raw: Option<String> = None;
    let mut policy_b64: Option<String> = None;
    let mut threshold: Option<usize> = None;
    let mut signers: Vec<String> = Vec::new();
    let mut dht_slot: Option<String> = None;
    let mut priority: u32 = default_invite_priority();
    let mut dht_salt = default_invite_salt();
    let mut description: Option<String> = None;
    let mut relays: Vec<String> = Vec::new();
    let mut mirrors: Vec<String> = Vec::new();

    for (k, v) in params {
        let key = k.to_ascii_lowercase();
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "alias" | "name" => alias = Some(val.to_owned()),
            "pk" | "key" | "pubkey" => pk_raw = Some(val.to_owned()),
            "policy" => policy_b64 = Some(val.to_owned()),
            "threshold" | "m" => {
                threshold = Some(val.parse::<usize>().map_err(|_| {
                    ManifestError::InvalidManifestField {
                        field: "threshold",
                        reason: format!("invalid threshold '{val}'"),
                    }
                })?);
            }
            "signer" => signers.push(val.to_owned()),
            "dht_slot" | "slot" => dht_slot = Some(val.to_owned()),
            "priority" | "trust" => {
                priority = val
                    .parse::<u32>()
                    .map_err(|_| ManifestError::InvalidManifestField {
                        field: "priority",
                        reason: format!("invalid trust priority '{val}'"),
                    })?
                    .clamp(1, 1000);
            }
            "salt" => dht_salt = val.to_owned(),
            "desc" | "description" => description = Some(val.to_owned()),
            "relay" | "nostr" => relays.push(val.to_owned()),
            "mirror" | "url" => mirrors.push(val.to_owned()),
            _ => {}
        }
    }

    let governance = if let Some(b64) = policy_b64 {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64.as_bytes())
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(b64.as_bytes()))
            .or_else(|_| base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()))
            .map_err(|e| ManifestError::InvalidManifestField {
                field: "policy",
                reason: format!("invalid base64url quorum policy: {e}"),
            })?;
        let pol: GovernancePolicy = serde_json::from_slice(&bytes)?;
        pol.validate()?;
        pol
    } else if !signers.is_empty() {
        let m = threshold.unwrap_or(1);
        let parsed_signers = signers
            .iter()
            .map(|s| parse_ed25519_pubkey(s))
            .collect::<Result<Vec<_>, _>>()?;
        let parsed_slot = match dht_slot {
            Some(ref s) => Some(parse_ed25519_pubkey(s)?),
            None => None,
        };
        GovernancePolicy::threshold_quorum(m, parsed_signers, parsed_slot)?
    } else if let Some(pk) = pk_raw {
        let raw_pk = parse_ed25519_pubkey(&pk)?;
        GovernancePolicy::single_key(&raw_pk)
    } else {
        return Err(ManifestError::InvalidManifestField {
            field: "pk",
            reason: "raivo://subscribe link must include pk=<key>, policy=<base64url>, or signer=<key>"
                .into(),
        });
    };

    let alias = alias.unwrap_or_else(|| {
        governance
            .canonical_id()
            .map(|id| {
                let short: String = id.chars().take(18).collect();
                format!("Curator {short}")
            })
            .unwrap_or_else(|_| "Community Curator".to_owned())
    });

    let invite = CuratorInvite {
        alias,
        governance,
        description,
        trust_priority: priority,
        dht_salt,
        nostr_relays: dedup_non_empty(&relays),
        mirror_urls: dedup_non_empty(&mirrors),
        local_shard_dir: None,
    };
    invite.validate()?;
    Ok(invite)
}

fn parse_pack_params(params: &[(String, String)]) -> Result<RaivoLink, ManifestError> {
    let mut url: Option<String> = None;
    let mut data_b64: Option<String> = None;
    let mut name: Option<String> = None;

    for (k, v) in params {
        let key = k.to_ascii_lowercase();
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "url" | "src" => url = Some(val.to_owned()),
            "data" => data_b64 = Some(val.to_owned()),
            "name" | "title" => name = Some(val.to_owned()),
            _ => {}
        }
    }

    if let Some(b64) = data_b64 {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64.as_bytes())
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(b64.as_bytes()))
            .map_err(|e| ManifestError::InvalidManifestField {
                field: "data",
                reason: format!("invalid base64url curator pack data: {e}"),
            })?;
        let pack: CuratorPack = serde_json::from_slice(&bytes)?;
        pack.validate()?;
        return Ok(RaivoLink::PackInline(pack));
    }

    if let Some(pack_url) = url {
        let low = pack_url.to_ascii_lowercase();
        if !low.starts_with("http://") && !low.starts_with("https://") {
            return Err(ManifestError::InvalidManifestField {
                field: "url",
                reason: "curator pack URL must start with http:// or https://".into(),
            });
        }
        return Ok(RaivoLink::PackUrl {
            url: pack_url,
            name,
        });
    }

    Err(ManifestError::InvalidManifestField {
        field: "pack",
        reason: "raivo://pack link must include either url=<https://...> or data=<base64url>"
            .into(),
    })
}

/// Downloads and validates a remote [`CuratorPack`] JSON over HTTP, HTTPS, or Tor `.onion`
/// (enforcing SOCKS5h for `.onion` hosts and capping payload size at [`MAX_CURATOR_PACK_BYTES`]).
pub fn fetch_curator_pack_from_url(
    url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<CuratorPack, ManifestError> {
    let body = fetch_http_bytes(url, socks5_proxy, timeout, MAX_CURATOR_PACK_BYTES)?;
    let pack: CuratorPack = serde_json::from_slice(&body)?;
    pack.validate()?;
    Ok(pack)
}

fn dedup_non_empty(values: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for v in values {
        let trimmed = v.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn parse_query_params(query: &str) -> Result<Vec<(String, String)>, ManifestError> {
    let mut out = Vec::new();
    let trimmed = query.split('#').next().unwrap_or(query);
    for pair in trimmed.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        out.push((percent_decode(raw_k)?, percent_decode(raw_v)?));
    }
    Ok(out)
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn percent_decode(input: &str) -> Result<String, ManifestError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(ManifestError::InvalidManifestField {
                        field: "uri",
                        reason: "truncated percent-encoding in raivo:// URI".into(),
                    });
                }
                let hi = from_hex_nibble(bytes[i + 1])?;
                let lo = from_hex_nibble(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| ManifestError::InvalidManifestField {
        field: "uri",
        reason: "non-UTF-8 percent-encoded bytes in raivo:// URI".into(),
    })
}

fn from_hex_nibble(b: u8) -> Result<u8, ManifestError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(ManifestError::InvalidManifestField {
            field: "uri",
            reason: "invalid hex escape in raivo:// URI".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use crate::keygen::CuratorKeypair;

    #[test]
    fn single_key_invite_roundtrips_cleanly_through_raivo_uri() {
        let kp = CuratorKeypair::generate().unwrap();
        let invite = CuratorInvite {
            alias: "Public Domain Classics & Science".into(),
            governance: GovernancePolicy::single_key(&kp.public_key_bytes()),
            description: Some("Verified EPUB + vector PDF starter library".into()),
            trust_priority: 85,
            dht_salt: "dlib:v1".into(),
            nostr_relays: vec!["wss://relay.example.invalid".into()],
            mirror_urls: vec!["https://mirror.example.invalid/manifest.json".into()],
            local_shard_dir: None,
        };

        let uri = invite.to_uri().unwrap();
        assert!(uri.starts_with("raivo://subscribe?"));
        assert!(uri.contains("pk=pk:"));

        let parsed = parse_raivo_uri(&uri).unwrap();
        match parsed {
            RaivoLink::Subscribe(got) => {
                assert_eq!(got.alias, invite.alias);
                assert_eq!(got.canonical_id().unwrap(), invite.canonical_id().unwrap());
                assert_eq!(got.description, invite.description);
                assert_eq!(got.trust_priority, 85);
                assert_eq!(got.nostr_relays, invite.nostr_relays);
                assert_eq!(got.mirror_urls, invite.mirror_urls);
            }
            other => panic!("expected Subscribe, got {other:?}"),
        }
    }

    #[test]
    fn quorum_invite_roundtrips_via_policy_and_signer_params() {
        let k1 = CuratorKeypair::generate().unwrap();
        let k2 = CuratorKeypair::generate().unwrap();
        let k3 = CuratorKeypair::generate().unwrap();
        let pol = GovernancePolicy::threshold_quorum(
            2,
            vec![
                k1.public_key_bytes(),
                k2.public_key_bytes(),
                k3.public_key_bytes(),
            ],
            None,
        )
        .unwrap();

        let invite = CuratorInvite {
            alias: "2-of-3 Community Collective".into(),
            governance: pol.clone(),
            description: Some("Multisig governance".into()),
            trust_priority: 95,
            dht_salt: "dlib:v1".into(),
            nostr_relays: vec![],
            mirror_urls: vec![],
            local_shard_dir: None,
        };
        let uri = invite.to_uri().unwrap();
        assert!(uri.contains("policy="));
        match parse_raivo_uri(&uri).unwrap() {
            RaivoLink::Subscribe(got) => {
                assert_eq!(got.canonical_id().unwrap(), pol.canonical_id().unwrap());
                assert_eq!(got.governance.required_threshold(), 2);
            }
            other => panic!("expected Subscribe, got {other:?}"),
        }

        // Also test human-authored `threshold=2&signer=...&signer=...` syntax
        let explicit_uri = format!(
            "raivo://subscribe?alias=Quorum+Feed&threshold=2&signer={}&signer={}&signer={}",
            k1.pkarr_uri(),
            k2.pkarr_uri(),
            k3.pkarr_uri()
        );
        match parse_raivo_uri(&explicit_uri).unwrap() {
            RaivoLink::Subscribe(got) => {
                assert_eq!(got.alias, "Quorum Feed");
                assert_eq!(got.canonical_id().unwrap(), pol.canonical_id().unwrap());
            }
            other => panic!("expected Subscribe, got {other:?}"),
        }
    }

    #[test]
    fn curator_pack_inline_uri_and_http_fetch_and_onion_guard() {
        let k1 = CuratorKeypair::generate().unwrap();
        let k2 = CuratorKeypair::generate().unwrap();
        let pack = CuratorPack {
            schema_version: CURATOR_PACK_SCHEMA_VERSION,
            pack_name: "Starter Pack".into(),
            description: Some("Verified public-domain feeds".into()),
            maintainer: Some("Community".into()),
            updated_at: Some(1_797_724_800),
            curators: vec![
                CuratorInvite {
                    alias: "Feed A".into(),
                    governance: GovernancePolicy::single_key(&k1.public_key_bytes()),
                    description: Some("Classics".into()),
                    trust_priority: 80,
                    dht_salt: "dlib:v1".into(),
                    nostr_relays: vec![],
                    mirror_urls: vec![],
                    local_shard_dir: None,
                },
                CuratorInvite {
                    alias: "Feed B".into(),
                    governance: GovernancePolicy::single_key(&k2.public_key_bytes()),
                    description: Some("Errata".into()),
                    trust_priority: 100,
                    dht_salt: "dlib:v1".into(),
                    nostr_relays: vec![],
                    mirror_urls: vec![],
                    local_shard_dir: None,
                },
            ],
        };

        // 1. Inline pack URI roundtrip
        let inline_uri = pack.to_inline_uri().unwrap();
        match parse_raivo_uri(&inline_uri).unwrap() {
            RaivoLink::PackInline(got) => assert_eq!(got, pack),
            other => panic!("expected PackInline, got {other:?}"),
        }

        // 2. Pack URL link parsing
        let pack_link = "raivo://pack?name=Starter&url=https%3A%2F%2Fexample.org%2Fpack.json";
        match parse_raivo_uri(pack_link).unwrap() {
            RaivoLink::PackUrl { url, name } => {
                assert_eq!(url, "https://example.org/pack.json");
                assert_eq!(name.as_deref(), Some("Starter"));
            }
            other => panic!("expected PackUrl, got {other:?}"),
        }

        // 3. Reject `.onion` pack URL without SOCKS5h proxy (DNS leak guard)
        let err = fetch_curator_pack_from_url(
            "http://examplelibraryv3onionaddress.onion/pack.json",
            None,
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(err.to_string().contains("SOCKS5h"));

        // 4. Live loopback HTTP fetch & validation
        let body = pack.to_json_pretty().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });

        let fetched = fetch_curator_pack_from_url(
            &format!("http://{addr}/starter-pack.json"),
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        srv.join().unwrap();
        assert_eq!(fetched, pack);
    }

    #[test]
    fn parse_raivo_uri_handles_multibyte_utf8_without_panicking() {
        for input in [
            "Āāēīūčģķļņšž",
            "Lāčplēsis.epub",
            "русскийязык",
            "中文测试日期",
            "🔥📚🎉✨🚀",
            "raivoĀ://subscribe?foo=bar",
        ] {
            assert!(
                parse_raivo_uri(input).is_err(),
                "expected Err (not panic) for {input:?}"
            );
        }
    }
}
