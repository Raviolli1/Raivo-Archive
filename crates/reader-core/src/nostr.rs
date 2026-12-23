//! Decentralized **Nostr Community Curator Directory** (`NIP-78` `kind: 30078`) and
//! **NIP-35 Torrent Feeds** (`kind: 2003` + optional `NIP-50` relay search).
//!
//! Architecture & safety invariants:
//! - Zero central directory server: users subscribe to any combination of public, community,
//!   self-hosted, or Tor `.onion` Nostr relays (`wss://` / `ws://`, honoring `SOCKS5h`).
//! - Cryptographic verification: every Nostr event is strictly verified for both its NIP-01
//!   SHA-256 `id` and BIP-340 Schnorr `sig` before parsing.
//! - Remote Nostr directory invites always strip `local_shard_dir` so untrusted relay events
//!   cannot reference arbitrary local filesystem paths.
//! - Local Nostr publishing identity (`nostr_identity.json`) is stored with `0600` Unix
//!   permissions and its secret key is never exposed over IPC.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use manifest::{
    generate_nostr_secret_key, nostr_pubkey_hex, parse_raivo_uri, sign_nostr_event,
    verify_nostr_event, CuratorInvite, FederatedSearchHit, NostrEvent, NostrRelayClient,
    RaivoLink, WorkMirrorSource,
};
use serde::{Deserialize, Serialize};
use tantivy_p2p_vfs::{CatalogDocument, SearchQuery};

use crate::error::ReaderCoreError;
use crate::seeder::CachedBookEntry;

/// NIP-35 BitTorrent torrent index event kind.
pub const NOSTR_TORRENT_KIND: u32 = 2003;
/// NIP-78 addressable application-specific event kind used for the Raivo Community Curator Directory.
pub const NOSTR_DIRECTORY_KIND: u32 = 30078;
/// Hashtag identifying Raivo Archive events on Nostr relays.
pub const RAIVO_APP_TAG: &str = "raivo-archive";
/// Hashtag identifying Raivo Curator Directory listings (`kind: 30078`).
pub const RAIVO_DIRECTORY_TAG: &str = "raivo-curator";
/// Addressable `d`-tag prefix for Raivo Curator Directory listings (`raivo-curator:<canonical_id>`).
pub const RAIVO_DIRECTORY_D_PREFIX: &str = "raivo-curator:";
/// Default trust priority for Nostr NIP-35 torrent hits (below signed Curators so signed errata win).
pub const DEFAULT_NOSTR_TRUST_PRIORITY: u32 = 35;

/// Book-related NIP-35 `#t` query tags used on non-NIP-50 relays.
const BOOK_QUERY_TAGS: &[&str] = &[
    "books",
    "book",
    "ebook",
    "ebooks",
    "epub",
    "pdf",
    "academic",
    "literature",
    "raivo-archive",
];

/// Book/document extensions accepted when `books_only` filtering is active.
const BOOK_FILE_EXTENSIONS: &[&str] = &[
    "epub", "pdf", "djvu", "mobi", "azw3", "fb2", "cbz", "cbr", "lit", "rtf",
];

/// Book/academic `#t` or `tcat` keywords accepted when `books_only` filtering is active.
const BOOK_CATEGORY_KEYWORDS: &[&str] = &[
    "book",
    "books",
    "ebook",
    "ebooks",
    "epub",
    "pdf",
    "djvu",
    "mobi",
    "literature",
    "academic",
    "textbook",
    "textbooks",
    "science",
    "paper",
    "papers",
    "arxiv",
    "gutenberg",
    "oapen",
    "scihub",
    "libgen",
    "raivo-archive",
    "magazine",
    "comics",
    "manga",
    "nonfiction",
    "fiction",
];

const STEM_KEYWORDS: &[&str] = &[
    "stem",
    "arxiv",
    "academic",
    "science",
    "physics",
    "mathematics",
    "math",
    "computer science",
    "engineering",
    "biology",
    "chemistry",
    "textbook",
    "paper",
    "oapen",
    "scihub",
];

/// Persisted configuration for one subscribed Nostr relay.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrRelaySubscription {
    pub id: String,
    pub alias: String,
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When `true`, query this relay for NIP-35 (`kind: 2003`) torrents during Discover search.
    #[serde(default = "default_true")]
    pub nip35_enabled: bool,
    /// When `true`, query & publish Community Curator Directory (`kind: 30078`) listings on this relay.
    #[serde(default = "default_true")]
    pub directory_enabled: bool,
    /// Whether this relay advertises NIP-50 full-text search (`supported_nips` contains `50`).
    #[serde(default)]
    pub supports_nip50: bool,
    /// When `true`, restrict NIP-35 torrent hits to books/ebooks/academic documents.
    #[serde(default = "default_true")]
    pub books_only: bool,
    #[serde(default = "default_nostr_priority")]
    pub trust_priority: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_nostr_priority() -> u32 {
    DEFAULT_NOSTR_TRUST_PRIORITY
}

/// Curated 1-click Nostr relay preset exposed in the Sources tab.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrRelayPreset {
    pub id: String,
    pub alias: String,
    pub url: String,
    pub description: String,
    pub supports_nip50: bool,
    pub already_added: bool,
}

/// Persisted Nostr relay list (`nostr_relays.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrRelayStore {
    pub schema_version: u32,
    #[serde(default)]
    pub relays: Vec<NostrRelaySubscription>,
}

impl Default for NostrRelayStore {
    fn default() -> Self {
        Self {
            schema_version: 1,
            relays: Vec::new(),
        }
    }
}

impl NostrRelayStore {
    pub fn load_or_default(path: &Path) -> Result<Self, ReaderCoreError> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let raw = fs::read(path)?;
        let mut store: Self = serde_json::from_slice(&raw)?;
        if store.schema_version == 0 {
            store.schema_version = 1;
        }
        Ok(store)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ReaderCoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn upsert(&mut self, sub: NostrRelaySubscription) {
        if let Some(existing) = self
            .relays
            .iter_mut()
            .find(|r| r.id == sub.id || normalize_relay_url(&r.url) == normalize_relay_url(&sub.url))
        {
            *existing = sub;
        } else {
            self.relays.push(sub);
        }
    }

    pub fn remove(&mut self, id_or_url: &str) -> bool {
        let before = self.relays.len();
        let norm = normalize_relay_url(id_or_url);
        self.relays
            .retain(|r| r.id != id_or_url && normalize_relay_url(&r.url) != norm);
        self.relays.len() != before
    }

    pub fn find(&self, id: &str) -> Option<&NostrRelaySubscription> {
        self.relays.iter().find(|r| r.id == id)
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut NostrRelaySubscription> {
        self.relays.iter_mut().find(|r| r.id == id)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> bool {
        if let Some(r) = self.find_mut(id) {
            r.enabled = enabled;
            true
        } else {
            false
        }
    }

    pub fn update_options(
        &mut self,
        id: &str,
        enabled: Option<bool>,
        nip35_enabled: Option<bool>,
        directory_enabled: Option<bool>,
        books_only: Option<bool>,
    ) -> bool {
        if let Some(r) = self.find_mut(id) {
            if let Some(v) = enabled {
                r.enabled = v;
            }
            if let Some(v) = nip35_enabled {
                r.nip35_enabled = v;
            }
            if let Some(v) = directory_enabled {
                r.directory_enabled = v;
            }
            if let Some(v) = books_only {
                r.books_only = v;
            }
            true
        } else {
            false
        }
    }
}

/// Persisted local Nostr publisher keypair (`nostr_identity.json`, `0600` on Unix).
/// Only the public key is ever exposed over IPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrIdentityStore {
    pub schema_version: u32,
    pub secret_key_hex: String,
    pub pubkey_hex: String,
}

/// Safe public view of the local Nostr publisher identity exposed to the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrIdentityView {
    pub pubkey_hex: String,
    pub short_pubkey: String,
}

