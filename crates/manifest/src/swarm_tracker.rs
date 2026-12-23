//! Universal Swarm Tracker & Magnet Feed Importer.
//!
//! Parses third-party torrent/swarm tracker exports (JSON arrays, wrapped JSON objects,
//! infohash-keyed JSON maps such as ATor / Anna's Archive swarm trackers, NDJSON/JSONL,
//! CSV/TSV tables, and plain-text magnet/infohash lists) from either local files, inline
//! pasted text, or remote HTTP/HTTPS/Tor `.onion` URLs (always routed through
//! [`crate::transport::fetch_url_bytes`] with `SOCKS5h` remote DNS).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ManifestError;
use crate::transport::fetch_url_bytes;

/// Hard response size cap when downloading remote swarm tracker feeds (64 MiB).
pub const MAX_SWARM_TRACKER_BYTES: usize = 64 * 1024 * 1024;

/// Normalized torrent/swarm entry imported from an external swarm tracker or magnet list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmTrackerEntry {
    /// Lowercase 40-char hex BitTorrent v1 infohash (`SHA-1(info)`), if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infohash_v1: Option<String>,
    /// Lowercase 64-char hex BitTorrent v2 infohash (`SHA-256(info)`), if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infohash_v2: Option<String>,
    /// Original or normalized magnet URI, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnet_uri: Option<String>,
    /// Human-readable torrent/shard display name.
    pub name: String,
    /// Declared total payload size in bytes (`0` if unknown in the feed).
    #[serde(default)]
    pub size_bytes: u64,
    /// Tracker-reported seeder count, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeders: Option<u32>,
    /// Tracker-reported leecher count, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leechers: Option<u32>,
    /// Optional collection / dataset / group label (e.g. `libgen_rs`, `scimag`, `ia`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Announce tracker URLs (`udp://...`, `https://...`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trackers: Vec<String>,
    /// Optional `BEP 19` HTTP/HTTPS WebSeed URLs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web_seeds: Vec<String>,
    /// Optional direct URL to a `.torrent` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_url: Option<String>,
}

impl SwarmTrackerEntry {
    /// Returns the preferred canonical infohash (`v2` if present, otherwise `v1`).
    pub fn primary_infohash(&self) -> Option<&str> {
        self.infohash_v2
            .as_deref()
            .or(self.infohash_v1.as_deref())
    }

    /// Deduplication key preferring lowercase v2 infohash, falling back to v1 infohash.
    pub fn dedup_key(&self) -> Option<String> {
        self.primary_infohash().map(|h| h.to_ascii_lowercase())
    }

    /// Builds a complete magnet URI carrying v1/v2 `xt`, display name (`dn`),
    /// trackers (`tr`), and web seeds (`ws`).
    pub fn build_magnet_uri(&self) -> Option<String> {
        let mut params = Vec::new();
        if let Some(ref v1) = self.infohash_v1 {
            params.push(format!("xt=urn:btih:{}", v1.to_ascii_lowercase()));
        }
        if let Some(ref v2) = self.infohash_v2 {
            params.push(format!("xt=urn:btmh:1220{}", v2.to_ascii_lowercase()));
        }
        if params.is_empty() {
            return self.magnet_uri.clone();
        }
        if !self.name.trim().is_empty() {
            params.push(format!("dn={}", percent_encode_component(self.name.trim())));
        }
        if self.size_bytes > 0 {
            params.push(format!("xl={}", self.size_bytes));
        }
        let mut seen_tr = HashSet::new();
        for tr in &self.trackers {
            let t = tr.trim();
            if !t.is_empty() && seen_tr.insert(t.to_string()) {
                params.push(format!("tr={}", percent_encode_component(t)));
            }
        }
        let mut seen_ws = HashSet::new();
        for ws in &self.web_seeds {
            let w = ws.trim();
            if !w.is_empty() && seen_ws.insert(w.to_string()) {
                params.push(format!("ws={}", percent_encode_component(w)));
            }
        }
        Some(format!("magnet:?{}", params.join("&")))
    }
}

/// Filter parameters applied to imported [`SwarmTrackerEntry`] rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmTrackerFilter {
    /// Minimum reported seeders (entries without seeder counts are excluded when set).
    #[serde(default)]
    pub min_seeders: Option<u32>,
    /// Maximum reported seeders (ideal for rescuing endangered swarms, e.g. `<= 3`).
    #[serde(default)]
    pub max_seeders: Option<u32>,
    /// Minimum declared payload size in bytes.
    #[serde(default)]
    pub min_size_bytes: Option<u64>,
    /// Maximum declared payload size in bytes.
    #[serde(default)]
    pub max_size_bytes: Option<u64>,
    /// Case-insensitive whitespace-tokenized keyword filter matched across name, group, and infohash.
    #[serde(default)]
    pub match_query: Option<String>,
    /// Optional allow-list of collection/group names (case-insensitive substring match).
    #[serde(default)]
    pub groups: Vec<String>,
    /// Optional cap on returned entries after filtering.
    #[serde(default)]
    pub limit: Option<usize>,
    /// When true, sort matched entries ascending by reported seeder count (rarest first).
    #[serde(default)]
    pub sort_rarest_first: bool,
}

