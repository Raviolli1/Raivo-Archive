//! Zero-SSH "Seedbox Mode" for the Raivo Archive desktop app:
//! - Connects directly to an existing seedbox's **qBittorrent WebUI API v2** or
//!   **Transmission RPC** over HTTP(S) (no SSH, no Docker, no root, no second BitTorrent engine).
//! - Persists credentials strictly locally (`<data_dir>/seedbox_config.json`, `0600` on Unix)
//!   and NEVER exports passwords in backups, Nostr sync, or UI views.
//! - Runs a **rarest-first disk-budget planner** over subscribed curators, external swarm
//!   tracker feeds, and local Hot v2 books—deduplicating against torrents already seeding on
//!   the user's seedbox.
//! - Either pushes selected swarms directly to the seedbox tagged `raivo-archive` OR exports
//!   a portable 1-click `.zip` pack (`torrents/*.torrent` + `magnets.txt` + instructions) for
//!   10-second drag-and-drop into any WebUI.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, ORIGIN, REFERER, SET_COOKIE};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::epub::build_store_zip;
use crate::error::ReaderCoreError;

/// Default tag / label applied to Raivo-managed torrents pushed to a seedbox.
pub const DEFAULT_SEEDBOX_TAG: &str = "raivo-archive";
/// Default disk budget (`500 GiB`) for Seedbox Mode planning.
pub const DEFAULT_SEEDBOX_BUDGET_BYTES: u64 = 500 * 1024 * 1024 * 1024;
/// Default maximum seeder threshold prioritized by the rarest-first planner.
pub const DEFAULT_SEEDBOX_MAX_SEEDERS: u32 = 10;
/// Default safety cap on torrents added in a single push or `.zip` export.
pub const DEFAULT_SEEDBOX_MAX_TORRENTS: usize = 250;
/// Maximum size (`16 MiB`) fetched for a remote `.torrent` file when assembling a seedbox pack.
pub const MAX_SEEDBOX_TORRENT_BYTES: usize = 16 * 1024 * 1024;

/// Supported seedbox remote Web API backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedboxClientKind {
    Qbittorrent,
    Transmission,
}

impl SeedboxClientKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Qbittorrent => "qBittorrent WebUI",
            Self::Transmission => "Transmission RPC",
        }
    }
}

/// Persisted local seedbox configuration (stored at `<data_dir>/seedbox_config.json`).
/// Passwords remain strictly local and are never included in backups or Nostr sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxConfig {
    pub schema_version: u32,
    pub client: SeedboxClientKind,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default = "default_seedbox_tag")]
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_path: Option<String>,
    #[serde(default = "default_seedbox_budget")]
    pub disk_budget_bytes: u64,
    #[serde(default = "default_seedbox_max_seeders")]
    pub target_max_seeders: u32,
    #[serde(default)]
    pub paused: bool,
}

fn default_seedbox_tag() -> String {
    DEFAULT_SEEDBOX_TAG.to_owned()
}

fn default_seedbox_budget() -> u64 {
    DEFAULT_SEEDBOX_BUDGET_BYTES
}

fn default_seedbox_max_seeders() -> u32 {
    DEFAULT_SEEDBOX_MAX_SEEDERS
}

impl Default for SeedboxConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            client: SeedboxClientKind::Qbittorrent,
            url: String::new(),
            username: None,
            password: None,
            tag: DEFAULT_SEEDBOX_TAG.to_owned(),
            category: None,
            save_path: None,
            disk_budget_bytes: DEFAULT_SEEDBOX_BUDGET_BYTES,
            target_max_seeders: DEFAULT_SEEDBOX_MAX_SEEDERS,
            paused: false,
        }
    }
}

impl SeedboxConfig {
    pub fn load_or_default(path: &Path) -> Result<Self, ReaderCoreError> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let raw = fs::read(path)?;
        let mut cfg: Self = serde_json::from_slice(&raw)?;
        if cfg.schema_version == 0 {
            cfg.schema_version = 1;
        }
        if cfg.tag.trim().is_empty() {
            cfg.tag = DEFAULT_SEEDBOX_TAG.to_owned();
        }
        if cfg.disk_budget_bytes == 0 {
            cfg.disk_budget_bytes = DEFAULT_SEEDBOX_BUDGET_BYTES;
        }
        Ok(cfg)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ReaderCoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn is_configured(&self) -> bool {
        !self.url.trim().is_empty()
    }

    pub fn to_view(&self) -> SeedboxConfigView {
        SeedboxConfigView {
            configured: self.is_configured(),
            client: self.client,
            url: self.url.clone(),
            username: self.username.clone(),
            has_password: self.password.as_deref().is_some_and(|p| !p.is_empty()),
            tag: self.tag.clone(),
            category: self.category.clone(),
            save_path: self.save_path.clone(),
            disk_budget_bytes: self.disk_budget_bytes,
            target_max_seeders: self.target_max_seeders,
            paused: self.paused,
        }
    }
}

/// Safe UI projection of [`SeedboxConfig`] that NEVER exposes the plaintext password.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxConfigView {
    pub configured: bool,
    pub client: SeedboxClientKind,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub has_password: bool,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_path: Option<String>,
    pub disk_budget_bytes: u64,
    pub target_max_seeders: u32,
    pub paused: bool,
}

/// Request payload for saving or updating Seedbox Mode credentials and defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveSeedboxConfigRequest {
    pub client: SeedboxClientKind,
    pub url: String,
    #[serde(default)]
    pub username: Option<String>,
    /// `None` preserves any previously saved password; `Some("")` clears it; `Some(pw)` replaces it.
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub save_path: Option<String>,
    #[serde(default)]
    pub disk_budget_bytes: Option<u64>,
    #[serde(default)]
    pub target_max_seeders: Option<u32>,
    #[serde(default)]
    pub paused: Option<bool>,
}

/// Single torrent item reported live by a connected qBittorrent or Transmission seedbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxTorrentItem {
    pub infohash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_infohash: Option<String>,
    pub name: String,
    pub state: String,
    pub is_seeding: bool,
    pub progress_pct: f64,
    pub size_bytes: u64,
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub ratio: f64,
    pub upload_rate_bps: u64,
    pub download_rate_bps: u64,
    pub tagged_raivo: bool,
}

/// Live connectivity and seeding telemetry fetched from the user's connected seedbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxStatusSnapshot {
    pub connected: bool,
    pub client: SeedboxClientKind,
    pub client_version: String,
    pub url: String,
    pub tag: String,
    pub total_seedbox_torrents: usize,
    pub managed_count: usize,
    pub seeding_count: usize,
    pub downloading_count: usize,
    pub managed_size_bytes: u64,
    pub total_uploaded_bytes: u64,
    pub total_downloaded_bytes: u64,
    pub overall_ratio: f64,
    pub upload_rate_bps: u64,
    pub download_rate_bps: u64,
    pub managed_torrents: Vec<SeedboxTorrentItem>,
}

/// One candidate swarm eligible for pushing to a seedbox or bundling into a `.zip` pack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxCandidate {
    pub name: String,
    pub infohash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_infohash: Option<String>,
    pub magnet_uri: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_seeders: Option<u32>,
    pub tier: String,
    pub source: String,
    pub has_torrent_file: bool,
    pub already_on_seedbox: bool,
    #[serde(skip)]
    pub torrent_path: Option<PathBuf>,
    #[serde(skip)]
    pub torrent_url: Option<String>,
}