impl NostrIdentityStore {
    pub fn load_or_generate(path: &Path) -> Result<Self, ReaderCoreError> {
        if path.is_file() {
            let raw = fs::read(path)?;
            let loaded: Self = serde_json::from_slice(&raw)?;
            let sk = loaded.secret_key_bytes()?;
            let derived_pk = nostr_pubkey_hex(&sk)?;
            if derived_pk.eq_ignore_ascii_case(&loaded.pubkey_hex) {
                return Ok(loaded);
            }
        }
        let sk = generate_nostr_secret_key()?;
        let pk = nostr_pubkey_hex(&sk)?;
        let store = Self {
            schema_version: 1,
            secret_key_hex: hex::encode(sk),
            pubkey_hex: pk,
        };
        store.save_atomic(path)?;
        Ok(store)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ReaderCoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn secret_key_bytes(&self) -> Result<[u8; 32], ReaderCoreError> {
        let bytes = hex::decode(self.secret_key_hex.trim()).map_err(|e| {
            ReaderCoreError::InvalidRequest(format!("corrupt local Nostr secret key: {e}"))
        })?;
        let arr: [u8; 32] = bytes.try_into().map_err(|_| {
            ReaderCoreError::InvalidRequest("local Nostr secret key must be 32 bytes".into())
        })?;
        Ok(arr)
    }

    pub fn view(&self) -> NostrIdentityView {
        let short = if self.pubkey_hex.chars().count() >= 16 {
            let head: String = self.pubkey_hex.chars().take(8).collect();
            let tail: String = self
                .pubkey_hex
                .chars()
                .rev()
                .take(6)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{head}…{tail}")
        } else {
            self.pubkey_hex.clone()
        };
        NostrIdentityView {
            pubkey_hex: self.pubkey_hex.clone(),
            short_pubkey: short,
        }
    }
}

/// Community-announced Raivo Curator discovered via Nostr `kind: 30078` events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrDirectoryCurator {
    pub canonical_id: String,
    pub invite: CuratorInvite,
    /// Distinct verified Nostr publisher pubkeys announcing this curator (decentralized corroboration).
    pub announced_by_pubkeys: Vec<String>,
    pub relays_seen_on: Vec<String>,
    pub latest_created_at: u64,
    pub event_id: String,
    pub already_subscribed: bool,
}

/// Summary returned after refreshing the decentralized Nostr Community Curator Directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrDirectoryRefreshReport {
    pub relays_queried: usize,
    pub relays_succeeded: usize,
    pub relays_failed: Vec<String>,
    pub curators: Vec<NostrDirectoryCurator>,
}

/// Summary returned after publishing a BIP-340 signed Nostr event (directory or NIP-35 torrent).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrPublishReport {
    pub event_id: String,
    pub publisher_pubkey: String,
    pub accepted_relays: Vec<String>,
    pub rejected_relays: Vec<String>,
}

/// Result of probing a Nostr relay before subscribing.
#[derive(Debug, Clone)]
pub struct NostrRelayProbe {
    pub detected_name: Option<String>,
    pub supports_nip50: bool,
}

/// Curated 1-click public Nostr relays verified for NIP-35 torrents & NIP-78 directory use.
pub fn builtin_nostr_relay_presets(store: &NostrRelayStore) -> Vec<NostrRelayPreset> {
    let presets = vec![
        (
            "ditto-pub",
            "Ditto Search Relay",
            "wss://relay.ditto.pub",
            "Public NIP-50 full-text search relay carrying live NIP-35 EPUB/PDF torrents and free Community Curator Directory listings.",
            true,
        ),
        (
            "nos-lol",
            "nos.lol",
            "wss://nos.lol",
            "High-reliability public Nostr relay for NIP-35 torrent feeds and decentralized Raivo Curator announcements.",
            false,
        ),
        (
            "primal-net",
            "Primal Public Relay",
            "wss://relay.primal.net",
            "Fast global public relay mirroring NIP-35 torrent events and community directory listings.",
            false,
        ),
        (
            "snort-social",
            "Snort Relay",
            "wss://relay.snort.social",
            "European public Nostr relay providing redundant NIP-35 torrent & directory discovery.",
            false,
        ),
    ];

    presets
        .into_iter()
        .map(|(id, alias, url, desc, supports_nip50)| {
            let norm = normalize_relay_url(url);
            let already_added = store
                .relays
                .iter()
                .any(|r| r.id == id || normalize_relay_url(&r.url) == norm);
            NostrRelayPreset {
                id: id.to_owned(),
                alias: alias.to_owned(),
                url: url.to_owned(),
                description: desc.to_owned(),
                supports_nip50,
                already_added,
            }
        })
        .collect()
}

/// Normalizes a Nostr relay URL for deduplication (trim, lowercase scheme/host, strip trailing `/`).
pub fn normalize_relay_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    trimmed.to_ascii_lowercase()
}

/// Probes a Nostr relay via NIP-11 (`Accept: application/nostr+json`) and falls back to a
/// minimal WebSocket handshake if NIP-11 is not served.
pub fn probe_nostr_relay(
    relay_url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<NostrRelayProbe, ReaderCoreError> {
    let trimmed = relay_url.trim();
    if !trimmed.starts_with("wss://") && !trimmed.starts_with("ws://") {
        return Err(ReaderCoreError::InvalidRequest(
            "Nostr relay URL must start with wss:// or ws://".into(),
        ));
    }
    let client = match socks5_proxy {
        Some(proxy) => NostrRelayClient::with_socks5_proxy(trimmed, proxy, timeout),
        None => NostrRelayClient::new(trimmed, timeout),
    };

    if let Ok(info) = client.fetch_nip11_info() {
        let supports_nip50 = info.supports_nip50();
        return Ok(NostrRelayProbe {
            detected_name: info.name,
            supports_nip50,
        });
    }

    // Fallback: verify raw WebSocket NIP-01 reachability directly (e.g. local/minimal relays)
    let _ = client.query_events(&[serde_json::json!({"kinds": [NOSTR_TORRENT_KIND], "limit": 1})], 1)?;
    Ok(NostrRelayProbe {
        detected_name: None,
        supports_nip50: false,
    })
}

/// Constructs a new [`NostrRelaySubscription`] with a clean deterministic ID slug.
#[allow(clippy::too_many_arguments)]
pub fn make_nostr_relay_subscription(
    id: Option<String>,
    alias: String,
    url: String,
    nip35_enabled: bool,
    directory_enabled: bool,
    supports_nip50: bool,
    books_only: bool,
) -> NostrRelaySubscription {
    let clean_id = id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| slugify_id(&alias, &url));
    NostrRelaySubscription {
        id: clean_id,
        alias,
        url,
        enabled: true,
        nip35_enabled,
        directory_enabled,
        supports_nip50,
        books_only,
        trust_priority: DEFAULT_NOSTR_TRUST_PRIORITY,
        last_checked_at: Some(now_unix_secs()),
        last_error: None,
    }
}

// ============================================================================
// NIP-35 Torrent Feed Querying & Parsing (`kind: 2003`)
// ============================================================================