/// Loads swarm tracker entries from a remote HTTP/HTTPS/Tor `.onion` URL, a local file path,
/// or inline pasted feed text (JSON, NDJSON, CSV/TSV, magnets, or infohashes).
pub fn load_swarm_tracker_entries(
    source: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<Vec<SwarmTrackerEntry>, ManifestError> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err(ManifestError::InvalidManifestField {
            field: "swarm_tracker",
            reason: "swarm tracker source cannot be empty".into(),
        });
    }

    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let bytes = fetch_url_bytes(
            trimmed,
            socks5_proxy,
            timeout,
            MAX_SWARM_TRACKER_BYTES,
            Some("application/json, text/csv, text/plain;q=0.9, */*;q=0.8"),
        )?;
        return parse_swarm_tracker_bytes(&bytes, Some(trimmed));
    }

    let looks_inline = trimmed.contains('\n')
        || trimmed.starts_with('{')
        || trimmed.starts_with('[')
        || trimmed.starts_with("magnet:?");

    if !looks_inline {
        let path = Path::new(trimmed);
        if path.is_file() {
            let bytes = std::fs::read(path)?;
            return parse_swarm_tracker_bytes(&bytes, Some(trimmed));
        }
        // Allow bare single infohash or magnet even when passed directly on CLI
        if normalize_v1_hex(trimmed).is_some() || normalize_v2_hex(trimmed).is_some() {
            return parse_swarm_tracker_bytes(trimmed.as_bytes(), None);
        }
        return Err(ManifestError::InvalidManifestField {
            field: "swarm_tracker",
            reason: format!(
                "swarm tracker source '{trimmed}' is neither an http(s) URL, an existing file, nor valid feed text"
            ),
        });
    }

    parse_swarm_tracker_bytes(trimmed.as_bytes(), None)
}

/// Parses raw swarm tracker feed bytes in JSON, NDJSON, CSV/TSV, or plain-text
/// magnet/infohash format into deduplicated [`SwarmTrackerEntry`] rows.
pub fn parse_swarm_tracker_bytes(
    bytes: &[u8],
    hint: Option<&str>,
) -> Result<Vec<SwarmTrackerEntry>, ManifestError> {
    let text = std::str::from_utf8(bytes).map_err(|e| ManifestError::InvalidManifestField {
        field: "swarm_tracker",
        reason: format!("swarm tracker feed is not UTF-8: {e}"),
    })?;
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let hint_lower = hint.unwrap_or_default().to_ascii_lowercase();
    let mut raw_entries = Vec::new();

    // 1. Try JSON document first if it starts with '[' or '{'.
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            extract_entries_from_json_value(&val, None, &mut raw_entries);
            if !raw_entries.is_empty() {
                return Ok(deduplicate_entries(raw_entries));
            }
        }
        // 2. Try NDJSON / JSONL (one JSON object per line).
        let mut ndjson_entries = Vec::new();
        for line in trimmed.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(l) {
                extract_entries_from_json_value(&val, None, &mut ndjson_entries);
            }
        }
        if !ndjson_entries.is_empty() {
            return Ok(deduplicate_entries(ndjson_entries));
        }
    }

    // 3. Try CSV / TSV when hint or first line looks tabular.
    if hint_lower.ends_with(".csv")
        || hint_lower.ends_with(".tsv")
        || looks_like_delimited_table(trimmed)
    {
        let parsed = parse_delimited_table(trimmed);
        if !parsed.is_empty() {
            return Ok(deduplicate_entries(parsed));
        }
    }

    // 4. Fallback: plain-text magnet URI / raw infohash extractor.
    let plain = parse_plain_text_feed(trimmed);
    if !plain.is_empty() {
        return Ok(deduplicate_entries(plain));
    }

    Err(ManifestError::InvalidManifestField {
        field: "swarm_tracker",
        reason: "could not parse any torrent infohashes or magnet URIs from swarm tracker feed"
            .into(),
    })
}