/// Request payload for planning, pushing, or exporting a `.zip` seedbox pack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxPlanRequest {
    #[serde(default = "default_true")]
    pub include_curators: bool,
    #[serde(default)]
    pub include_local_library: bool,
    /// Optional external swarm tracker URL, local path, or pasted JSON/NDJSON/CSV/magnet list.
    #[serde(default)]
    pub swarm_tracker_input: Option<String>,
    /// Optional disk budget override (falls back to saved config or 500 GiB).
    #[serde(default)]
    pub disk_budget_bytes: Option<u64>,
    /// Optional upper seeder-count filter (e.g., `10` or `3` for endangered swarms).
    #[serde(default)]
    pub max_seeders: Option<u32>,
    /// Optional max single-swarm size cap in bytes.
    #[serde(default)]
    pub max_shard_size_bytes: Option<u64>,
    /// Optional case-insensitive keyword filter.
    #[serde(default)]
    pub match_query: Option<String>,
    /// Maximum number of new swarms to select in one plan/push/export (defaults to 250).
    #[serde(default)]
    pub max_torrents: Option<usize>,
    /// When true and a seedbox is configured, queries the seedbox to skip already-present hashes
    /// and subtract existing `raivo-archive` bytes from the remaining budget.
    #[serde(default = "default_true")]
    pub check_existing_on_seedbox: bool,
}

fn default_true() -> bool {
    true
}

/// Result of running the rarest-first disk-budget planner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxPlan {
    pub budget_bytes: u64,
    pub already_managed_bytes: u64,
    pub remaining_budget_bytes: u64,
    pub selected_bytes: u64,
    pub total_candidates: usize,
    pub already_on_seedbox_count: usize,
    pub skipped_over_budget_count: usize,
    pub with_torrent_file_count: usize,
    pub magnet_only_count: usize,
    pub selected: Vec<SeedboxCandidate>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Report returned after pushing a planned batch directly to qBittorrent or Transmission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxPushReport {
    pub client: SeedboxClientKind,
    pub tag: String,
    pub pushed_count: usize,
    pub pushed_torrent_files: usize,
    pub pushed_magnets: usize,
    pub already_present_count: usize,
    pub failed_count: usize,
    pub pushed_bytes: u64,
    pub errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SeedboxStatusSnapshot>,
}

/// Report returned after exporting a 1-click `.zip` pack for manual drag-and-drop into a seedbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedboxZipExportResult {
    pub output_path: String,
    pub byte_len: usize,
    pub total_swarms: usize,
    pub torrent_files_included: usize,
    pub magnet_links_included: usize,
    pub estimated_payload_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64_zip: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Normalizes and validates a seedbox WebUI / RPC base URL.