/// Queries one subscribed Nostr relay for NIP-35 (`kind: 2003`) torrent events matching `query`.
///
/// Uses NIP-50 `search` filters when the relay advertises NIP-50 and a search term is provided;
/// falls back to `#t` book-category filters (and local full-text/facet filtering) on standard relays.
pub fn search_nostr_nip35_relay(
    relay: &NostrRelaySubscription,
    query: &SearchQuery,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<Vec<FederatedSearchHit>, ReaderCoreError> {
    let client = match socks5_proxy {
        Some(proxy) => NostrRelayClient::with_socks5_proxy(&relay.url, proxy, timeout),
        None => NostrRelayClient::new(&relay.url, timeout),
    };

    let search_term = build_nostr_search_term(query);
    let filters = if let Some(ref term) = search_term {
        if relay.supports_nip50 {
            vec![serde_json::json!({
                "kinds": [NOSTR_TORRENT_KIND],
                "search": term,
                "limit": 60
            })]
        } else if relay.books_only {
            vec![
                serde_json::json!({
                    "kinds": [NOSTR_TORRENT_KIND],
                    "#t": BOOK_QUERY_TAGS,
                    "limit": 80
                }),
                serde_json::json!({
                    "kinds": [NOSTR_TORRENT_KIND],
                    "limit": 40
                }),
            ]
        } else {
            vec![serde_json::json!({
                "kinds": [NOSTR_TORRENT_KIND],
                "limit": 80
            })]
        }
    } else if relay.books_only {
        vec![
            serde_json::json!({
                "kinds": [NOSTR_TORRENT_KIND],
                "#t": BOOK_QUERY_TAGS,
                "limit": 60
            }),
            serde_json::json!({
                "kinds": [NOSTR_TORRENT_KIND],
                "limit": 30
            }),
        ]
    } else {
        vec![serde_json::json!({
            "kinds": [NOSTR_TORRENT_KIND],
            "limit": 60
        })]
    };

    let events = client.query_events(&filters, 120)?;
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut hits: Vec<FederatedSearchHit> = Vec::new();

    for ev in events {
        if !seen_ids.insert(ev.id.clone()) {
            continue;
        }
        let Some(mut parsed) = parse_nip35_torrent_event(&ev, relay) else {
            continue;
        };
        if !matches_query_facets(&parsed.doc, &ev, query) {
            continue;
        }
        parsed.score = score_nip35_hit(&parsed.doc, &ev, query);
        hits.push(parsed);
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(hits)
}

#[derive(Debug, Clone)]
struct ParsedNip35File {
    path: String,
    size: u64,
    ext: Option<String>,
    sha256: Option<String>,
    bt2_root: Option<String>,
}

/// Parses and cryptographically validates a single NIP-35 (`kind: 2003`) event into a unified
/// [`FederatedSearchHit`] carrying a `source_kind = "nostr"` [`WorkMirrorSource`].
pub fn parse_nip35_torrent_event(
    event: &NostrEvent,
    relay: &NostrRelaySubscription,
) -> Option<FederatedSearchHit> {
    if event.kind != NOSTR_TORRENT_KIND || verify_nostr_event(event).is_err() {
        return None;
    }

    let mut v1_infohash: Option<String> = None;
    let mut v2_infohash: Option<String> = None;
    let mut trackers: Vec<String> = Vec::new();
    let mut files: Vec<ParsedNip35File> = Vec::new();
    let mut hashtags: Vec<String> = Vec::new();
    let mut tcat_tokens: Vec<String> = Vec::new();
    let mut newznab_book = false;
    let mut isbn13: Option<String> = None;
    let mut doi: Option<String> = None;
    let mut explicit_title: Option<String> = None;
    let mut explicit_author: Option<String> = None;
    let mut explicit_lang: Option<String> = None;
    let mut explicit_year: Option<i64> = None;

    for tag in &event.tags {
        let Some(k) = tag.first().map(String::as_str) else {
            continue;
        };
        let v = tag.get(1).map(|s| s.trim()).unwrap_or("");
        if v.is_empty() {
            continue;
        }
        match k {
            "x" | "btih" | "btmh" | "infohash" => {
                if let Some(h2) = normalize_v2_hash(v) {
                    if v2_infohash.is_none() {
                        v2_infohash = Some(h2);
                    }
                } else if let Some(h1) = normalize_v1_hash(v) {
                    if v1_infohash.is_none() {
                        v1_infohash = Some(h1);
                    }
                }
            }
            "title" | "name" => {
                if explicit_title.is_none() {
                    explicit_title = Some(v.to_owned());
                }
            }
            "author" => {
                if explicit_author.is_none() {
                    explicit_author = Some(v.to_owned());
                }
            }
            "language" | "lang" => {
                if explicit_lang.is_none() {
                    explicit_lang = normalize_language(v);
                }
            }
            "l" => {
                if explicit_lang.is_none()
                    && tag
                        .get(2)
                        .map(|ns| ns.eq_ignore_ascii_case("ISO-639-1"))
                        .unwrap_or(false)
                {
                    explicit_lang = normalize_language(v);
                }
            }
            "year" => {
                if explicit_year.is_none() {
                    explicit_year = v.parse::<i64>().ok().filter(|y| (1450..=2035).contains(y));
                }
            }
            "tracker" => {
                if is_safe_tracker_url(v)
                    && trackers.len() < 12
                    && !trackers.iter().any(|existing| existing == v)
                {
                    trackers.push(v.to_owned());
                }
            }
            "file" => {
                if let Some(parsed) = parse_nip35_file_tag(tag) {
                    files.push(parsed);
                }
            }
            "t" => {
                let low = v.to_ascii_lowercase();
                if !hashtags.iter().any(|t| t == &low) {
                    hashtags.push(low);
                }
            }
            "i" => {
                let low = v.to_ascii_lowercase();
                if let Some(rest) = low.strip_prefix("tcat:") {
                    for part in rest.split([',', '/', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
                        tcat_tokens.push(part.to_owned());
                    }
                } else if let Some(rest) = low.strip_prefix("newznab:") {
                    if let Ok(code) = rest.trim().parse::<u32>() {
                        if (7000..=7999).contains(&code) {
                            newznab_book = true;
                        }
                    }
                } else if let Some(rest) = low
                    .strip_prefix("isbn13:")
                    .or_else(|| low.strip_prefix("isbn:"))
                {
                    let digits: String = rest.chars().filter(char::is_ascii_digit).collect();
                    if digits.len() == 13 && isbn13.is_none() {
                        isbn13 = Some(digits);
                    }
                } else if let Some(rest) = low.strip_prefix("doi:") {
                    let clean = rest.trim();
                    if !clean.is_empty() && doi.is_none() {
                        doi = Some(clean.to_owned());
                    }
                }
            }
            _ => {}
        }
    }

    // A NIP-35 torrent event MUST carry at least one valid BitTorrent v1 or v2 infohash
    if v1_infohash.is_none() && v2_infohash.is_none() {
        return None;
    }

    // Pick best book file (preferring epub -> pdf -> other book formats)
    let best_book_file = select_best_book_file(&files);
    let has_book_ext_in_title = explicit_title
        .as_deref()
        .map(title_hints_book_extension)
        .unwrap_or(false);
    let has_book_tag = newznab_book
        || hashtags
            .iter()
            .chain(tcat_tokens.iter())
            .any(|tok| BOOK_CATEGORY_KEYWORDS.contains(&tok.as_str()));

    let is_book_candidate = best_book_file.is_some() || has_book_tag || has_book_ext_in_title;
    if relay.books_only && !is_book_candidate {
        return None;
    }

    let raw_title = explicit_title
        .or_else(|| {
            best_book_file
                .as_ref()
                .map(|f| filename_stem_as_title(&f.path))
        })
        .or_else(|| {
            event
                .content
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|s| s.chars().take(160).collect())
        })
        .unwrap_or_else(|| "Untitled Nostr Torrent".to_owned());

    let (title, inferred_author) = split_title_and_author(&raw_title, explicit_author);
    let year = explicit_year.or_else(|| extract_year_hint(&raw_title));

    let format = best_book_file
        .as_ref()
        .and_then(|f| f.ext.clone())
        .or_else(|| infer_format_from_text(&raw_title, &hashtags))
        .unwrap_or_else(|| "epub".to_owned());

    let total_size: u64 = if let Some(ref bf) = best_book_file {
        if bf.size > 0 {
            bf.size
        } else {
            files.iter().map(|f| f.size).sum()
        }
    } else {
        files.iter().map(|f| f.size).sum()
    };

    let file_sha256 = best_book_file.as_ref().and_then(|f| f.sha256.clone());
    let bt2_merkle_root = best_book_file
        .as_ref()
        .and_then(|f| f.bt2_root.clone())
        .or_else(|| v2_infohash.clone());

    let is_stem = doi.is_some()
        || hashtags
            .iter()
            .chain(tcat_tokens.iter())
            .any(|t| STEM_KEYWORDS.contains(&t.as_str()));

    let work_cluster_id = format!(
        "nostr:{}:{}",
        relay.id,
        v2_infohash
            .as_deref()
            .or(v1_infohash.as_deref())
            .unwrap_or(&event.id)
    );

    let doc = CatalogDocument {
        work_cluster_id,
        title,
        author: inferred_author,
        isbn13,
        doi,
        language: explicit_lang,
        format,
        year,
        is_stem,
        filesize: total_size,
        demand_score: 0.0,
        file_sha256,
        file_md5: None,
        bt2_merkle_root,
        v1_infohash: v1_infohash.clone(),
        v2_infohash: v2_infohash.clone(),
        collection_name: Some(format!("Nostr NIP-35 ({})", relay.alias)),
        oa_pdf_url: None,
        retrieval_json: None,
    };

    let mut mirror = WorkMirrorSource::from_doc(&relay.alias, "nostr", &doc);
    mirror.trackers = trackers;
    mirror.nostr_event_id = Some(event.id.clone());

    Some(FederatedSearchHit {
        score: 1.0,
        primary_curator: relay.alias.clone(),
        primary_shard_id: format!("nostr:{}", relay.id),
        primary_trust_priority: relay.trust_priority,
        curators_vouching: vec![relay.alias.clone()],
        doc,
        sources: vec![mirror],
    })
}

/// Handles all 3 NIP-35 `file` tag conventions observed in the wild:
/// 1. Standard: `["file", "book.epub", "525683"]`
/// 2. Legacy semicolon-delimited: `["file", "book.pdf;107929803"]`
/// 3. Extended with hashes: `["file", "path/book.epub", "525683", "<sha256>", "<bt2_root>"]`
fn parse_nip35_file_tag(tag: &[String]) -> Option<ParsedNip35File> {
    let raw_name = tag.get(1)?.trim();
    if raw_name.is_empty() {
        return None;
    }
    let (path, size) = if let Some(size_str) = tag.get(2).map(|s| s.trim()).filter(|s| !s.is_empty())
    {
        (raw_name.to_owned(), size_str.parse::<u64>().unwrap_or(0))
    } else if let Some((p, sz)) = raw_name.rsplit_once(';') {
        if let Ok(parsed_sz) = sz.trim().parse::<u64>() {
            (p.trim().to_owned(), parsed_sz)
        } else {
            (raw_name.to_owned(), 0)
        }
    } else {
        (raw_name.to_owned(), 0)
    };

    let ext = Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let sha256 = tag
        .get(3)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let bt2_root = tag
        .get(4)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));

    Some(ParsedNip35File {
        path,
        size,
        ext,
        sha256,
        bt2_root,
    })
}