/// Applies [`SwarmTrackerFilter`] to a slice of [`SwarmTrackerEntry`] rows.
pub fn filter_swarm_tracker_entries(
    entries: &[SwarmTrackerEntry],
    filter: &SwarmTrackerFilter,
) -> Vec<SwarmTrackerEntry> {
    let query_tokens: Vec<String> = filter
        .match_query
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let group_filters: Vec<String> = filter
        .groups
        .iter()
        .map(|g| g.trim().to_ascii_lowercase())
        .filter(|g| !g.is_empty())
        .collect();

    let mut out: Vec<SwarmTrackerEntry> = entries
        .iter()
        .filter(|entry| {
            if let Some(min_s) = filter.min_seeders {
                if !entry.seeders.is_some_and(|s| s >= min_s) {
                    return false;
                }
            }
            if let Some(max_s) = filter.max_seeders {
                if !entry.seeders.is_some_and(|s| s <= max_s) {
                    return false;
                }
            }
            if let Some(min_sz) = filter.min_size_bytes {
                if entry.size_bytes < min_sz {
                    return false;
                }
            }
            if let Some(max_sz) = filter.max_size_bytes {
                if entry.size_bytes > max_sz {
                    return false;
                }
            }
            if !group_filters.is_empty() {
                let g = entry.group.as_deref().unwrap_or_default().to_ascii_lowercase();
                if !group_filters.iter().any(|gf| g.contains(gf)) {
                    return false;
                }
            }
            if !query_tokens.is_empty() {
                let hay = format!(
                    "{} {} {} {} {}",
                    entry.name,
                    entry.group.as_deref().unwrap_or_default(),
                    entry.infohash_v1.as_deref().unwrap_or_default(),
                    entry.infohash_v2.as_deref().unwrap_or_default(),
                    entry.torrent_url.as_deref().unwrap_or_default(),
                )
                .to_ascii_lowercase();
                if !query_tokens.iter().all(|tok| hay.contains(tok)) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    if filter.sort_rarest_first {
        out.sort_by(|a, b| {
            let sa = a.seeders.unwrap_or(u32::MAX);
            let sb = b.seeders.unwrap_or(u32::MAX);
            sa.cmp(&sb).then_with(|| a.name.cmp(&b.name))
        });
    }

    if let Some(limit) = filter.limit {
        out.truncate(limit);
    }

    out
}

/// Parses human-readable byte counts such as `"12.5 GB"`, `"450MiB"`, `"1.2 TB"`, or `"1048576"`.
pub fn parse_human_size_bytes(raw: &str) -> Option<u64> {
    let s = raw.trim().replace(',', "");
    if s.is_empty() {
        return None;
    }
    if let Ok(exact) = s.parse::<u64>() {
        return Some(exact);
    }
    let split_idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num_part = s[..split_idx].trim();
    let unit_part = s[split_idx..].trim().to_ascii_lowercase();
    let value: f64 = num_part.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let mult: f64 = match unit_part.as_str() {
        "" | "b" | "byte" | "bytes" => 1.0,
        "k" | "kb" => 1_000.0,
        "kib" => 1_024.0,
        "m" | "mb" => 1_000_000.0,
        "mib" => 1_048_576.0,
        "g" | "gb" => 1_000_000_000.0,
        "gib" => 1_073_741_824.0,
        "t" | "tb" => 1_000_000_000_000.0,
        "tib" => 1_099_511_627_776.0,
        "p" | "pb" => 1_000_000_000_000_000.0,
        "pib" => 1_125_899_906_842_624.0,
        _ => return None,
    };
    Some((value * mult).round() as u64)
}

/// Parses a `magnet:?...` URI into a [`SwarmTrackerEntry`].
pub fn parse_magnet_uri_entry(magnet: &str) -> Option<SwarmTrackerEntry> {
    let trimmed = magnet.trim();
    let query = trimmed
        .strip_prefix("magnet:?")
        .or_else(|| trimmed.strip_prefix("MAGNET:?"))?;

    let mut infohash_v1: Option<String> = None;
    let mut infohash_v2: Option<String> = None;
    let mut name: Option<String> = None;
    let mut size_bytes: u64 = 0;
    let mut trackers = Vec::new();
    let mut web_seeds = Vec::new();

    for pair in query.split('&') {
        let Some((k_raw, v_raw)) = pair.split_once('=') else {
            continue;
        };
        let key = k_raw.trim().to_ascii_lowercase();
        let val = percent_decode(v_raw.trim());
        match key.as_str() {
            "xt" => {
                let lower = val.to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("urn:btih:") {
                    if let Some(h) = normalize_v1_hex(rest) {
                        infohash_v1 = Some(h);
                    }
                } else if let Some(rest) = lower.strip_prefix("urn:btmh:1220") {
                    if let Some(h) = normalize_v2_hex(rest) {
                        infohash_v2 = Some(h);
                    }
                }
            }
            "dn" if !val.trim().is_empty() => {
                name = Some(val.trim().to_string());
            }
            "xl" => {
                if let Some(sz) = parse_human_size_bytes(&val) {
                    size_bytes = sz;
                }
            }
            "tr" if !val.trim().is_empty() => {
                trackers.push(val.trim().to_string());
            }
            "ws" | "as" if val.starts_with("http://") || val.starts_with("https://") => {
                web_seeds.push(val.trim().to_string());
            }
            _ => {}
        }
    }

    if infohash_v1.is_none() && infohash_v2.is_none() {
        return None;
    }

    let fallback_name = infohash_v2
        .as_deref()
        .or(infohash_v1.as_deref())
        .map(|h| {
            let short_h: String = h.chars().take(12).collect();
            format!("torrent_{short_h}")
        })
        .unwrap_or_else(|| "unnamed_torrent".to_string());

    Some(SwarmTrackerEntry {
        infohash_v1,
        infohash_v2,
        magnet_uri: Some(trimmed.to_string()),
        name: name.unwrap_or(fallback_name),
        size_bytes,
        seeders: None,
        leechers: None,
        group: None,
        trackers,
        web_seeds,
        torrent_url: None,
    })
}

fn extract_entries_from_json_value(
    val: &Value,
    parent_key: Option<&str>,
    out: &mut Vec<SwarmTrackerEntry>,
) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                extract_entries_from_json_value(item, parent_key, out);
            }
        }
        Value::String(s) => {
            if let Some(entry) = parse_magnet_uri_entry(s) {
                out.push(entry);
            } else if let Some(h1) = normalize_v1_hex(s) {
                let mut e = SwarmTrackerEntry {
                    infohash_v1: Some(h1.clone()),
                    infohash_v2: None,
                    magnet_uri: None,
                    name: parent_key
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| format!("torrent_{}", &h1[..12])),
                    size_bytes: 0,
                    seeders: None,
                    leechers: None,
                    group: None,
                    trackers: Vec::new(),
                    web_seeds: Vec::new(),
                    torrent_url: None,
                };
                e.magnet_uri = e.build_magnet_uri();
                out.push(e);
            } else if let Some(h2) = normalize_v2_hex(s) {
                let mut e = SwarmTrackerEntry {
                    infohash_v1: None,
                    infohash_v2: Some(h2.clone()),
                    magnet_uri: None,
                    name: parent_key
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| format!("torrent_{}", &h2[..12])),
                    size_bytes: 0,
                    seeders: None,
                    leechers: None,
                    group: None,
                    trackers: Vec::new(),
                    web_seeds: Vec::new(),
                    torrent_url: None,
                };
                e.magnet_uri = e.build_magnet_uri();
                out.push(e);
            }
        }
        Value::Object(map) => {
            if let Some(entry) = parse_json_object_entry(map, parent_key) {
                out.push(entry);
                return;
            }
            // Check well-known collection wrapper keys first.
            let wrapper_keys = [
                "torrents",
                "items",
                "data",
                "candidates",
                "swarms",
                "results",
                "records",
                "files",
                "list",
                "entries",
            ];
            let mut matched_wrapper = false;
            for wk in wrapper_keys {
                if let Some(child) = map.get(wk) {
                    extract_entries_from_json_value(child, None, out);
                    matched_wrapper = true;
                }
            }
            if matched_wrapper {
                return;
            }
            // Support ATor / dictionary-keyed maps: { "<infohash_or_name>": { ... }, ... }
            for (k, v) in map {
                if v.is_object() || v.is_array() {
                    extract_entries_from_json_value(v, Some(k), out);
                }
            }
        }
        _ => {}
    }
}