pub fn normalize_seedbox_url(raw: &str) -> Result<String, ReaderCoreError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "Enter your seedbox WebUI URL (e.g. https://box.example.com/qbittorrent or http://127.0.0.1:8080)."
                .into(),
        ));
    }
    let low = trimmed.to_ascii_lowercase();
    if !low.starts_with("http://") && !low.starts_with("https://") {
        return Err(ReaderCoreError::InvalidRequest(
            "Seedbox URL must start with http:// or https://".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Returns `true` when `url` targets loopback (`127.0.0.1`, `localhost`, `[::1]`).
pub fn is_loopback_http_url(url: &str) -> bool {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or("");
    let authority = stripped.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn origin_from_url(url: &str) -> String {
    let scheme_end = url.find("://").map(|i| i + 3).unwrap_or(0);
    match url[scheme_end..].find('/') {
        Some(rel) => url[..scheme_end + rel].to_owned(),
        None => url.to_owned(),
    }
}

fn build_http_client(
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<Client, ReaderCoreError> {
    let mut builder = Client::builder()
        .timeout(timeout)
        .user_agent(concat!("raivo-archive/", env!("CARGO_PKG_VERSION")));
    if let Some(proxy_addr) = socks5_proxy {
        let proxy_url = if proxy_addr.contains("://") {
            proxy_addr.to_owned()
        } else {
            format!("socks5h://{proxy_addr}")
        };
        let proxy = reqwest::Proxy::all(&proxy_url)
            .map_err(|e| ReaderCoreError::InvalidRequest(format!("invalid SOCKS5 proxy: {e}")))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("failed building HTTP client: {e}")))
}

fn url_encode_form_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn random_multipart_boundary() -> String {
    let mut rnd = [0u8; 12];
    if getrandom::fill(&mut rnd).is_err() {
        rnd = [0x52, 0x61, 0x69, 0x76, 0x6f, 0x53, 0x65, 0x65, 0x64, 0x62, 0x6f, 0x78];
    }
    format!("----RaivoSeedbox{}", hex::encode(rnd))
}

/// Sanitizes a candidate name into a safe `.torrent` filename stem.
pub fn sanitize_torrent_filename(name: &str, fallback_hash: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches(|c| c == '_' || c == '.');
    let stem = if trimmed.is_empty() {
        fallback_hash.chars().take(16).collect::<String>()
    } else {
        trimmed.chars().take(72).collect::<String>()
    };
    let stem = stem.strip_suffix(".torrent").unwrap_or(&stem);
    format!("{stem}.torrent")
}

/// Builds a canonical magnet URI for a v1 (40-hex) or v2 (64-hex) infohash with optional trackers & name.
pub fn build_magnet_uri(infohash: &str, name: &str, trackers: &[String], web_seeds: &[String]) -> String {
    let ih = infohash.trim().to_ascii_lowercase();
    let mut uri = if ih.len() == 64 {
        format!("magnet:?xt=urn:btmh:1220{ih}")
    } else {
        format!("magnet:?xt=urn:btih:{ih}")
    };
    if !name.trim().is_empty() {
        uri.push_str("&dn=");
        uri.push_str(&url_encode_form_value(name.trim()));
    }
    for tr in trackers {
        let t = tr.trim();
        if !t.is_empty() {
            uri.push_str("&tr=");
            uri.push_str(&url_encode_form_value(t));
        }
    }
    for ws in web_seeds {
        let w = ws.trim();
        if !w.is_empty() {
            uri.push_str("&ws=");
            uri.push_str(&url_encode_form_value(w));
        }
    }
    uri
}

/// Pure rarest-first disk-budget planner.
///
/// Deduplicates candidates by infohash, skips hashes already present on the seedbox, applies
/// `max_seeders` / `max_shard_size_bytes` / `match_query` filters, orders rarest-first, and
/// greedily packs swarms within `budget_bytes - already_managed_bytes` up to `max_torrents`.
#[allow(clippy::too_many_arguments)]
pub fn plan_seedbox_swarms(
    raw_candidates: Vec<SeedboxCandidate>,
    existing_hashes: &HashSet<String>,
    already_managed_bytes: u64,
    budget_bytes: u64,
    max_seeders: Option<u32>,
    max_shard_size_bytes: Option<u64>,
    match_query: Option<&str>,
    max_torrents: usize,
    warnings: Vec<String>,
) -> SeedboxPlan {
    // 1. Deduplicate by lowercase infohash, preferring entries that carry a real `.torrent` file.
    let mut dedup: HashMap<String, SeedboxCandidate> = HashMap::new();
    for mut cand in raw_candidates {
        let key = cand.infohash.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        cand.infohash = key.clone();
        if let Some(ref mut sec) = cand.secondary_infohash {
            *sec = sec.trim().to_ascii_lowercase();
        }
        let present = existing_hashes.contains(&key)
            || cand
                .secondary_infohash
                .as_deref()
                .is_some_and(|s| existing_hashes.contains(s));
        cand.already_on_seedbox = present;

        match dedup.get_mut(&key) {
            Some(prev) => {
                if !prev.has_torrent_file && cand.has_torrent_file {
                    prev.has_torrent_file = true;
                    prev.torrent_path = cand.torrent_path;
                    prev.torrent_url = cand.torrent_url;
                }
                if prev.estimated_seeders.is_none() && cand.estimated_seeders.is_some() {
                    prev.estimated_seeders = cand.estimated_seeders;
                }
                if prev.size_bytes == 0 && cand.size_bytes > 0 {
                    prev.size_bytes = cand.size_bytes;
                }
                if cand.already_on_seedbox {
                    prev.already_on_seedbox = true;
                }
            }
            None => {
                dedup.insert(key, cand);
            }
        }
    }

    let query_lower = match_query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut total_candidates = 0usize;
    let mut already_on_seedbox_count = 0usize;
    let mut eligible = Vec::new();

    for cand in dedup.into_values() {
        if let Some(ref q) = query_lower {
            let hay = format!(
                "{} {} {} {}",
                cand.name.to_ascii_lowercase(),
                cand.infohash,
                cand.source.to_ascii_lowercase(),
                cand.tier.to_ascii_lowercase()
            );
            if !hay.contains(q) {
                continue;
            }
        }
        if let Some(max_sz) = max_shard_size_bytes {
            if cand.size_bytes > max_sz {
                continue;
            }
        }
        if let Some(max_s) = max_seeders {
            if let Some(est) = cand.estimated_seeders {
                if est > max_s {
                    continue;
                }
            }
        }
        total_candidates += 1;
        if cand.already_on_seedbox {
            already_on_seedbox_count += 1;
            continue;
        }
        eligible.push(cand);
    }

    let tier_rank = |tier: &str| -> u8 {
        match tier {
            "search_index" | "SearchIndex" => 0,
            "rpk_pack" | "core_library" | "CoreLibrary" => 1,
            "codec_artifact" => 2,
            "local_library" => 3,
            _ => 4,
        }
    };

    // Rarest known seeder count first, then unknown seeder count, then higher-priority tier,
    // then smaller size (packing more distinct endangered swarms inside the budget).
    eligible.sort_by(|a, b| {
        let ra = match a.estimated_seeders {
            Some(s) => (0u8, s),
            None => (1u8, u32::MAX),
        };
        let rb = match b.estimated_seeders {
            Some(s) => (0u8, s),
            None => (1u8, u32::MAX),
        };
        ra.cmp(&rb)
            .then_with(|| tier_rank(&a.tier).cmp(&tier_rank(&b.tier)))
            .then_with(|| a.size_bytes.cmp(&b.size_bytes))
            .then_with(|| a.name.cmp(&b.name))
    });

    let remaining_budget_bytes = budget_bytes.saturating_sub(already_managed_bytes);
    let cap = max_torrents.clamp(1, 5_000);
    let mut selected = Vec::new();
    let mut selected_bytes: u64 = 0;
    let mut skipped_over_budget_count = 0usize;

    for cand in eligible {
        if selected.len() >= cap {
            skipped_over_budget_count += 1;
            continue;
        }
        let next_total = selected_bytes.saturating_add(cand.size_bytes);
        if cand.size_bytes > 0 && next_total > remaining_budget_bytes {
            skipped_over_budget_count += 1;
            continue;
        }
        selected_bytes = next_total;
        selected.push(cand);
    }

    let with_torrent_file_count = selected.iter().filter(|c| c.has_torrent_file).count();
    let magnet_only_count = selected.len().saturating_sub(with_torrent_file_count);

    SeedboxPlan {
        budget_bytes,
        already_managed_bytes,
        remaining_budget_bytes,
        selected_bytes,
        total_candidates,
        already_on_seedbox_count,
        skipped_over_budget_count,
        with_torrent_file_count,
        magnet_only_count,
        selected,
        warnings,
    }
}

/// Builds a portable `.zip` archive containing `.torrent` files, `magnets.txt`,
/// `seedbox_manifest.json`, and 10-second `README_SEEDBOX.txt` instructions.
pub fn build_seedbox_pack_zip(
    plan: &SeedboxPlan,
    tag: &str,
    resolved_torrents: &HashMap<String, Vec<u8>>,
) -> (Vec<u8>, usize, usize) {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();
    let mut torrent_files_included = 0usize;
    let mut magnet_lines: Vec<String> = Vec::new();

    for (idx, cand) in plan.selected.iter().enumerate() {
        magnet_lines.push(cand.magnet_uri.clone());
        if let Some(bytes) = resolved_torrents.get(&cand.infohash) {
            let base = sanitize_torrent_filename(&cand.name, &cand.infohash);
            let mut fname = format!("torrents/{:03}_{base}", idx + 1);
            if !used_names.insert(fname.clone()) {
                let short: String = cand.infohash.chars().take(8).collect();
                fname = format!("torrents/{:03}_{short}_{base}", idx + 1);
                used_names.insert(fname.clone());
            }
            entries.push((fname, bytes.clone()));
            torrent_files_included += 1;
        }
    }

    let magnets_txt = if magnet_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", magnet_lines.join("\n"))
    };
    entries.push(("magnets.txt".to_owned(), magnets_txt.into_bytes()));

    let manifest_json = serde_json::to_vec_pretty(&serde_json::json!({
        "format": "raivo-seedbox-pack-v1",
        "tag": tag,
        "disk_budget_bytes": plan.budget_bytes,
        "selected_bytes": plan.selected_bytes,
        "selected_count": plan.selected.len(),
        "torrent_files_included": torrent_files_included,
        "magnet_links_included": magnet_lines.len(),
        "swarms": plan.selected,
    }))
    .unwrap_or_else(|_| b"{}".to_vec());
    entries.push(("seedbox_manifest.json".to_owned(), manifest_json));

    let readme = format!(
        "Raivo Archive — Seedbox Torrent Pack\n\
         ====================================\n\
         Selected swarms:        {}\n\
         .torrent files inside:  {}\n\
         Magnet links in file:   {}\n\
         Estimated payload size: {:.2} GiB (budget {:.2} GiB)\n\
         Recommended tag/label:  {tag}\n\n\
         Quick 10-second setup (qBittorrent / Transmission / rTorrent / Deluge):\n\
         1. Make sure Mainline DHT is ENABLED in your seedbox client settings.\n\
         2. Unzip this archive and drag-and-drop the files in `torrents/` directly into\n\
            your seedbox WebUI (set tag/label to `{tag}`).\n\
         3. For magnet-only swarms (or all swarms at once), open `magnets.txt`, copy all\n\
            lines, and paste them into qBittorrent -> Add Torrent Link (set tag `{tag}`).\n",
        plan.selected.len(),
        torrent_files_included,
        magnet_lines.len(),
        plan.selected_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        plan.budget_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
    );
    entries.push(("README_SEEDBOX.txt".to_owned(), readme.into_bytes()));

    let zip_bytes = build_store_zip(&entries);
    (zip_bytes, torrent_files_included, magnet_lines.len())
}

// ============================================================================
// Remote Seedbox Clients (qBittorrent WebUI API v2 + Transmission RPC)
// ============================================================================

/// Fetches live seedbox connection status, existing infohashes (across ALL torrents on the
/// seedbox for deduplication), and live telemetry for Raivo-tagged torrents.
pub fn fetch_seedbox_status(
    cfg: &SeedboxConfig,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<(SeedboxStatusSnapshot, HashSet<String>), ReaderCoreError> {
    let base_url = normalize_seedbox_url(&cfg.url)?;
    let client = build_http_client(socks5_proxy, timeout)?;
    let tag = if cfg.tag.trim().is_empty() {
        DEFAULT_SEEDBOX_TAG
    } else {
        cfg.tag.trim()
    };

    match cfg.client {
        SeedboxClientKind::Qbittorrent => qbittorrent_fetch_status(&client, &base_url, cfg, tag),
        SeedboxClientKind::Transmission => transmission_fetch_status(&client, &base_url, cfg, tag),
    }
}

/// Pushes a planned list of swarms directly into qBittorrent or Transmission with the configured tag.
pub fn push_candidates_to_seedbox(
    cfg: &SeedboxConfig,
    plan: &SeedboxPlan,
    resolved_torrents: &HashMap<String, Vec<u8>>,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<SeedboxPushReport, ReaderCoreError> {
    let base_url = normalize_seedbox_url(&cfg.url)?;
    let client = build_http_client(socks5_proxy, timeout)?;
    let tag = if cfg.tag.trim().is_empty() {
        DEFAULT_SEEDBOX_TAG.to_owned()
    } else {
        cfg.tag.trim().to_owned()
    };

    let (mut pushed_count, mut pushed_torrent_files, mut pushed_magnets) = (0usize, 0usize, 0usize);
    let (mut already_present_count, mut failed_count) = (plan.already_on_seedbox_count, 0usize);
    let mut pushed_bytes: u64 = 0;
    let mut errors: Vec<String> = Vec::new();

    match cfg.client {
        SeedboxClientKind::Qbittorrent => {
            let cookie = qbittorrent_login(&client, &base_url, cfg)?;
            let (_, existing) = qbittorrent_fetch_status_with_cookie(&client, &base_url, &cookie, &tag)?;
            for cand in &plan.selected {
                if existing.contains(&cand.infohash)
                    || cand
                        .secondary_infohash
                        .as_deref()
                        .is_some_and(|s| existing.contains(s))
                {
                    already_present_count += 1;
                    continue;
                }
                let torrent_bytes = resolved_torrents.get(&cand.infohash).map(Vec::as_slice);
                match qbittorrent_add_one(&client, &base_url, &cookie, cfg, &tag, cand, torrent_bytes) {
                    Ok(()) => {
                        pushed_count += 1;
                        if torrent_bytes.is_some() {
                            pushed_torrent_files += 1;
                        } else {
                            pushed_magnets += 1;
                        }
                        pushed_bytes = pushed_bytes.saturating_add(cand.size_bytes);
                    }
                    Err(err) => {
                        failed_count += 1;
                        errors.push(format!("{}: {err}", cand.name));
                    }
                }
            }
            let status = qbittorrent_fetch_status_with_cookie(&client, &base_url, &cookie, &tag)
                .ok()
                .map(|(s, _)| s);
            Ok(SeedboxPushReport {
                client: cfg.client,
                tag,
                pushed_count,
                pushed_torrent_files,
                pushed_magnets,
                already_present_count,
                failed_count,
                pushed_bytes,
                errors,
                status,
            })
        }
        SeedboxClientKind::Transmission => {
            let rpc_url = normalize_transmission_rpc_url(&base_url);
            let mut session_id = String::new();
            let (_, existing) =
                transmission_fetch_status_with_session(&client, &rpc_url, cfg, &tag, &mut session_id)?;
            for cand in &plan.selected {
                if existing.contains(&cand.infohash)
                    || cand
                        .secondary_infohash
                        .as_deref()
                        .is_some_and(|s| existing.contains(s))
                {
                    already_present_count += 1;
                    continue;
                }
                let torrent_bytes = resolved_torrents.get(&cand.infohash).map(Vec::as_slice);
                match transmission_add_one(
                    &client,
                    &rpc_url,
                    cfg,
                    &tag,
                    cand,
                    torrent_bytes,
                    &mut session_id,
                ) {
                    Ok(TransmissionAddOutcome::Added) => {
                        pushed_count += 1;
                        if torrent_bytes.is_some() {
                            pushed_torrent_files += 1;
                        } else {
                            pushed_magnets += 1;
                        }
                        pushed_bytes = pushed_bytes.saturating_add(cand.size_bytes);
                    }
                    Ok(TransmissionAddOutcome::Duplicate) => {
                        already_present_count += 1;
                    }
                    Err(err) => {
                        failed_count += 1;
                        errors.push(format!("{}: {err}", cand.name));
                    }
                }
            }
            let status = transmission_fetch_status_with_session(
                &client,
                &rpc_url,
                cfg,
                &tag,
                &mut session_id,
            )
            .ok()
            .map(|(s, _)| s);
            Ok(SeedboxPushReport {
                client: cfg.client,
                tag,
                pushed_count,
                pushed_torrent_files,
                pushed_magnets,
                already_present_count,
                failed_count,
                pushed_bytes,
                errors,
                status,
            })
        }
    }
}

// --- qBittorrent WebUI API v2 helpers ---

fn qbittorrent_login(
    client: &Client,
    base_url: &str,
    cfg: &SeedboxConfig,
) -> Result<Option<String>, ReaderCoreError> {
    let user = cfg.username.as_deref().unwrap_or("").trim();
    let pass = cfg.password.as_deref().unwrap_or("");
    if user.is_empty() && pass.is_empty() {
        return Ok(None);
    }

    let origin = origin_from_url(base_url);
    let body = format!(
        "username={}&password={}",
        url_encode_form_value(user),
        url_encode_form_value(pass)
    );
    let resp = client
        .post(format!("{base_url}/api/v2/auth/login"))
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(REFERER, format!("{base_url}/"))
        .header(ORIGIN, &origin)
        .body(body)
        .send()
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("qBittorrent login request failed: {e}")))?;

    let status = resp.status();
    let mut cookies = Vec::new();
    for val in resp.headers().get_all(SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(pair) = s.split(';').next() {
                let p = pair.trim();
                if !p.is_empty() {
                    cookies.push(p.to_owned());
                }
            }
        }
    }
    let text = resp.text().unwrap_or_default();
    if !status.is_success() || text.trim().eq_ignore_ascii_case("fails.") {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "qBittorrent authentication failed (HTTP {}): check username, password, and WebUI URL.",
            status.as_u16()
        )));
    }
    if cookies.is_empty() {
        Ok(None)
    } else {
        Ok(Some(cookies.join("; ")))
    }
}