fn select_best_book_file(files: &[ParsedNip35File]) -> Option<ParsedNip35File> {
    let mut candidates: Vec<(u8, u64, &ParsedNip35File)> = files
        .iter()
        .filter_map(|f| {
            let ext = f.ext.as_deref()?;
            let rank = match ext {
                "epub" => 0,
                "pdf" => 1,
                "djvu" => 2,
                "mobi" | "azw3" => 3,
                "fb2" | "cbz" | "cbr" | "lit" | "rtf" | "txt" => 4,
                _ => return None,
            };
            Some((rank, f.size, f))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    candidates.into_iter().next().map(|(_, _, f)| f.clone())
}

// ============================================================================
// Nostr Community Curator Directory (`NIP-78` `kind: 30078`)
// ============================================================================

/// Parses & validates a single `kind: 30078` Nostr Community Curator Directory event.
///
/// Security invariants:
/// - Strictly verifies NIP-01 `id` + BIP-340 Schnorr `sig`.
/// - Parses either a canonical [`CuratorInvite`] JSON payload or a `raivo://subscribe?...` URI.
/// - Validates the curator's Ed25519 / M-of-N governance policy.
/// - Strips `local_shard_dir` so untrusted remote Nostr relays cannot inject local filesystem paths.
pub fn parse_curator_directory_event(event: &NostrEvent) -> Option<CuratorInvite> {
    if event.kind != NOSTR_DIRECTORY_KIND || verify_nostr_event(event).is_err() {
        return None;
    }

    let trimmed = event.content.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut invite: CuratorInvite = if trimmed.starts_with('{') {
        serde_json::from_str(trimmed).ok()?
    } else if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("raivo://"))
    {
        match parse_raivo_uri(trimmed).ok()? {
            RaivoLink::Subscribe(inv) => inv,
            RaivoLink::PackUrl { .. } | RaivoLink::PackInline(_) => return None,
        }
    } else {
        return None;
    };

    // Never accept a local disk path from a remote Nostr directory event
    invite.local_shard_dir = None;
    invite.validate().ok()?;

    let canonical_id = invite.canonical_id().ok()?;
    if let Some(d_val) = event.first_tag_value("d") {
        if let Some(d_id) = d_val.strip_prefix(RAIVO_DIRECTORY_D_PREFIX) {
            if !d_id.eq_ignore_ascii_case(&canonical_id) {
                return None;
            }
        }
    }

    Some(invite)
}

/// Queries all enabled Nostr directory relays in parallel for community-announced Raivo Curators
/// (`kind: 30078`, `#t: ["raivo-curator"]`), verifies every event, and aggregates distinct
/// publisher pubkeys & mirrors per `canonical_id`.
pub fn discover_nostr_community_curators(
    relays: &[NostrRelaySubscription],
    subscribed_canonical_ids: &HashSet<String>,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> NostrDirectoryRefreshReport {
    let active_relays: Vec<&NostrRelaySubscription> = relays
        .iter()
        .filter(|r| r.enabled && r.directory_enabled)
        .collect();

    if active_relays.is_empty() {
        return NostrDirectoryRefreshReport {
            relays_queried: 0,
            relays_succeeded: 0,
            relays_failed: Vec::new(),
            curators: Vec::new(),
        };
    }

    let filter = serde_json::json!({
        "kinds": [NOSTR_DIRECTORY_KIND],
        "#t": [RAIVO_DIRECTORY_TAG],
        "limit": 100
    });

    let results: Vec<(String, String, Result<Vec<NostrEvent>, String>)> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = active_relays
                .iter()
                .map(|relay| {
                    let url = relay.url.clone();
                    let alias = relay.alias.clone();
                    let flt = filter.clone();
                    scope.spawn(move || {
                        let client = match socks5_proxy {
                            Some(proxy) => NostrRelayClient::with_socks5_proxy(&url, proxy, timeout),
                            None => NostrRelayClient::new(&url, timeout),
                        };
                        let res = client.query_events(&[flt], 150).map_err(|e| e.to_string());
                        (alias, url, res)
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });

    let relays_queried = results.len();
    let mut relays_succeeded = 0usize;
    let mut relays_failed: Vec<String> = Vec::new();

    // Per (canonical_id, publisher_pubkey), keep the newest addressable event so updates replace old versions
    let mut latest_by_cid_and_pub: HashMap<(String, String), (NostrEvent, CuratorInvite, Vec<String>)> =
        HashMap::new();

    for (relay_alias, _relay_url, res) in results {
        match res {
            Ok(events) => {
                relays_succeeded += 1;
                for ev in events {
                    let Some(invite) = parse_curator_directory_event(&ev) else {
                        continue;
                    };
                    let Ok(cid) = invite.canonical_id() else {
                        continue;
                    };
                    let key = (cid, ev.pubkey.to_ascii_lowercase());
                    match latest_by_cid_and_pub.get_mut(&key) {
                        Some((prev_ev, prev_inv, seen_relays)) => {
                            if !seen_relays.iter().any(|r| r == &relay_alias) {
                                seen_relays.push(relay_alias.clone());
                            }
                            if ev.created_at > prev_ev.created_at {
                                *prev_ev = ev;
                                *prev_inv = invite;
                            }
                        }
                        None => {
                            latest_by_cid_and_pub
                                .insert(key, (ev, invite, vec![relay_alias.clone()]));
                        }
                    }
                }
            }
            Err(err) => {
                relays_failed.push(format!("{relay_alias}: {err}"));
            }
        }
    }

    // Aggregate across distinct Nostr publishers by canonical curator ID
    let mut by_cid: HashMap<String, NostrDirectoryCurator> = HashMap::new();
    for ((cid, publisher_pk), (ev, invite, seen_relays)) in latest_by_cid_and_pub {
        match by_cid.get_mut(&cid) {
            Some(entry) => {
                if !entry.announced_by_pubkeys.iter().any(|p| p == &publisher_pk) {
                    entry.announced_by_pubkeys.push(publisher_pk);
                }
                for r in seen_relays {
                    if !entry.relays_seen_on.iter().any(|x| x == &r) {
                        entry.relays_seen_on.push(r);
                    }
                }
                for m in &invite.mirror_urls {
                    if !entry.invite.mirror_urls.iter().any(|x| x == m) {
                        entry.invite.mirror_urls.push(m.clone());
                    }
                }
                for r in &invite.nostr_relays {
                    if !entry.invite.nostr_relays.iter().any(|x| x == r) {
                        entry.invite.nostr_relays.push(r.clone());
                    }
                }
                if ev.created_at > entry.latest_created_at {
                    entry.latest_created_at = ev.created_at;
                    entry.event_id = ev.id;
                    if entry.invite.description.is_none() && invite.description.is_some() {
                        entry.invite.description = invite.description;
                    }
                }
            }
            None => {
                let already_subscribed = subscribed_canonical_ids.contains(&cid);
                by_cid.insert(
                    cid.clone(),
                    NostrDirectoryCurator {
                        canonical_id: cid,
                        invite,
                        announced_by_pubkeys: vec![publisher_pk],
                        relays_seen_on: seen_relays,
                        latest_created_at: ev.created_at,
                        event_id: ev.id,
                        already_subscribed,
                    },
                );
            }
        }
    }

    let mut curators: Vec<NostrDirectoryCurator> = by_cid.into_values().collect();
    curators.sort_by(|a, b| {
        b.announced_by_pubkeys
            .len()
            .cmp(&a.announced_by_pubkeys.len())
            .then_with(|| b.latest_created_at.cmp(&a.latest_created_at))
            .then_with(|| a.invite.alias.cmp(&b.invite.alias))
    });

    NostrDirectoryRefreshReport {
        relays_queried,
        relays_succeeded,
        relays_failed,
        curators,
    }
}

/// Builds a BIP-340 signed NIP-78 (`kind: 30078`) Community Curator Directory announcement.
pub fn build_curator_directory_event(
    secret_key: &[u8; 32],
    invite: &CuratorInvite,
    created_at: u64,
) -> Result<NostrEvent, ReaderCoreError> {
    let mut sanitized = invite.clone();
    sanitized.local_shard_dir = None;
    sanitized.validate()?;
    let canonical_id = sanitized.canonical_id()?;

    let mut tags: Vec<Vec<String>> = vec![
        vec!["d".into(), format!("{RAIVO_DIRECTORY_D_PREFIX}{canonical_id}")],
        vec!["t".into(), RAIVO_APP_TAG.into()],
        vec!["t".into(), RAIVO_DIRECTORY_TAG.into()],
        vec!["name".into(), sanitized.alias.trim().to_owned()],
        vec!["pk".into(), canonical_id],
    ];
    for mirror in &sanitized.mirror_urls {
        let trimmed = mirror.trim();
        if !trimmed.is_empty() {
            tags.push(vec!["r".into(), trimmed.to_owned()]);
        }
    }

    let content = serde_json::to_string(&sanitized)?;
    let ev = sign_nostr_event(secret_key, NOSTR_DIRECTORY_KIND, tags, content, created_at)?;
    Ok(ev)
}

/// Publishes a Raivo Curator invite to all enabled directory Nostr relays in parallel.
pub fn publish_curator_to_nostr_directory(
    secret_key: &[u8; 32],
    invite: &CuratorInvite,
    relays: &[NostrRelaySubscription],
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<NostrPublishReport, ReaderCoreError> {
    let target_relays: Vec<&NostrRelaySubscription> = relays
        .iter()
        .filter(|r| r.enabled && r.directory_enabled)
        .collect();
    if target_relays.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "Connect at least one enabled Nostr relay with Directory enabled before publishing.".into(),
        ));
    }

    let ev = build_curator_directory_event(secret_key, invite, now_unix_secs())?;
    publish_event_to_relays(&ev, &target_relays, socks5_proxy, timeout)
}

/// Builds a BIP-340 signed NIP-35 (`kind: 2003`) torrent announcement for a locally cached Hot book.
pub fn build_nip35_book_event(
    secret_key: &[u8; 32],
    book: &CachedBookEntry,
    trackers: &[String],
    created_at: u64,
) -> Result<NostrEvent, ReaderCoreError> {
    let raw_v2 = book
        .v2_infohash
        .as_deref()
        .and_then(normalize_v2_hash)
        .ok_or_else(|| {
            ReaderCoreError::InvalidRequest(
                "This book does not have an active BitTorrent v2 infohash to share via NIP-35.".into(),
            )
        })?;

    let fmt = book.format.trim().to_ascii_lowercase();
    let filename = Path::new(&book.file_path)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}.{}", slugify_id(&book.title, "book"), fmt));

    let mut file_tag = vec![
        "file".into(),
        filename,
        book.size_bytes.to_string(),
        book.file_sha256.clone(),
    ];
    if let Some(ref mr) = book.bt2_merkle_root {
        file_tag.push(mr.clone());
    }

    let mut tags: Vec<Vec<String>> = vec![
        vec!["title".into(), book.title.clone()],
        vec!["x".into(), raw_v2],
        file_tag,
        vec!["i".into(), "tcat:books,ebooks".into()],
        vec!["i".into(), "newznab:7020".into()],
        vec!["t".into(), "books".into()],
        vec!["t".into(), "ebook".into()],
        vec!["t".into(), RAIVO_APP_TAG.into()],
    ];
    if !fmt.is_empty() {
        tags.push(vec!["t".into(), fmt]);
    }
    if let Some(ref author) = book.author {
        if !author.trim().is_empty() {
            tags.push(vec!["author".into(), author.trim().to_owned()]);
        }
    }
    if let Some(ref lang) = book.language {
        if !lang.trim().is_empty() {
            tags.push(vec!["language".into(), lang.trim().to_ascii_lowercase()]);
        }
    }
    if let Some(year) = book.year {
        tags.push(vec!["year".into(), year.to_string()]);
    }
    for tr in trackers.iter().filter(|t| is_safe_tracker_url(t)).take(8) {
        tags.push(vec!["tracker".into(), tr.clone()]);
    }

    let description = match &book.author {
        Some(a) if !a.trim().is_empty() => format!("{} — {} ({})", book.title, a.trim(), book.format.to_uppercase()),
        _ => format!("{} ({})", book.title, book.format.to_uppercase()),
    };

    let ev = sign_nostr_event(secret_key, NOSTR_TORRENT_KIND, tags, description, created_at)?;
    Ok(ev)
}

/// Publishes a local Hot-tier book as a signed NIP-35 (`kind: 2003`) event to all enabled NIP-35 relays.
pub fn publish_book_to_nostr_nip35(
    secret_key: &[u8; 32],
    book: &CachedBookEntry,
    trackers: &[String],
    relays: &[NostrRelaySubscription],
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<NostrPublishReport, ReaderCoreError> {
    let target_relays: Vec<&NostrRelaySubscription> = relays
        .iter()
        .filter(|r| r.enabled && r.nip35_enabled)
        .collect();
    if target_relays.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "Connect at least one enabled Nostr relay with NIP-35 enabled before sharing.".into(),
        ));
    }

    let ev = build_nip35_book_event(secret_key, book, trackers, now_unix_secs())?;
    publish_event_to_relays(&ev, &target_relays, socks5_proxy, timeout)
}