fn parse_json_object_entry(
    map: &serde_json::Map<String, Value>,
    parent_key: Option<&str>,
) -> Option<SwarmTrackerEntry> {
    let lower_map: HashMap<String, &Value> = map
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();

    let get_str = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(v) = lower_map.get(*k) {
                if let Some(s) = v.as_str() {
                    let t = s.trim();
                    if !t.is_empty() {
                        return Some(t.to_string());
                    }
                }
            }
        }
        None
    };

    let get_u64 = |keys: &[&str]| -> Option<u64> {
        for k in keys {
            if let Some(v) = lower_map.get(*k) {
                if let Some(n) = value_as_u64(v) {
                    return Some(n);
                }
            }
        }
        None
    };

    // Start from magnet URI if provided
    let raw_magnet = get_str(&["magnet_uri", "magnet", "magnet_link", "magneturl"]);
    let mut entry = raw_magnet
        .as_deref()
        .and_then(parse_magnet_uri_entry)
        .unwrap_or(SwarmTrackerEntry {
            infohash_v1: None,
            infohash_v2: None,
            magnet_uri: None,
            name: String::new(),
            size_bytes: 0,
            seeders: None,
            leechers: None,
            group: None,
            trackers: Vec::new(),
            web_seeds: Vec::new(),
            torrent_url: None,
        });

    if let Some(v1_raw) = get_str(&[
        "infohash_v1",
        "v1_infohash",
        "btih",
        "infohash",
        "info_hash",
        "hash",
        "sha1",
        "ih",
    ]) {
        if let Some(h1) = normalize_v1_hex(&v1_raw) {
            entry.infohash_v1 = Some(h1);
        } else if let Some(h2) = normalize_v2_hex(&v1_raw) {
            entry.infohash_v2 = Some(h2);
        }
    }
    if let Some(v2_raw) = get_str(&[
        "infohash_v2",
        "v2_infohash",
        "btmh",
        "infohash2",
        "info_hash_v2",
        "bt2_infohash",
    ]) {
        if let Some(h2) = normalize_v2_hex(&v2_raw) {
            entry.infohash_v2 = Some(h2);
        }
    }

    // If the parent JSON object key itself is an infohash (e.g. { "<40-hex>": { seeders: 2 } })
    if entry.infohash_v1.is_none() && entry.infohash_v2.is_none() {
        if let Some(pk) = parent_key {
            if let Some(h1) = normalize_v1_hex(pk) {
                entry.infohash_v1 = Some(h1);
            } else if let Some(h2) = normalize_v2_hex(pk) {
                entry.infohash_v2 = Some(h2);
            }
        }
    }

    if entry.infohash_v1.is_none() && entry.infohash_v2.is_none() {
        return None;
    }

    if let Some(name) = get_str(&[
        "name",
        "display_name",
        "title",
        "filename",
        "file_name",
        "torrent_name",
        "shard_id",
        "id",
    ]) {
        entry.name = name;
    } else if entry.name.is_empty() {
        if let Some(pk) = parent_key {
            if normalize_v1_hex(pk).is_none() && normalize_v2_hex(pk).is_none() {
                entry.name = pk.to_string();
            }
        }
    }
    if entry.name.is_empty() {
        let ih = entry.primary_infohash().unwrap_or("unknown");
        let short_ih: String = ih.chars().take(12).collect();
        entry.name = format!("torrent_{short_ih}");
    }

    if let Some(sz) = get_u64(&[
        "size_bytes",
        "data_size",
        "total_size",
        "size",
        "bytes",
        "length",
        "file_size",
        "filesize",
    ]) {
        entry.size_bytes = sz;
    }

    entry.seeders = get_u64(&[
        "seeders",
        "seeds",
        "seed_count",
        "complete",
        "num_seeds",
        "seeder_count",
        "active_seeders",
    ])
    .and_then(|v| u32::try_from(v).ok())
    .or_else(|| extract_nested_u32(&lower_map, &["scrape", "swarm", "stats"], &["seeders", "seeds", "complete"]));

    entry.leechers = get_u64(&[
        "leechers",
        "peers",
        "incomplete",
        "leech_count",
        "num_leechers",
    ])
    .and_then(|v| u32::try_from(v).ok())
    .or_else(|| extract_nested_u32(&lower_map, &["scrape", "swarm", "stats"], &["leechers", "peers", "incomplete"]));

    entry.group = get_str(&[
        "group",
        "group_name",
        "collection",
        "category",
        "source",
        "corpus",
        "dataset",
        "tier",
    ]);

    for k in ["trackers", "announce", "announce_list", "tracker_urls"] {
        if let Some(v) = lower_map.get(k) {
            collect_string_list(v, &mut entry.trackers);
        }
    }
    for k in ["web_seeds", "webseeds", "url_list", "mirrors"] {
        if let Some(v) = lower_map.get(k) {
            collect_string_list(v, &mut entry.web_seeds);
        }
    }
    entry.torrent_url = get_str(&["torrent_url", "torrent", "download_url"]).or_else(|| {
        get_str(&["url"]).filter(|u| u.to_ascii_lowercase().ends_with(".torrent"))
    });

    if entry.magnet_uri.is_none() {
        entry.magnet_uri = entry.build_magnet_uri();
    }

    Some(entry)
}