fn qbittorrent_fetch_status(
    client: &Client,
    base_url: &str,
    cfg: &SeedboxConfig,
    tag: &str,
) -> Result<(SeedboxStatusSnapshot, HashSet<String>), ReaderCoreError> {
    let cookie = qbittorrent_login(client, base_url, cfg)?;
    qbittorrent_fetch_status_with_cookie(client, base_url, &cookie, tag)
}

fn qbittorrent_fetch_status_with_cookie(
    client: &Client,
    base_url: &str,
    cookie: &Option<String>,
    tag: &str,
) -> Result<(SeedboxStatusSnapshot, HashSet<String>), ReaderCoreError> {
    let origin = origin_from_url(base_url);
    let mut ver_req = client
        .get(format!("{base_url}/api/v2/app/version"))
        .header(REFERER, format!("{base_url}/"))
        .header(ORIGIN, &origin);
    if let Some(c) = cookie {
        ver_req = ver_req.header(COOKIE, c);
    }
    let ver_resp = ver_req.send().map_err(|e| {
        ReaderCoreError::InvalidRequest(format!("could not reach qBittorrent WebUI at {base_url}: {e}"))
    })?;
    if ver_resp.status().as_u16() == 403 {
        return Err(ReaderCoreError::InvalidRequest(
            "qBittorrent returned HTTP 403 Forbidden: check credentials or WebUI IP/host header settings."
                .into(),
        ));
    }
    if !ver_resp.status().is_success() {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "qBittorrent WebUI returned HTTP {} at /api/v2/app/version",
            ver_resp.status().as_u16()
        )));
    }
    let client_version = ver_resp.text().unwrap_or_default().trim().to_owned();

    let mut list_req = client
        .get(format!("{base_url}/api/v2/torrents/info"))
        .header(REFERER, format!("{base_url}/"))
        .header(ORIGIN, &origin);
    if let Some(c) = cookie {
        list_req = list_req.header(COOKIE, c);
    }
    let list_resp = list_req.send().map_err(|e| {
        ReaderCoreError::InvalidRequest(format!("failed querying qBittorrent /api/v2/torrents/info: {e}"))
    })?;
    if !list_resp.status().is_success() {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "qBittorrent /api/v2/torrents/info returned HTTP {}",
            list_resp.status().as_u16()
        )));
    }
    let raw_bytes = list_resp.bytes().map_err(|e| {
        ReaderCoreError::InvalidRequest(format!("failed reading qBittorrent /api/v2/torrents/info body: {e}"))
    })?;
    let raw_list: Vec<serde_json::Value> = serde_json::from_slice(&raw_bytes).map_err(|e| {
        ReaderCoreError::InvalidRequest(format!("invalid JSON from qBittorrent /api/v2/torrents/info: {e}"))
    })?;

    let tag_lower = tag.to_ascii_lowercase();
    let mut existing_hashes = HashSet::new();
    let mut managed_torrents = Vec::new();
    let mut seeding_count = 0usize;
    let mut downloading_count = 0usize;
    let mut managed_size_bytes: u64 = 0;
    let mut total_uploaded_bytes: u64 = 0;
    let mut total_downloaded_bytes: u64 = 0;
    let mut upload_rate_bps: u64 = 0;
    let mut download_rate_bps: u64 = 0;

    for item in &raw_list {
        let primary_hash = item
            .get("infohash_v2")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| item.get("hash").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let v1_hash = item
            .get("infohash_v1")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let legacy_hash = item
            .get("hash")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        if !primary_hash.is_empty() {
            existing_hashes.insert(primary_hash.clone());
        }
        if let Some(ref h) = v1_hash {
            existing_hashes.insert(h.clone());
        }
        if let Some(ref h) = legacy_hash {
            existing_hashes.insert(h.clone());
        }

        let tags_str = item.get("tags").and_then(|v| v.as_str()).unwrap_or("");
        let tagged = tags_str
            .split(',')
            .any(|t| t.trim().eq_ignore_ascii_case(&tag_lower));
        if !tagged {
            continue;
        }

        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(&primary_hash)
            .to_owned();
        let state = item
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_owned();
        let progress = item
            .get("progress")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let is_seeding = progress >= 0.9999
            || matches!(
                state.as_str(),
                "uploading" | "stalledUP" | "queuedUP" | "forcedUP" | "checkingUP"
            );
        let size_bytes = item
            .get("size")
            .or_else(|| item.get("total_size"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let uploaded_bytes = item
            .get("uploaded")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let downloaded_bytes = item
            .get("downloaded")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let ratio = item
            .get("ratio")
            .and_then(|v| v.as_f64())
            .filter(|r| r.is_finite() && *r >= 0.0)
            .unwrap_or_else(|| compute_ratio(uploaded_bytes, downloaded_bytes, size_bytes, is_seeding));
        let upspeed = item.get("upspeed").and_then(|v| v.as_u64()).unwrap_or(0);
        let dlspeed = item.get("dlspeed").and_then(|v| v.as_u64()).unwrap_or(0);

        if is_seeding {
            seeding_count += 1;
        } else {
            downloading_count += 1;
        }
        managed_size_bytes = managed_size_bytes.saturating_add(size_bytes);
        total_uploaded_bytes = total_uploaded_bytes.saturating_add(uploaded_bytes);
        total_downloaded_bytes = total_downloaded_bytes.saturating_add(downloaded_bytes);
        upload_rate_bps = upload_rate_bps.saturating_add(upspeed);
        download_rate_bps = download_rate_bps.saturating_add(dlspeed);

        managed_torrents.push(SeedboxTorrentItem {
            infohash: primary_hash,
            secondary_infohash: v1_hash,
            name,
            state,
            is_seeding,
            progress_pct: progress * 100.0,
            size_bytes,
            uploaded_bytes,
            downloaded_bytes,
            ratio,
            upload_rate_bps: upspeed,
            download_rate_bps: dlspeed,
            tagged_raivo: true,
        });
    }

    managed_torrents.sort_by(|a, b| {
        b.upload_rate_bps
            .cmp(&a.upload_rate_bps)
            .then_with(|| b.uploaded_bytes.cmp(&a.uploaded_bytes))
            .then_with(|| a.name.cmp(&b.name))
    });

    let overall_ratio = compute_ratio(
        total_uploaded_bytes,
        total_downloaded_bytes,
        managed_size_bytes,
        seeding_count > 0,
    );

    Ok((
        SeedboxStatusSnapshot {
            connected: true,
            client: SeedboxClientKind::Qbittorrent,
            client_version: if client_version.is_empty() {
                "qBittorrent".to_owned()
            } else {
                client_version
            },
            url: base_url.to_owned(),
            tag: tag.to_owned(),
            total_seedbox_torrents: raw_list.len(),
            managed_count: managed_torrents.len(),
            seeding_count,
            downloading_count,
            managed_size_bytes,
            total_uploaded_bytes,
            total_downloaded_bytes,
            overall_ratio,
            upload_rate_bps,
            download_rate_bps,
            managed_torrents,
        },
        existing_hashes,
    ))
}

fn qbittorrent_add_one(
    client: &Client,
    base_url: &str,
    cookie: &Option<String>,
    cfg: &SeedboxConfig,
    tag: &str,
    cand: &SeedboxCandidate,
    torrent_bytes: Option<&[u8]>,
) -> Result<(), ReaderCoreError> {
    let boundary = random_multipart_boundary();
    let mut body: Vec<u8> = Vec::new();

    let push_field = |buf: &mut Vec<u8>, name: &str, val: &str| {
        buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        buf.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    };

    if let Some(raw_torrent) = torrent_bytes {
        let filename = sanitize_torrent_filename(&cand.name, &cand.infohash);
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"torrents\"; filename=\"{filename}\"\r\n\
                 Content-Type: application/x-bittorrent\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(raw_torrent);
        body.extend_from_slice(b"\r\n");
    } else {
        push_field(&mut body, "urls", &cand.magnet_uri);
    }

    push_field(&mut body, "tags", tag);
    if let Some(cat) = cfg.category.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        push_field(&mut body, "category", cat);
    }
    if let Some(sp) = cfg.save_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        push_field(&mut body, "savepath", sp);
    }
    if cfg.paused {
        push_field(&mut body, "paused", "true");
        push_field(&mut body, "stopped", "true");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let origin = origin_from_url(base_url);
    let mut req = client
        .post(format!("{base_url}/api/v2/torrents/add"))
        .header(
            CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .header(REFERER, format!("{base_url}/"))
        .header(ORIGIN, &origin)
        .body(body);
    if let Some(c) = cookie {
        req = req.header(COOKIE, c);
    }
    let resp = req
        .send()
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("qBittorrent add failed: {e}")))?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() || text.trim().eq_ignore_ascii_case("fails.") {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "qBittorrent rejected torrent (HTTP {}): {}",
            status.as_u16(),
            text.trim()
        )));
    }
    Ok(())
}