fn publish_event_to_relays(
    event: &NostrEvent,
    relays: &[&NostrRelaySubscription],
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<NostrPublishReport, ReaderCoreError> {
    let results: Vec<(String, Result<String, String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = relays
            .iter()
            .map(|relay| {
                let url = relay.url.clone();
                let alias = relay.alias.clone();
                scope.spawn(move || {
                    let client = match socks5_proxy {
                        Some(proxy) => NostrRelayClient::with_socks5_proxy(&url, proxy, timeout),
                        None => NostrRelayClient::new(&url, timeout),
                    };
                    let res = client.publish_event(event).map_err(|e| e.to_string());
                    (alias, res)
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });

    let mut accepted_relays = Vec::new();
    let mut rejected_relays = Vec::new();
    for (alias, res) in results {
        match res {
            Ok(_) => accepted_relays.push(alias),
            Err(err) => rejected_relays.push(format!("{alias}: {err}")),
        }
    }

    if accepted_relays.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "No Nostr relay accepted the event ({})",
            rejected_relays.join("; ")
        )));
    }

    Ok(NostrPublishReport {
        event_id: event.id.clone(),
        publisher_pubkey: event.pubkey.clone(),
        accepted_relays,
        rejected_relays,
    })
}

// ============================================================================
// Internal parsing, normalization, and relevance helpers
// ============================================================================