fn extract_nested_u32(
    lower_map: &HashMap<String, &Value>,
    parents: &[&str],
    fields: &[&str],
) -> Option<u32> {
    for p in parents {
        if let Some(Value::Object(sub)) = lower_map.get(*p) {
            for (k, v) in sub {
                let kl = k.to_ascii_lowercase();
                if fields.iter().any(|f| *f == kl) {
                    if let Some(n) = value_as_u64(v).and_then(|x| u32::try_from(x).ok()) {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

fn value_as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f.round() as u64)),
        Value::String(s) => parse_human_size_bytes(s),
        _ => None,
    }
}

fn collect_string_list(v: &Value, dst: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            for part in s.split([',', '\n']) {
                let t = part.trim();
                if !t.is_empty() && !dst.iter().any(|x| x == t) {
                    dst.push(t.to_string());
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_string_list(item, dst);
            }
        }
        _ => {}
    }
}

fn looks_like_delimited_table(text: &str) -> bool {
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
    if first.starts_with("magnet:?") {
        return false;
    }
    first.contains(',') || first.contains('\t')
}

fn parse_delimited_table(text: &str) -> Vec<SwarmTrackerEntry> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    let Some(first_line) = lines.next() else {
        return Vec::new();
    };
    let delim = if first_line.matches('\t').count() >= first_line.matches(',').count()
        && first_line.contains('\t')
    {
        '\t'
    } else {
        ','
    };

    let first_cols = split_csv_row(first_line, delim);
    let has_header = first_cols.iter().any(|c| {
        let cl = c.trim().to_ascii_lowercase();
        matches!(
            cl.as_str(),
            "infohash"
                | "info_hash"
                | "infohash_v1"
                | "infohash_v2"
                | "btih"
                | "btmh"
                | "hash"
                | "magnet"
                | "magnet_uri"
                | "name"
                | "display_name"
                | "title"
                | "filename"
                | "seeders"
                | "seeds"
                | "size"
                | "size_bytes"
                | "data_size"
        )
    });

    let mut entries = Vec::new();
    if has_header {
        let headers: Vec<String> = first_cols
            .iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .collect();
        for line in lines {
            let cols = split_csv_row(line, delim);
            let mut obj = serde_json::Map::new();
            for (h, val) in headers.iter().zip(cols.iter()) {
                let v = val.trim();
                if !v.is_empty() {
                    obj.insert(h.clone(), Value::String(v.to_string()));
                }
            }
            if let Some(entry) = parse_json_object_entry(&obj, None) {
                entries.push(entry);
            }
        }
    } else {
        // Headerless rows: look for magnet/infohash columns directly
        for row_str in std::iter::once(first_line).chain(lines) {
            let cols = split_csv_row(row_str, delim);
            if let Some(entry) = parse_headerless_row(&cols) {
                entries.push(entry);
            }
        }
    }

    entries
}