// --- Transmission RPC helpers ---

fn normalize_transmission_rpc_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.to_ascii_lowercase().ends_with("/rpc") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/transmission/rpc")
    }
}

fn transmission_auth_header(cfg: &SeedboxConfig) -> Option<String> {
    let user = cfg.username.as_deref().unwrap_or("").trim();
    let pass = cfg.password.as_deref().unwrap_or("");
    if user.is_empty() && pass.is_empty() {
        return None;
    }
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
    Some(format!("Basic {token}"))
}

fn transmission_rpc_call(
    client: &Client,
    rpc_url: &str,
    cfg: &SeedboxConfig,
    session_id: &mut String,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, ReaderCoreError> {
    let auth = transmission_auth_header(cfg);
    let body_bytes = serde_json::to_vec(payload)?;

    for attempt in 0..2 {
        let mut req = client
            .post(rpc_url)
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes.clone());
        if let Some(ref a) = auth {
            req = req.header(AUTHORIZATION, a);
        }
        if !session_id.is_empty() {
            req = req.header("X-Transmission-Session-Id", session_id.as_str());
        }

        let resp = req.send().map_err(|e| {
            ReaderCoreError::InvalidRequest(format!(
                "could not reach Transmission RPC at {rpc_url}: {e}"
            ))
        })?;
        let status = resp.status().as_u16();
        if status == 409 && attempt == 0 {
            if let Some(sid) = resp
                .headers()
                .get("x-transmission-session-id")
                .and_then(|v| v.to_str().ok())
            {
                *session_id = sid.trim().to_owned();
                continue;
            }
            return Err(ReaderCoreError::InvalidRequest(
                "Transmission RPC returned 409 without X-Transmission-Session-Id header.".into(),
            ));
        }
        if status == 401 || status == 403 {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "Transmission RPC authentication failed (HTTP {status}): check username and password."
            )));
        }
        if !(200..300).contains(&status) {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "Transmission RPC returned HTTP {status}"
            )));
        }
        let resp_bytes = resp.bytes().map_err(|e| {
            ReaderCoreError::InvalidRequest(format!("failed reading Transmission RPC response: {e}"))
        })?;
        let json: serde_json::Value = serde_json::from_slice(&resp_bytes).map_err(|e| {
            ReaderCoreError::InvalidRequest(format!("invalid JSON from Transmission RPC: {e}"))
        })?;
        let result_str = json.get("result").and_then(|v| v.as_str()).unwrap_or("");
        if result_str != "success" {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "Transmission RPC error: {result_str}"
            )));
        }
        return Ok(json);
    }

    Err(ReaderCoreError::InvalidRequest(
        "Transmission RPC session-id handshake failed after retry.".into(),
    ))
}