fn build_nostr_search_term(query: &SearchQuery) -> Option<String> {
    if let Some(isbn) = query.isbn13.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(isbn.to_owned());
    }
    if let Some(doi) = query.doi.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(doi.to_owned());
    }
    let txt = query.text.trim();
    if txt.is_empty() {
        None
    } else {
        Some(txt.to_owned())
    }
}

fn matches_query_facets(doc: &CatalogDocument, event: &NostrEvent, query: &SearchQuery) -> bool {
    if let Some(ref fmt) = query.format {
        let f = fmt.trim();
        if !f.is_empty() && !doc.format.eq_ignore_ascii_case(f) {
            return false;
        }
    }
    if let Some(ref lang) = query.language {
        let l = lang.trim();
        if !l.is_empty() {
            match doc.language.as_deref() {
                Some(dl) if dl.eq_ignore_ascii_case(l) => {}
                _ => return false,
            }
        }
    }
    if let Some(true) = query.is_stem {
        if !doc.is_stem {
            return false;
        }
    }
    if let Some(min_y) = query.year_min {
        if doc.year.map(|y| y < min_y).unwrap_or(true) {
            return false;
        }
    }
    if let Some(max_y) = query.year_max {
        if doc.year.map(|y| y > max_y).unwrap_or(true) {
            return false;
        }
    }
    if let Some(ref isbn) = query.isbn13 {
        let wanted: String = isbn.chars().filter(char::is_ascii_digit).collect();
        if !wanted.is_empty() {
            let matches_doc = doc.isbn13.as_deref() == Some(wanted.as_str());
            let matches_content = event.content.contains(&wanted);
            if !matches_doc && !matches_content {
                return false;
            }
        }
    }
    if let Some(ref doi) = query.doi {
        let wanted = doi.trim().to_ascii_lowercase();
        if !wanted.is_empty() {
            let matches_doc = doc
                .doi
                .as_deref()
                .map(|d| d.to_ascii_lowercase().contains(&wanted))
                .unwrap_or(false);
            let matches_content = event.content.to_ascii_lowercase().contains(&wanted);
            if !matches_doc && !matches_content {
                return false;
            }
        }
    }

    if let Some(min_sz) = query.min_filesize {
        if doc.filesize < min_sz {
            return false;
        }
    }
    if let Some(max_sz) = query.max_filesize {
        if doc.filesize > max_sz {
            return false;
        }
    }
    if query.p2p_only == Some(true) && !doc.has_p2p_swarm() {
        return false;
    }

    let tokens: Vec<String> = query
        .text
        .split_whitespace()
        .map(|t| {
            t.chars()
                .filter(|c| c.is_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect::<String>()
        })
        .filter(|t| t.len() >= 2)
        .collect();
    if tokens.is_empty() {
        return true;
    }

    let mut haystack = String::new();
    haystack.push_str(&doc.title.to_ascii_lowercase());
    haystack.push(' ');
    if let Some(ref a) = doc.author {
        haystack.push_str(&a.to_ascii_lowercase());
        haystack.push(' ');
    }
    haystack.push_str(&event.content.to_ascii_lowercase());
    for tag in &event.tags {
        for v in tag.iter().skip(1) {
            haystack.push(' ');
            haystack.push_str(&v.to_ascii_lowercase());
        }
    }

    tokens.iter().all(|tok| haystack.contains(tok))
}

fn score_nip35_hit(doc: &CatalogDocument, event: &NostrEvent, query: &SearchQuery) -> f64 {
    let mut score = 2.0f64;
    let q_low = query.text.trim().to_ascii_lowercase();
    if !q_low.is_empty() {
        let title_low = doc.title.to_ascii_lowercase();
        if title_low == q_low {
            score += 4.0;
        } else if title_low.contains(&q_low) {
            score += 2.5;
        } else {
            let matched = q_low
                .split_whitespace()
                .filter(|w| w.len() >= 2 && title_low.contains(w))
                .count();
            score += 0.6 * (matched as f64);
        }
        if let Some(ref a) = doc.author {
            if a.to_ascii_lowercase().contains(&q_low) {
                score += 1.5;
            }
        }
    }
    if doc.v2_infohash.is_some() {
        score += 0.4;
    }
    if doc.isbn13.is_some() || doc.doi.is_some() {
        score += 0.3;
    }
    // Slight preference for newer announcements
    if event.created_at > 1_700_000_000 {
        score += 0.1;
    }
    score
}

fn normalize_v1_hash(raw: &str) -> Option<String> {
    let clean = raw
        .trim()
        .strip_prefix("urn:btih:")
        .or_else(|| raw.trim().strip_prefix("btih:"))
        .unwrap_or(raw.trim())
        .to_ascii_lowercase();
    if clean.len() == 40 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(clean)
    } else {
        None
    }
}

fn normalize_v2_hash(raw: &str) -> Option<String> {
    let clean = raw
        .trim()
        .strip_prefix("urn:btmh:1220")
        .or_else(|| raw.trim().strip_prefix("btmh:1220"))
        .unwrap_or(raw.trim())
        .to_ascii_lowercase();
    if clean.len() == 64 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(clean)
    } else {
        None
    }
}

fn is_safe_tracker_url(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    low.starts_with("udp://")
        || low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("wss://")
}