fn parse_headerless_row(cols: &[String]) -> Option<SwarmTrackerEntry> {
    let mut entry: Option<SwarmTrackerEntry> = None;
    let mut extra_name: Option<String> = None;
    let mut extra_size: Option<u64> = None;

    for col in cols {
        let t = col.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("magnet:?") {
            if let Some(m) = parse_magnet_uri_entry(t) {
                entry = Some(m);
                continue;
            }
        }
        if entry.is_none() {
            if let Some(h1) = normalize_v1_hex(t) {
                entry = Some(SwarmTrackerEntry {
                    infohash_v1: Some(h1.clone()),
                    infohash_v2: None,
                    magnet_uri: None,
                    name: format!("torrent_{}", &h1[..12]),
                    size_bytes: 0,
                    seeders: None,
                    leechers: None,
                    group: None,
                    trackers: Vec::new(),
                    web_seeds: Vec::new(),
                    torrent_url: None,
                });
                continue;
            }
            if let Some(h2) = normalize_v2_hex(t) {
                entry = Some(SwarmTrackerEntry {
                    infohash_v1: None,
                    infohash_v2: Some(h2.clone()),
                    magnet_uri: None,
                    name: format!("torrent_{}", &h2[..12]),
                    size_bytes: 0,
                    seeders: None,
                    leechers: None,
                    group: None,
                    trackers: Vec::new(),
                    web_seeds: Vec::new(),
                    torrent_url: None,
                });
                continue;
            }
        }
        if extra_size.is_none() {
            if let Some(sz) = parse_human_size_bytes(t) {
                extra_size = Some(sz);
                continue;
            }
        }
        if extra_name.is_none() && !t.starts_with("http://") && !t.starts_with("https://") {
            extra_name = Some(t.to_string());
        }
    }

    let mut e = entry?;
    if let Some(n) = extra_name {
        if e.name.starts_with("torrent_") || e.name.is_empty() {
            e.name = n;
        }
    }
    if let Some(sz) = extra_size {
        if e.size_bytes == 0 {
            e.size_bytes = sz;
        }
    }
    if e.magnet_uri.is_none() {
        e.magnet_uri = e.build_magnet_uri();
    }
    Some(e)
}