fn transmission_fetch_status(
    client: &Client,
    base_url: &str,
    cfg: &SeedboxConfig,
    tag: &str,
) -> Result<(SeedboxStatusSnapshot, HashSet<String>), ReaderCoreError> {
    let rpc_url = normalize_transmission_rpc_url(base_url);
    let mut session_id = String::new();
    transmission_fetch_status_with_session(client, &rpc_url, cfg, tag, &mut session_id)
}

fn transmission_fetch_status_with_session(
    client: &Client,
    rpc_url: &str,
    cfg: &SeedboxConfig,
    tag: &str,
    session_id: &mut String,
) -> Result<(SeedboxStatusSnapshot, HashSet<String>), ReaderCoreError> {
    let sess = transmission_rpc_call(
        client,
        rpc_url,
        cfg,
        session_id,
        &serde_json::json!({ "method": "session-get" }),
    )?;
    let client_version = sess
        .pointer("/arguments/version")
        .and_then(|v| v.as_str())
        .unwrap_or("Transmission")
        .to_owned();

    let list_res = transmission_rpc_call(
        client,
        rpc_url,
        cfg,
        session_id,
        &serde_json::json!({
            "method": "torrent-get",
            "arguments": {
                "fields": [
                    "hashString",
                    "name",
                    "status",
                    "totalSize",
                    "uploadedEver",
                    "downloadedEver",
                    "uploadRatio",
                    "rateUpload",
                    "rateDownload",
                    "labels",
                    "percentDone"
                ]
            }
        }),
    )?;

    let raw_list = list_res
        .pointer("/arguments/torrents")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let tag_lower = tag.to_ascii_lowercase();
    let mut existing_hashes = HashSet::new();
    let mut managed_torrents = Vec::new();
    let mut seeding_count = 0usize;
    let mut downloading_count = 0usize;
    let mut managed_size_bytes: u64 = 0;
    let mut total_uploaded_bytes: u64 = 0;
    let mut total_downloaded_bytes: u64 = 0;
    let mut upload_rate_bps: u64 = 0;
    let mut download_rate_bps: u64 = 0;

    for item in &raw_list {
        let hash = item
            .get("hashString")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !hash.is_empty() {
            existing_hashes.insert(hash.clone());
        }

        let tagged = item
            .get("labels")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .any(|l| l.trim().eq_ignore_ascii_case(&tag_lower))
            });
        if !tagged {
            continue;
        }

        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(&hash)
            .to_owned();
        let status_code = item.get("status").and_then(|v| v.as_u64()).unwrap_or(0);
        let state = match status_code {
            0 => "stopped",
            1 => "check_wait",
            2 => "checking",
            3 => "download_wait",
            4 => "downloading",
            5 => "seed_wait",
            6 => "seeding",
            _ => "unknown",
        }
        .to_owned();
        let progress = item
            .get("percentDone")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let is_seeding = status_code == 6 || progress >= 0.9999;
        let size_bytes = item.get("totalSize").and_then(|v| v.as_u64()).unwrap_or(0);
        let uploaded_bytes = item.get("uploadedEver").and_then(|v| v.as_u64()).unwrap_or(0);
        let downloaded_bytes = item
            .get("downloadedEver")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let ratio = item
            .get("uploadRatio")
            .and_then(|v| v.as_f64())
            .filter(|r| r.is_finite() && *r >= 0.0)
            .unwrap_or_else(|| compute_ratio(uploaded_bytes, downloaded_bytes, size_bytes, is_seeding));
        let upspeed = item.get("rateUpload").and_then(|v| v.as_u64()).unwrap_or(0);
        let dlspeed = item.get("rateDownload").and_then(|v| v.as_u64()).unwrap_or(0);

        if is_seeding {
            seeding_count += 1;
        } else {
            downloading_count += 1;
        }
        managed_size_bytes = managed_size_bytes.saturating_add(size_bytes);
        total_uploaded_bytes = total_uploaded_bytes.saturating_add(uploaded_bytes);
        total_downloaded_bytes = total_downloaded_bytes.saturating_add(downloaded_bytes);
        upload_rate_bps = upload_rate_bps.saturating_add(upspeed);
        download_rate_bps = download_rate_bps.saturating_add(dlspeed);

        managed_torrents.push(SeedboxTorrentItem {
            infohash: hash,
            secondary_infohash: None,
            name,
            state,
            is_seeding,
            progress_pct: progress * 100.0,
            size_bytes,
            uploaded_bytes,
            downloaded_bytes,
            ratio,
            upload_rate_bps: upspeed,
            download_rate_bps: dlspeed,
            tagged_raivo: true,
        });
    }

    managed_torrents.sort_by(|a, b| {
        b.upload_rate_bps
            .cmp(&a.upload_rate_bps)
            .then_with(|| b.uploaded_bytes.cmp(&a.uploaded_bytes))
            .then_with(|| a.name.cmp(&b.name))
    });

    let overall_ratio = compute_ratio(
        total_uploaded_bytes,
        total_downloaded_bytes,
        managed_size_bytes,
        seeding_count > 0,
    );

    Ok((
        SeedboxStatusSnapshot {
            connected: true,
            client: SeedboxClientKind::Transmission,
            client_version,
            url: rpc_url.to_owned(),
            tag: tag.to_owned(),
            total_seedbox_torrents: raw_list.len(),
            managed_count: managed_torrents.len(),
            seeding_count,
            downloading_count,
            managed_size_bytes,
            total_uploaded_bytes,
            total_downloaded_bytes,
            overall_ratio,
            upload_rate_bps,
            download_rate_bps,
            managed_torrents,
        },
        existing_hashes,
    ))
}