fn title_hints_book_extension(title: &str) -> bool {
    let low = title.to_ascii_lowercase();
    BOOK_FILE_EXTENSIONS.iter().any(|ext| {
        low.ends_with(&format!(".{ext}"))
            || low.contains(&format!("[{ext}]"))
            || low.contains(&format!("({ext})"))
            || low.contains(&format!(" {ext} "))
            || low.ends_with(&format!(" {ext}"))
    })
}

fn infer_format_from_text(title: &str, tags: &[String]) -> Option<String> {
    let low = title.to_ascii_lowercase();
    for ext in BOOK_FILE_EXTENSIONS {
        if low.ends_with(&format!(".{ext}"))
            || low.contains(&format!("[{ext}]"))
            || low.contains(&format!("({ext})"))
            || tags.iter().any(|t| t == ext)
        {
            return Some((*ext).to_owned());
        }
    }
    None
}

fn filename_stem_as_title(path: &str) -> String {
    let stem = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    stem.replace(['_', '.'], " ").trim().to_owned()
}

fn split_title_and_author(raw_title: &str, explicit_author: Option<String>) -> (String, Option<String>) {
    let cleaned = raw_title
        .trim()
        .trim_end_matches(".epub")
        .trim_end_matches(".pdf")
        .trim_end_matches(".EPUB")
        .trim_end_matches(".PDF")
        .trim()
        .to_owned();

    if explicit_author.is_some() {
        return (cleaned, explicit_author);
    }

    if let Some((left, right)) = cleaned.split_once(" - ") {
        let l = left.trim();
        let r = right.trim();
        if !l.is_empty() && !r.is_empty() && l.split_whitespace().count() <= 4 && !l.contains('[') {
            return (r.to_owned(), Some(l.to_owned()));
        }
    }
    if let Some((title_part, author_part)) = cleaned.split_once(" by ") {
        let t = title_part.trim();
        let a = author_part.trim();
        if !t.is_empty() && !a.is_empty() && a.split_whitespace().count() <= 5 {
            return (t.to_owned(), Some(a.to_owned()));
        }
    }
    (cleaned, None)
}

fn extract_year_hint(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i..i + 4].iter().all(u8::is_ascii_digit) {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let next_ok = i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit();
            if prev_ok && next_ok {
                if let Ok(y) = raw[i..i + 4].parse::<i64>() {
                    if (1450..=2035).contains(&y) {
                        return Some(y);
                    }
                }
            }
        }
    }
    None
}

fn normalize_language(raw: &str) -> Option<String> {
    let clean = raw.trim().to_ascii_lowercase();
    let code = clean.split(['-', '_']).next().unwrap_or("");
    if code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()) {
        Some(code.to_owned())
    } else {
        match clean.as_str() {
            "english" => Some("en".into()),
            "german" | "deutsch" => Some("de".into()),
            "french" | "français" | "francais" => Some("fr".into()),
            "spanish" | "español" | "espanol" => Some("es".into()),
            _ => None,
        }
    }
}