fn parse_plain_text_feed(text: &str) -> Vec<SwarmTrackerEntry> {
    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        // Extract all magnet:? URIs on this line
        let mut rest = line;
        let mut found_magnet = false;
        while let Some(idx) = rest.find("magnet:?") {
            let candidate = &rest[idx..];
            let end = candidate
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']'))
                .unwrap_or(candidate.len());
            let magnet = &candidate[..end];
            if let Some(e) = parse_magnet_uri_entry(magnet) {
                entries.push(e);
                found_magnet = true;
            }
            rest = &candidate[end..];
        }
        if found_magnet {
            continue;
        }
        // Otherwise look for a standalone 40-char v1 or 64-char v2 infohash
        for token in line.split_whitespace() {
            let clean = token.trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '(' | ')'));
            if let Some(h2) = normalize_v2_hex(clean) {
                let mut e = SwarmTrackerEntry {
                    infohash_v1: None,
                    infohash_v2: Some(h2.clone()),
                    magnet_uri: None,
                    name: format!("torrent_{}", &h2[..12]),
                    size_bytes: 0,
                    seeders: None,
                    leechers: None,
                    group: None,
                    trackers: Vec::new(),
                    web_seeds: Vec::new(),
                    torrent_url: None,
                };
                e.magnet_uri = e.build_magnet_uri();
                entries.push(e);
                break;
            }
            if let Some(h1) = normalize_v1_hex(clean) {
                let mut e = SwarmTrackerEntry {
                    infohash_v1: Some(h1.clone()),
                    infohash_v2: None,
                    magnet_uri: None,
                    name: format!("torrent_{}", &h1[..12]),
                    size_bytes: 0,
                    seeders: None,
                    leechers: None,
                    group: None,
                    trackers: Vec::new(),
                    web_seeds: Vec::new(),
                    torrent_url: None,
                };
                e.magnet_uri = e.build_magnet_uri();
                entries.push(e);
                break;
            }
        }
    }
    entries
}

fn split_csv_row(line: &str, delim: char) -> Vec<String> {
    let mut cols = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else if c == delim {
            cols.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    cols.push(cur);
    cols
}

fn deduplicate_entries(entries: Vec<SwarmTrackerEntry>) -> Vec<SwarmTrackerEntry> {
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<SwarmTrackerEntry> = Vec::with_capacity(entries.len());

    for entry in entries {
        let Some(key) = entry.dedup_key() else {
            continue;
        };
        if let Some(&idx) = index_by_key.get(&key) {
            let dst = &mut merged[idx];
            if dst.infohash_v1.is_none() {
                dst.infohash_v1 = entry.infohash_v1;
            }
            if dst.infohash_v2.is_none() {
                dst.infohash_v2 = entry.infohash_v2;
            }
            if (dst.name.is_empty() || dst.name.starts_with("torrent_"))
                && !entry.name.is_empty()
                && !entry.name.starts_with("torrent_")
            {
                dst.name = entry.name;
            }
            if dst.size_bytes == 0 && entry.size_bytes > 0 {
                dst.size_bytes = entry.size_bytes;
            }
            if dst.seeders.is_none() {
                dst.seeders = entry.seeders;
            }
            if dst.leechers.is_none() {
                dst.leechers = entry.leechers;
            }
            if dst.group.is_none() {
                dst.group = entry.group;
            }
            if dst.torrent_url.is_none() {
                dst.torrent_url = entry.torrent_url;
            }
            for tr in entry.trackers {
                if !dst.trackers.iter().any(|x| x == &tr) {
                    dst.trackers.push(tr);
                }
            }
            for ws in entry.web_seeds {
                if !dst.web_seeds.iter().any(|x| x == &ws) {
                    dst.web_seeds.push(ws);
                }
            }
            dst.magnet_uri = dst.build_magnet_uri();
        } else {
            let idx = merged.len();
            index_by_key.insert(key, idx);
            merged.push(entry);
        }
    }

    merged
}

/// Normalizes a 40-char hex or 32-char RFC 4648 base32 BitTorrent v1 infohash to lowercase hex.
pub fn normalize_v1_hex(raw: &str) -> Option<String> {
    let s = raw
        .trim()
        .strip_prefix("urn:btih:")
        .or_else(|| raw.trim().strip_prefix("URN:BTIH:"))
        .or_else(|| raw.trim().strip_prefix("btih:"))
        .unwrap_or(raw.trim());
    if s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(s.to_ascii_lowercase());
    }
    if s.len() == 32 {
        if let Some(decoded) = decode_rfc4648_base32_20bytes(s) {
            return Some(hex::encode(decoded));
        }
    }
    None
}