enum TransmissionAddOutcome {
    Added,
    Duplicate,
}

fn transmission_add_one(
    client: &Client,
    rpc_url: &str,
    cfg: &SeedboxConfig,
    tag: &str,
    cand: &SeedboxCandidate,
    torrent_bytes: Option<&[u8]>,
    session_id: &mut String,
) -> Result<TransmissionAddOutcome, ReaderCoreError> {
    let mut args = serde_json::Map::new();
    if let Some(raw) = torrent_bytes {
        args.insert(
            "metainfo".to_owned(),
            serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(raw)),
        );
    } else {
        args.insert(
            "filename".to_owned(),
            serde_json::Value::String(cand.magnet_uri.clone()),
        );
    }
    if let Some(dir) = cfg.save_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        args.insert(
            "download-dir".to_owned(),
            serde_json::Value::String(dir.to_owned()),
        );
    }
    args.insert("paused".to_owned(), serde_json::Value::Bool(cfg.paused));
    args.insert(
        "labels".to_owned(),
        serde_json::Value::Array(vec![serde_json::Value::String(tag.to_owned())]),
    );

    let res = transmission_rpc_call(
        client,
        rpc_url,
        cfg,
        session_id,
        &serde_json::json!({
            "method": "torrent-add",
            "arguments": args,
        }),
    )?;

    if res.pointer("/arguments/torrent-duplicate").is_some() {
        return Ok(TransmissionAddOutcome::Duplicate);
    }

    // Transmission 3.x ignores `labels` during `torrent-add`; explicitly apply via `torrent-set`.
    if let Some(added_id) = res.pointer("/arguments/torrent-added/id").and_then(|v| v.as_i64()) {
        if let Err(err) = transmission_rpc_call(
            client,
            rpc_url,
            cfg,
            session_id,
            &serde_json::json!({
                "method": "torrent-set",
                "arguments": {
                    "ids": [added_id],
                    "labels": [tag],
                }
            }),
        ) {
            warn!(id = added_id, %err, "Transmission torrent-set labels warning");
        }
    }

    Ok(TransmissionAddOutcome::Added)
}