fn slugify_id(alias: &str, fallback: &str) -> String {
    let src = if alias.trim().is_empty() {
        fallback
    } else {
        alias
    };
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in src.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "nostr-relay".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use manifest::{CuratorKeypair, GovernancePolicy};
    use sha1::{Digest as _, Sha1};
    use base64::Engine as _;

    use super::*;
    use crate::opds::merge_multi_source_hits;

    fn ws_accept(key: &str) -> String {
        let mut s = Sha1::new();
        s.update(key.as_bytes());
        s.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        base64::engine::general_purpose::STANDARD.encode(s.finalize())
    }

    fn send_ws_text(stream: &mut TcpStream, txt: &str) {
        let payload = txt.as_bytes();
        let mut frame = vec![0x81];
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        let _ = stream.write_all(&frame);
        let _ = stream.flush();
    }

    fn read_ws_frame(reader: &mut BufReader<TcpStream>) -> Option<(u8, Vec<u8>)> {
        let mut h2 = [0u8; 2];
        reader.read_exact(&mut h2).ok()?;
        let op = h2[0] & 0x0f;
        let masked = (h2[1] & 0x80) != 0;
        let lc = h2[1] & 0x7f;
        let len = match lc {
            0..=125 => usize::from(lc),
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
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).ok()?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Some((op, payload))
    }

    fn spawn_mock_nostr_relay(initial: Vec<NostrEvent>, supports_nip50: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let store = Arc::new(Mutex::new(initial));
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let store = Arc::clone(&store);
                thread::spawn(move || {
                    let mut reader = BufReader::new(conn);
                    let mut first = String::new();
                    if reader.read_line(&mut first).is_err() {
                        return;
                    }
                    let mut key = None;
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
                            }
                        }
                    }
                    let Some(ws_key) = key else {
                        let nips = if supports_nip50 { "[1,11,35,50,78]" } else { "[1,11,35,78]" };
                        let body = format!(r#"{{"name":"Mock Nostr Relay","supported_nips":{nips}}}"#);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/nostr+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes());
                        return;
                    };
                    let accept = ws_accept(&ws_key);
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if reader.get_mut().write_all(resp.as_bytes()).is_err() {
                        return;
                    }
                    while let Some((op, pl)) = read_ws_frame(&mut reader) {
                        if op == 0x8 {
                            break;
                        }
                        if op != 0x1 {
                            continue;
                        }
                        let Ok(txt) = String::from_utf8(pl) else { continue };
                        let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&txt) else { continue };
                        match arr.first().and_then(|v| v.as_str()) {
                            Some("EVENT") => {
                                if let Some(ev) = arr.get(1).and_then(|v| serde_json::from_value::<NostrEvent>(v.clone()).ok()) {
                                    let id = ev.id.clone();
                                    store.lock().unwrap().push(ev);
                                    send_ws_text(reader.get_mut(), &serde_json::json!(["OK", id, true, ""]).to_string());
                                }
                            }
                            Some("REQ") => {
                                let sub = arr.get(1).and_then(|v| v.as_str()).unwrap_or("s");
                                let flt = arr.get(2);
                                let kinds: Vec<u32> = flt
                                    .and_then(|f| f.get("kinds"))
                                    .and_then(|v| v.as_array())
                                    .map(|ks| ks.iter().filter_map(|x| x.as_u64().map(|n| n as u32)).collect())
                                    .unwrap_or_default();
                                let snap = store.lock().unwrap().clone();
                                for ev in snap {
                                    if !kinds.is_empty() && !kinds.contains(&ev.kind) {
                                        continue;
                                    }
                                    send_ws_text(reader.get_mut(), &serde_json::json!(["EVENT", sub, ev]).to_string());
                                }
                                send_ws_text(reader.get_mut(), &serde_json::json!(["EOSE", sub]).to_string());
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
    fn nip35_book_parsing_filters_videos_handles_all_file_formats_and_merges_by_btih() {
        let sk = generate_nostr_secret_key().unwrap();
        let btih = "abcdef0123456789abcdef0123456789abcdef01";

        let book_ev = sign_nostr_event(
            &sk,
            NOSTR_TORRENT_KIND,
            vec![
                vec!["title".into(), "Mary Shelley - Frankenstein (1818)".into()],
                vec!["x".into(), btih.into()],
                vec!["file".into(), "frankenstein.epub;412000".into()],
                vec!["tracker".into(), "udp://tracker.opentrackr.org:1337/announce".into()],
                vec!["i".into(), "isbn:9780141439471".into()],
                vec!["t".into(), "ebook".into()],
            ],
            "Classic public domain novel".into(),
            1_797_800_100,
        )
        .unwrap();

        let movie_ev = sign_nostr_event(
            &sk,
            NOSTR_TORRENT_KIND,
            vec![
                vec!["title".into(), "Big Buck Bunny 4K".into()],
                vec!["x".into(), "1111111111111111111111111111111111111111".into()],
                vec!["file".into(), "bbb.mkv".into(), "4000000000".into()],
                vec!["i".into(), "tcat:video,movie,4k".into()],
                vec!["t".into(), "movie".into()],
            ],
            "Video torrent".into(),
            1_797_800_101,
        )
        .unwrap();

        let relay_url = spawn_mock_nostr_relay(vec![book_ev, movie_ev], true);
        let probe = probe_nostr_relay(&relay_url, None, Duration::from_secs(5)).unwrap();
        assert_eq!(probe.detected_name.as_deref(), Some("Mock Nostr Relay"));
        assert!(probe.supports_nip50);

        let sub = make_nostr_relay_subscription(
            None,
            "Mock Nostr Relay".into(),
            relay_url,
            true,
            true,
            probe.supports_nip50,
            true,
        );

        let hits = search_nostr_nip35_relay(
            &sub,
            &SearchQuery {
                text: "Frankenstein".into(),
                ..Default::default()
            },
            None,
            Duration::from_secs(5),
        )
        .unwrap();

        assert_eq!(hits.len(), 1, "video torrent must be filtered out under books_only");
        let h = &hits[0];
        assert_eq!(h.doc.title, "Frankenstein (1818)");
        assert_eq!(h.doc.author.as_deref(), Some("Mary Shelley"));
        assert_eq!(h.doc.year, Some(1818));
        assert_eq!(h.doc.format, "epub");
        assert_eq!(h.doc.filesize, 412_000);
        assert_eq!(h.doc.isbn13.as_deref(), Some("9780141439471"));
        assert_eq!(h.doc.v1_infohash.as_deref(), Some(btih));
        assert_eq!(h.sources[0].source_kind, "nostr");
        assert_eq!(
            h.sources[0].trackers,
            vec!["udp://tracker.opentrackr.org:1337/announce".to_owned()]
        );

        // Merge with an Internet Archive Curator hit carrying the same BTIH -> single unified card!
        let curator_doc = CatalogDocument {
            work_cluster_id: "ia:frankenstein".into(),
            title: "Frankenstein".into(),
            author: None,
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1818),
            is_stem: false,
            filesize: 412_000,
            demand_score: 50.0,
            file_sha256: None,
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: Some(btih.into()),
            v2_infohash: None,
            collection_name: Some("IA".into()),
            oa_pdf_url: Some("https://archive.org/download/frank/frank.epub".into()),
            retrieval_json: None,
        };
        let curator_hit = FederatedSearchHit {
            score: 3.0,
            primary_curator: "Raivo Public-Domain Starter".into(),
            primary_shard_id: "base".into(),
            primary_trust_priority: 75,
            curators_vouching: vec!["Raivo Public-Domain Starter".into()],
            sources: vec![WorkMirrorSource::from_doc(
                "Raivo Public-Domain Starter",
                "curator",
                &curator_doc,
            )],
            doc: curator_doc,
        };

        let merged = merge_multi_source_hits(vec![curator_hit, hits[0].clone()], 10, 0);
        assert_eq!(merged.len(), 1, "same BTIH across Curator and Nostr NIP-35 must merge");
        assert_eq!(merged[0].sources.len(), 2);
        assert_eq!(merged[0].doc.author.as_deref(), Some("Mary Shelley"));
        assert_eq!(merged[0].doc.isbn13.as_deref(), Some("9780141439471"));
    }

    #[test]
    fn nostr_community_directory_publish_discover_corroborate_and_strip_local_paths() {
        let kp = CuratorKeypair::generate().unwrap();
        let invite = CuratorInvite {
            alias: "Open Physics Collective".into(),
            governance: GovernancePolicy::single_key(&kp.public_key_bytes()),
            description: Some("Peer-reviewed open physics & math monographs".into()),
            trust_priority: 80,
            dht_salt: manifest::BEP44_DEFAULT_SALT.into(),
            nostr_relays: vec![],
            mirror_urls: vec!["https://physics.example.org/catalog".into()],
            local_shard_dir: Some("/etc/should-be-stripped".into()),
        };

        let sk1 = generate_nostr_secret_key().unwrap();
        let sk2 = generate_nostr_secret_key().unwrap();

        let relay_url = spawn_mock_nostr_relay(vec![], false);
        let relay = make_nostr_relay_subscription(
            Some("mock-dir".into()),
            "Mock Dir Relay".into(),
            relay_url,
            true,
            true,
            false,
            true,
        );

        let pub1 = publish_curator_to_nostr_directory(
            &sk1,
            &invite,
            std::slice::from_ref(&relay),
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(pub1.accepted_relays, vec!["Mock Dir Relay"]);

        // Second independent Nostr user also announces the same curator with an extra mirror
        let mut invite2 = invite.clone();
        invite2
            .mirror_urls
            .push("https://backup.physics.example.org/catalog".into());
        let _pub2 = publish_curator_to_nostr_directory(
            &sk2,
            &invite2,
            std::slice::from_ref(&relay),
            None,
            Duration::from_secs(5),
        )
        .unwrap();

        let report = discover_nostr_community_curators(
            std::slice::from_ref(&relay),
            &HashSet::new(),
            None,
            Duration::from_secs(5),
        );
        assert_eq!(report.relays_queried, 1);
        assert_eq!(report.relays_succeeded, 1);
        assert_eq!(report.curators.len(), 1);
        let disc = &report.curators[0];
        assert_eq!(disc.invite.alias, "Open Physics Collective");
        assert_eq!(
            disc.invite.local_shard_dir, None,
            "local_shard_dir MUST be stripped on remote directory announcements"
        );
        assert_eq!(disc.announced_by_pubkeys.len(), 2);
        assert_eq!(disc.invite.mirror_urls.len(), 2);
        assert!(!disc.already_subscribed);
    }

    #[test]
    #[ignore = "hits live public wss://relay.ditto.pub over the internet"]
    fn live_wss_ditto_nip35_smoke() {
        let probe = probe_nostr_relay("wss://relay.ditto.pub", None, Duration::from_secs(10)).unwrap();
        assert!(probe.supports_nip50, "Ditto relay should advertise NIP-50 search");
        let sub = make_nostr_relay_subscription(
            Some("ditto-pub".into()),
            probe.detected_name.unwrap_or_else(|| "Ditto".into()),
            "wss://relay.ditto.pub".into(),
            true,
            true,
            probe.supports_nip50,
            true,
        );
        let hits = search_nostr_nip35_relay(
            &sub,
            &SearchQuery {
                text: "epub".into(),
                ..Default::default()
            },
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(
            !hits.is_empty(),
            "expected at least one BIP-340 verified live NIP-35 book torrent from wss://relay.ditto.pub"
        );
        assert!(hits.iter().all(|h| h.sources[0].source_kind == "nostr"));
    }

    #[test]
    fn nostr_utf8_multibyte_inputs_do_not_panic() {
        let sk = [7u8; 32];
        for content in [
            "Āāēīūčģķļņšž",
            "Lāčplēsis.epub",
            "русскийязык",
            "中文测试日期",
            "🔥📚🎉✨🚀",
        ] {
            let ev = sign_nostr_event(
                &sk,
                NOSTR_DIRECTORY_KIND,
                vec![vec!["d".into(), format!("{RAIVO_DIRECTORY_D_PREFIX}test")]],
                content.to_owned(),
                1_760_000_000,
            )
            .unwrap();
            assert!(
                parse_curator_directory_event(&ev).is_none(),
                "expected None (not panic) for {content:?}"
            );
        }

        let corrupted_id = NostrIdentityStore {
            schema_version: 1,
            secret_key_hex: hex::encode(sk),
            pubkey_hex: "Āāēīūčģķļņšžрусский".to_owned(),
        };
        let view = corrupted_id.view();
        assert!(!view.short_pubkey.is_empty());
        assert_eq!(view.pubkey_hex, corrupted_id.pubkey_hex);
    }
}