/// Normalizes a 64-char hex BitTorrent v2 infohash (with optional `urn:btmh:1220` / `bt2:` prefix).
pub fn normalize_v2_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let s = lower
        .strip_prefix("urn:btmh:1220")
        .or_else(|| lower.strip_prefix("btmh:1220"))
        .or_else(|| lower.strip_prefix("bt2:"))
        .unwrap_or(&lower);
    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(s.to_string())
    } else {
        None
    }
}

fn decode_rfc4648_base32_20bytes(input: &str) -> Option<[u8; 20]> {
    if input.len() != 32 {
        return None;
    }
    let mut out = [0u8; 20];
    let mut bit_buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut out_idx = 0usize;
    for b in input.bytes() {
        let val: u32 = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a') as u32,
            b'2'..=b'7' => (b - b'2' + 26) as u32,
            _ => return None,
        };
        bit_buf = (bit_buf << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out[out_idx] = ((bit_buf >> bits) & 0xff) as u8;
            out_idx += 1;
        }
    }
    if out_idx == 20 { Some(out) } else { None }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wrapped_json_and_ator_style_map_and_filters() {
        let json = r#"{
            "torrents": [
                {
                    "display_name": "aa_derived_mirror_metadata_20260101.tar",
                    "infohash": "0123456789abcdef0123456789abcdef01234567",
                    "data_size": "12.5 GB",
                    "seeders": 2,
                    "leechers": 5,
                    "group_name": "aa_metadata",
                    "trackers": ["udp://tracker.opentrackr.org:1337/announce"]
                },
                {
                    "name": "libgen_rs_non_fic_0001.zip",
                    "btih": "abcdef0123456789abcdef0123456789abcdef01",
                    "size_bytes": 5000000000,
                    "scrape": { "seeders": 42, "leechers": 3 },
                    "collection": "libgen_rs"
                }
            ]
        }"#;
        let entries = parse_swarm_tracker_bytes(json.as_bytes(), Some("ator.json")).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].size_bytes, 12_500_000_000);
        assert_eq!(entries[0].seeders, Some(2));
        assert_eq!(entries[1].seeders, Some(42));
        assert!(entries[0]
            .build_magnet_uri()
            .unwrap()
            .contains("tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce"));

        // Filter to endangered swarms (<= 5 seeders)
        let endangered = filter_swarm_tracker_entries(
            &entries,
            &SwarmTrackerFilter {
                max_seeders: Some(5),
                ..Default::default()
            },
        );
        assert_eq!(endangered.len(), 1);
        assert_eq!(endangered[0].name, "aa_derived_mirror_metadata_20260101.tar");

        // Infohash-keyed map format
        let keyed = r#"{
            "1111111111111111111111111111111111111111": {
                "filename": "scimag_000001.zip",
                "size": "4 GiB",
                "seeds": 1
            }
        }"#;
        let map_entries = parse_swarm_tracker_bytes(keyed.as_bytes(), None).unwrap();
        assert_eq!(map_entries.len(), 1);
        assert_eq!(map_entries[0].infohash_v1.as_deref(), Some("1111111111111111111111111111111111111111"));
        assert_eq!(map_entries[0].size_bytes, 4 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parses_csv_ndjson_and_base32_magnets_with_dedup() {
        let csv = "name,infohash,size,seeders,group\n\"Physics, Vol. 1\",aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa,250 MB,3,open_science\n";
        let csv_entries = parse_swarm_tracker_bytes(csv.as_bytes(), Some("feed.csv")).unwrap();
        assert_eq!(csv_entries.len(), 1);
        assert_eq!(csv_entries[0].name, "Physics, Vol. 1");
        assert_eq!(csv_entries[0].size_bytes, 250_000_000);
        assert_eq!(csv_entries[0].seeders, Some(3));

        // Base32 magnet (32 'A's == 20 zero bytes == 40 '0' hex chars) + duplicate hex line
        let plain = "# comment\nmagnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=Zero+Archive&tr=https%3A%2F%2Ftracker.example%2Fannounce\n0000000000000000000000000000000000000000\n";
        let plain_entries = parse_swarm_tracker_bytes(plain.as_bytes(), None).unwrap();
        assert_eq!(plain_entries.len(), 1);
        assert_eq!(
            plain_entries[0].infohash_v1.as_deref(),
            Some("0000000000000000000000000000000000000000")
        );
        assert_eq!(plain_entries[0].name, "Zero Archive");
        assert_eq!(plain_entries[0].trackers, vec!["https://tracker.example/announce"]);
    }
}