fn compute_ratio(uploaded: u64, downloaded: u64, size: u64, is_seeding: bool) -> f64 {
    let denom = if downloaded > 0 {
        downloaded
    } else if is_seeding && size > 0 {
        size
    } else {
        0
    };
    if denom > 0 {
        uploaded as f64 / denom as f64
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use tempfile::tempdir;

    fn make_cand(
        name: &str,
        ih: &str,
        size: u64,
        seeders: Option<u32>,
        has_torrent: bool,
    ) -> SeedboxCandidate {
        SeedboxCandidate {
            name: name.to_owned(),
            infohash: ih.to_owned(),
            secondary_infohash: None,
            magnet_uri: build_magnet_uri(ih, name, &[], &[]),
            size_bytes: size,
            estimated_seeders: seeders,
            tier: "community_swarm".to_owned(),
            source: "test-tracker".to_owned(),
            has_torrent_file: has_torrent,
            already_on_seedbox: false,
            torrent_path: None,
            torrent_url: None,
        }
    }

    #[test]
    fn rarest_first_planner_deduplicates_existing_and_enforces_disk_budget() {
        let mut existing = HashSet::new();
        existing.insert("1".repeat(40));

        let candidates = vec![
            make_cand("already-seeding", &"1".repeat(40), 100, Some(1), true),
            make_cand("popular-skip", &"2".repeat(40), 100, Some(50), false),
            make_cand("rare-large-over-budget", &"3".repeat(40), 900, Some(1), false),
            make_cand("rarest-fits-1", &"4".repeat(40), 300, Some(1), true),
            make_cand("rare-fits-2", &"5".repeat(40), 250, Some(3), false),
            make_cand("rare-no-room", &"6".repeat(40), 400, Some(4), false),
        ];

        let plan = plan_seedbox_swarms(
            candidates,
            &existing,
            100, // already managed
            700, // total budget => 600 remaining
            Some(10),
            None,
            None,
            50,
            vec![],
        );

        assert_eq!(plan.already_on_seedbox_count, 1);
        assert_eq!(plan.remaining_budget_bytes, 600);
        assert_eq!(plan.selected.len(), 2);
        assert_eq!(plan.selected[0].name, "rarest-fits-1");
        assert_eq!(plan.selected[1].name, "rare-fits-2");
        assert_eq!(plan.selected_bytes, 550);
        assert_eq!(plan.with_torrent_file_count, 1);
        assert_eq!(plan.magnet_only_count, 1);
        assert_eq!(plan.skipped_over_budget_count, 2);
    }

    #[test]
    fn seedbox_pack_zip_bundles_torrents_magnets_manifest_and_readme() {
        let ih1 = "a".repeat(64);
        let ih2 = "b".repeat(40);
        let plan = plan_seedbox_swarms(
            vec![
                make_cand("Starter Search Shard", &ih1, 1024, Some(2), true),
                make_cand("Endangered Archive", &ih2, 2048, Some(1), false),
            ],
            &HashSet::new(),
            0,
            10_000,
            Some(10),
            None,
            None,
            50,
            vec![],
        );

        let mut torrents = HashMap::new();
        torrents.insert(ih1.clone(), b"d4:infod4:name4:testee".to_vec());

        let (zip_bytes, t_count, m_count) = build_seedbox_pack_zip(&plan, "raivo-archive", &torrents);
        assert_eq!(t_count, 1);
        assert_eq!(m_count, 2);
        assert!(zip_bytes.starts_with(b"PK\x03\x04"));
        let raw_text = String::from_utf8_lossy(&zip_bytes);
        assert!(raw_text.contains("torrents/002_Starter_Search_Shard.torrent"));
        assert!(raw_text.contains("magnets.txt"));
        assert!(raw_text.contains("seedbox_manifest.json"));
        assert!(raw_text.contains("README_SEEDBOX.txt"));
        assert!(raw_text.contains(&format!("urn:btmh:1220{ih1}")));
        assert!(raw_text.contains(&format!("urn:btih:{ih2}")));
    }

    #[test]
    fn qbittorrent_webui_v2_login_status_and_multipart_push_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let added_requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let added_bg = Arc::clone(&added_requests);

        thread::spawn(move || {
            let mut handled = 0;
            while handled < 6 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                handled += 1;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none() {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    header_end = Some(pos + 4);
                                    let head = String::from_utf8_lossy(&buf[..pos]);
                                    for line in head.lines() {
                                        if let Some((k, v)) = line.split_once(':') {
                                            if k.trim().eq_ignore_ascii_case("content-length") {
                                                content_len = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(he) = header_end {
                                if buf.len() >= he + content_len {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }

                let req_str = String::from_utf8_lossy(&buf).to_string();
                let first = req_str.lines().next().unwrap_or("");
                let (status, extra_hdr, body) = if first.starts_with("POST /api/v2/auth/login") {
                    assert!(req_str.contains("username=alice&password=secret"));
                    assert!(req_str.to_ascii_lowercase().contains("referer:"));
                    ("200 OK", "Set-Cookie: SID=test-sid-123; Path=/\r\n", "Ok.".to_owned())
                } else if first.starts_with("GET /api/v2/app/version") {
                    assert!(req_str.contains("SID=test-sid-123"));
                    ("200 OK", "", "v4.6.7".to_owned())
                } else if first.starts_with("GET /api/v2/torrents/info") {
                    let existing_hash = "9".repeat(40);
                    let json = serde_json::json!([
                        {
                            "hash": existing_hash,
                            "name": "Existing Raivo Shard",
                            "state": "uploading",
                            "progress": 1.0,
                            "size": 1000,
                            "uploaded": 2500,
                            "downloaded": 1000,
                            "ratio": 2.5,
                            "upspeed": 50000,
                            "dlspeed": 0,
                            "tags": "raivo-archive, books"
                        }
                    ]);
                    ("200 OK", "Content-Type: application/json\r\n", json.to_string())
                } else if first.starts_with("POST /api/v2/torrents/add") {
                    assert!(req_str.contains("SID=test-sid-123"));
                    assert!(req_str.contains("name=\"tags\"\r\n\r\nraivo-archive"));
                    added_bg.lock().unwrap().push(req_str);
                    ("200 OK", "", "Ok.".to_owned())
                } else {
                    ("404 Not Found", "", "not found".to_owned())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let cfg = SeedboxConfig {
            client: SeedboxClientKind::Qbittorrent,
            url: format!("http://{addr}"),
            username: Some("alice".into()),
            password: Some("secret".into()),
            tag: "raivo-archive".into(),
            ..Default::default()
        };

        let ih_new = "c".repeat(64);
        let plan = plan_seedbox_swarms(
            vec![make_cand("New Rare Pack", &ih_new, 2048, Some(2), true)],
            &HashSet::new(),
            0,
            10_000,
            Some(10),
            None,
            None,
            50,
            vec![],
        );
        let mut torrents = HashMap::new();
        torrents.insert(ih_new, b"d4:infod4:name3:abcee".to_vec());

        let report = push_candidates_to_seedbox(
            &cfg,
            &plan,
            &torrents,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(report.pushed_count, 1);
        assert_eq!(report.pushed_torrent_files, 1);
        assert_eq!(report.failed_count, 0);
        let st = report.status.unwrap();
        assert!(st.connected);
        assert_eq!(st.client_version, "v4.6.7");
        assert_eq!(st.managed_count, 1);
        assert!((st.overall_ratio - 2.5).abs() < 0.01);
        assert_eq!(added_requests.lock().unwrap().len(), 1);
        assert!(added_requests.lock().unwrap()[0].contains("filename=\"New_Rare_Pack.torrent\""));
    }

    #[test]
    fn transmission_rpc_409_handshake_basic_auth_and_label_push_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_label_set = Arc::new(Mutex::new(false));
        let saw_label_bg = Arc::clone(&saw_label_set);

        thread::spawn(move || {
            let mut handled = 0;
            while handled < 8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                handled += 1;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none() {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    header_end = Some(pos + 4);
                                    let head = String::from_utf8_lossy(&buf[..pos]);
                                    for line in head.lines() {
                                        if let Some((k, v)) = line.split_once(':') {
                                            if k.trim().eq_ignore_ascii_case("content-length") {
                                                content_len = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(he) = header_end {
                                if buf.len() >= he + content_len {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                let req_str = String::from_utf8_lossy(&buf).to_string();
                let (head, body_raw) = req_str.split_once("\r\n\r\n").unwrap_or((&req_str, ""));
                assert!(head.to_ascii_lowercase().contains("authorization: basic "));

                if !head.contains("X-Transmission-Session-Id: tr-sid-999")
                    && !head.contains("x-transmission-session-id: tr-sid-999")
                {
                    let resp = "HTTP/1.1 409 Conflict\r\nX-Transmission-Session-Id: tr-sid-999\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    continue;
                }

                let rpc: serde_json::Value = serde_json::from_str(body_raw).unwrap();
                let method = rpc["method"].as_str().unwrap_or("");
                let resp_json = match method {
                    "session-get" => serde_json::json!({
                        "result": "success",
                        "arguments": { "version": "4.0.5 (a6fe2a64aa)" }
                    }),
                    "torrent-get" => serde_json::json!({
                        "result": "success",
                        "arguments": {
                            "torrents": [{
                                "hashString": "8".repeat(40),
                                "name": "Existing Transmission Book",
                                "status": 6,
                                "totalSize": 2000,
                                "uploadedEver": 4000,
                                "downloadedEver": 2000,
                                "uploadRatio": 2.0,
                                "rateUpload": 12000,
                                "rateDownload": 0,
                                "labels": ["raivo-archive"],
                                "percentDone": 1.0
                            }]
                        }
                    }),
                    "torrent-add" => serde_json::json!({
                        "result": "success",
                        "arguments": { "torrent-added": { "id": 42 } }
                    }),
                    "torrent-set" => {
                        if rpc.pointer("/arguments/labels/0").and_then(|v| v.as_str())
                            == Some("raivo-archive")
                        {
                            *saw_label_bg.lock().unwrap() = true;
                        }
                        serde_json::json!({ "result": "success", "arguments": {} })
                    }
                    _ => serde_json::json!({ "result": "unknown method" }),
                };
                let body = resp_json.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let cfg = SeedboxConfig {
            client: SeedboxClientKind::Transmission,
            url: format!("http://{addr}"),
            username: Some("admin".into()),
            password: Some("pass123".into()),
            tag: "raivo-archive".into(),
            ..Default::default()
        };

        let ih_new = "d".repeat(40);
        let plan = plan_seedbox_swarms(
            vec![make_cand("Rare Magnet Swarm", &ih_new, 5000, Some(1), false)],
            &HashSet::new(),
            0,
            20_000,
            Some(10),
            None,
            None,
            50,
            vec![],
        );

        let report = push_candidates_to_seedbox(
            &cfg,
            &plan,
            &HashMap::new(),
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(report.pushed_count, 1);
        assert_eq!(report.pushed_magnets, 1);
        assert!(*saw_label_set.lock().unwrap());
        let st = report.status.unwrap();
        assert_eq!(st.client_version, "4.0.5 (a6fe2a64aa)");
        assert_eq!(st.managed_count, 1);
        assert!((st.overall_ratio - 2.0).abs() < 0.01);

        // Verify password is never leaked in SeedboxConfigView and persists cleanly.
        let tmp = tempdir().unwrap();
        let cfg_path = tmp.path().join("seedbox_config.json");
        cfg.save_atomic(&cfg_path).unwrap();
        let loaded = SeedboxConfig::load_or_default(&cfg_path).unwrap();
        let view = loaded.to_view();
        assert!(view.configured);
        assert!(view.has_password);
        let view_json = serde_json::to_string(&view).unwrap();
        assert!(!view_json.contains("pass123"));
    }
}
