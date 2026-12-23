//! External BitTorrent client backends for `library-pin`:
//!
//! - [`WatchDirDriver`] (`--watch-dir <dir>`): drops atomic `.torrent` / `.magnet` files into an
//!   existing seedbox client's watch directory (rTorrent, Flood, Deluge, Transmission, qBittorrent)
//!   without spawning a duplicate `libtorrent` instance.
//! - [`QbittorrentDriver`] (`--qbittorrent-url <url>`): drives an existing qBittorrent WebUI API v2
//!   instance directly over HTTP(S), tags managed swarms (`raivo-archive` by default), deduplicates
//!   against hashes already seeding on the box, streams live upload/ratio/progress telemetry to the
//!   built-in `:8787` status dashboard, and removes surplus tagged swarms on eviction.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, COOKIE, LOCATION, ORIGIN, REFERER};
use serde::Deserialize;
use tracing::{info, warn};

use crate::balancer::SwarmCandidate;
use crate::bep33::{SwarmScrapeEstimate, SwarmScraper};
use crate::daemon::PinnedShardRecord;
use crate::error::PinDaemonError;
use crate::http_auth::{
    concise_error_snippet, extract_clean_origin, looks_like_html, same_host_https_upgrade_base,
    split_url_credentials, HttpProxyAuthSession, ProxyChallengeOutcome,
};

pub const DEFAULT_QBIT_TAG: &str = "raivo-archive";
const QBIT_STATUS_CACHE_TTL: Duration = Duration::from_secs(2);
const MAX_EXTERNAL_TEXT_BYTES: usize = 256 * 1024;
const MAX_EXTERNAL_JSON_BYTES: usize = 32 * 1024 * 1024;

fn read_response_bytes_capped(
    resp: reqwest::blocking::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, PinDaemonError> {
    let mut buf = Vec::new();
    resp.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| {
            PinDaemonError::ExternalBackend(format!("failed reading qBittorrent response: {e}"))
        })?;
    if buf.len() > max_bytes {
        return Err(PinDaemonError::ExternalBackend(format!(
            "qBittorrent response exceeded {max_bytes}-byte safety cap"
        )));
    }
    Ok(buf)
}

fn read_response_text_capped(
    resp: reqwest::blocking::Response,
    max_bytes: usize,
) -> Result<String, PinDaemonError> {
    let bytes = read_response_bytes_capped(resp, max_bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Selects how `PinDaemon` executes torrent seeding & disk-budget enforcement.
#[derive(Debug, Clone, Default)]
pub enum PinBackendConfig {
    /// Default standalone mode: embedded privacy-hardened `libtorrent-rasterbar` session.
    #[default]
    EmbeddedLibtorrent,
    /// Hand off `.torrent` / `.magnet` files to an existing client's watched directory.
    WatchDir { watch_dir: PathBuf },
    /// Drive an existing qBittorrent instance directly over its WebUI API v2.
    Qbittorrent(QbittorrentBackendConfig),
}

/// Configuration for [`PinBackendConfig::Qbittorrent`].
#[derive(Debug, Clone)]
pub struct QbittorrentBackendConfig {
    pub url: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub tag: String,
    pub category: Option<String>,
    pub save_path: Option<String>,
    pub paused: bool,
    pub delete_files_on_evict: bool,
    pub http_proxy: Option<String>,
    pub timeout: Duration,
}

impl QbittorrentBackendConfig {
    pub fn normalized_url(&self) -> String {
        self.url.trim().trim_end_matches('/').to_owned()
    }

    pub fn effective_tag(&self) -> &str {
        let t = self.tag.trim();
        if t.is_empty() {
            DEFAULT_QBIT_TAG
        } else {
            t
        }
    }
}

/// Live telemetry for one torrent returned by qBittorrent `/api/v2/torrents/info`.
#[derive(Debug, Clone)]
pub struct QbitLiveTorrent {
    pub hash: String,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub name: String,
    pub state: String,
    pub is_seeding: bool,
    pub is_paused: bool,
    pub progress_pct: f64,
    pub size_bytes: u64,
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub upload_rate_bps: i32,
    pub download_rate_bps: i32,
    pub num_peers: i32,
    pub num_seeds: i32,
    pub num_complete: i32,
    pub tagged_managed: bool,
}

impl QbitLiveTorrent {
    pub fn matches_infohash(&self, needle_lower: &str) -> bool {
        self.hash == needle_lower
            || self.infohash_v1.as_deref() == Some(needle_lower)
            || self.infohash_v2.as_deref() == Some(needle_lower)
            || (needle_lower.len() == 64 && self.hash.len() == 40 && needle_lower.starts_with(&self.hash))
    }

    pub fn all_hashes(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(3);
        if !self.hash.is_empty() {
            out.push(self.hash.clone());
        }
        if let Some(ref v1) = self.infohash_v1 {
            if !v1.is_empty() && !out.contains(v1) {
                out.push(v1.clone());
            }
        }
        if let Some(ref v2) = self.infohash_v2 {
            if !v2.is_empty() && !out.contains(v2) {
                out.push(v2.clone());
            }
        }
        out
    }
}

/// Lightweight [`SwarmScraper`] for external backends (`--watch-dir` / `--qbittorrent-url`)
/// that do not start a duplicate embedded `libtorrent` DHT session.
///
/// Uses tracker-reported seeder counts (`SwarmCandidate::tracker_seeders`) and any live seed
/// counts already reported by qBittorrent so the rarity balancer still rescues the rarest swarms
/// first without running a second BitTorrent engine.
pub struct ExternalHintScraper {
    hints: HashMap<String, f64>,
}

impl ExternalHintScraper {
    pub fn from_candidates_and_hints(
        candidates: &[SwarmCandidate],
        extra_seed_hints: &HashMap<String, f64>,
    ) -> Self {
        let mut hints = extra_seed_hints.clone();
        for cand in candidates {
            let key = cand.infohash.to_ascii_lowercase();
            if let Some(seeds) = cand.tracker_seeders {
                hints
                    .entry(key)
                    .and_modify(|cur| *cur = cur.min(f64::from(seeds)))
                    .or_insert_with(|| f64::from(seeds));
            }
        }
        Self { hints }
    }
}

impl SwarmScraper for ExternalHintScraper {
    fn scrape(&self, infohash_hex: &str) -> Result<SwarmScrapeEstimate, PinDaemonError> {
        let key = infohash_hex.trim().to_ascii_lowercase();
        let estimated_seeds = self.hints.get(&key).copied().unwrap_or(0.0);
        Ok(SwarmScrapeEstimate {
            infohash: key,
            estimated_seeds,
            estimated_peers: 0.0,
            compact_peers_count: 0,
            nodes_queried: 0,
            nodes_responded: 0,
            used_bep33_bloom: false,
        })
    }
}

/// Watch-directory backend writing atomic `.torrent` / `.magnet` drop files for an existing client.
pub struct WatchDirDriver {
    watch_dir: PathBuf,
}

impl WatchDirDriver {
    pub fn new(watch_dir: PathBuf) -> Result<Self, PinDaemonError> {
        if watch_dir.as_os_str().is_empty() {
            return Err(PinDaemonError::InvalidConfig(
                "--watch-dir path cannot be empty".into(),
            ));
        }
        fs::create_dir_all(&watch_dir).map_err(|e| {
            PinDaemonError::ExternalBackend(format!(
                "cannot create/access watch directory '{}': {e}",
                watch_dir.display()
            ))
        })?;
        let driver = Self { watch_dir };
        driver.verify_writable()?;
        Ok(driver)
    }

    pub fn watch_dir(&self) -> &Path {
        &self.watch_dir
    }

    pub fn verify_writable(&self) -> Result<(), PinDaemonError> {
        if !self.watch_dir.is_dir() {
            return Err(PinDaemonError::ExternalBackend(format!(
                "watch directory '{}' does not exist or is not a directory",
                self.watch_dir.display()
            )));
        }
        let probe = self.watch_dir.join(".raivo_watch_probe.tmp");
        fs::write(&probe, b"ok").map_err(|e| {
            PinDaemonError::ExternalBackend(format!(
                "watch directory '{}' is not writable: {e}",
                self.watch_dir.display()
            ))
        })?;
        let _ = fs::remove_file(&probe);
        Ok(())
    }

    /// Drops a `.torrent` file (if available) or `.magnet` file atomically into `watch_dir`.
    pub fn drop_candidate(&self, cand: &SwarmCandidate) -> Result<PathBuf, PinDaemonError> {
        self.verify_writable()?;
        let stem = build_watch_file_stem(&cand.shard_id, &cand.infohash);

        if let Some(ref tp) = cand.torrent_path {
            if tp.is_file() {
                let bytes = fs::read(tp)?;
                let dest = self.watch_dir.join(format!("{stem}.torrent"));
                atomic_write_file(&dest, &bytes)?;
                info!(
                    shard_id = %cand.shard_id,
                    path = %dest.display(),
                    "dropped .torrent into watch directory"
                );
                return Ok(dest);
            }
        }

        let magnet = effective_magnet_uri(cand);
        let dest = self.watch_dir.join(format!("{stem}.magnet"));
        atomic_write_file(&dest, format!("{magnet}\n").as_bytes())?;
        info!(
            shard_id = %cand.shard_id,
            path = %dest.display(),
            "dropped .magnet into watch directory"
        );
        Ok(dest)
    }

    /// Removes a previously dropped file from `watch_dir` if still present (clients often
    /// consume watch-folder `.torrent` files upon ingest, so missing files are treated as OK).
    pub fn remove_dropped(&self, rec: &PinnedShardRecord) {
        if let Some(ref p) = rec.watch_file_path {
            remove_watch_file_if_contained(&self.watch_dir, p);
        }
        let stem = build_watch_file_stem(&rec.shard_id, &rec.infohash);
        for ext in ["torrent", "magnet"] {
            let fallback = self.watch_dir.join(format!("{stem}.{ext}"));
            remove_watch_file_if_contained(&self.watch_dir, &fallback);
        }
    }

    /// Keeps `<watch_dir>/raivo_magnets.txt` synchronized with all active magnet-only pins.
    pub fn sync_magnets_manifest(&self, records: &[PinnedShardRecord]) -> Result<(), PinDaemonError> {
        let mut lines = Vec::new();
        for rec in records {
            let is_torrent_drop = rec
                .watch_file_path
                .as_ref()
                .and_then(|p| p.extension())
                .and_then(|s| s.to_str())
                == Some("torrent");
            if !is_torrent_drop {
                let magnet = rec
                    .magnet_uri
                    .clone()
                    .unwrap_or_else(|| synthesize_magnet(&rec.infohash, &rec.shard_id));
                lines.push(magnet);
            }
        }
        let manifest_path = self.watch_dir.join("raivo_magnets.txt");
        if lines.is_empty() {
            if manifest_path.is_file() {
                let _ = fs::remove_file(&manifest_path);
            }
        } else {
            let content = format!("{}\n", lines.join("\n"));
            atomic_write_file(&manifest_path, content.as_bytes())?;
        }
        Ok(())
    }
}

/// Direct qBittorrent WebUI API v2 backend for `library-pin --qbittorrent-url`.
pub struct QbittorrentDriver {
    cfg: QbittorrentBackendConfig,
    base_url: String,
    login_username: String,
    login_password: String,
    proxy_auth: HttpProxyAuthSession,
    send_origin_headers: bool,
    client: Client,
    cookie_header: Option<String>,
    client_version: String,
    last_list_at: Option<Instant>,
    cached_torrents: Vec<QbitLiveTorrent>,
}

#[derive(Debug, Deserialize)]
struct QbitTorrentInfoRaw {
    #[serde(default)]
    hash: String,
    #[serde(default)]
    infohash_v1: String,
    #[serde(default)]
    infohash_v2: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    progress: f64,
    #[serde(default)]
    size: i64,
    #[serde(default)]
    total_size: i64,
    #[serde(default)]
    uploaded: i64,
    #[serde(default)]
    downloaded: i64,
    #[serde(default)]
    upspeed: i64,
    #[serde(default)]
    dlspeed: i64,
    #[serde(default)]
    num_seeds: i64,
    #[serde(default)]
    num_leechs: i64,
    #[serde(default)]
    num_complete: i64,
    #[serde(default)]
    tags: String,
}

fn format_qbit_proxy_error(outcome: ProxyChallengeOutcome) -> Option<PinDaemonError> {
    match outcome {
        ProxyChallengeOutcome::NoProxyChallenge | ProxyChallengeOutcome::RetryWithAuth(_) => None,
        ProxyChallengeOutcome::MissingCredentials(scheme) => Some(PinDaemonError::ExternalBackend(
            format!(
                "reverse proxy requires HTTP {scheme} authentication (HTTP 401): supply --qbittorrent-user and --qbittorrent-pass"
            ),
        )),
        ProxyChallengeOutcome::CredentialsRejected(scheme) => Some(PinDaemonError::ExternalBackend(
            format!(
                "reverse proxy rejected HTTP {scheme} credentials (HTTP 401): verify seedbox credentials (or embed https://proxyuser:proxypass@host in --qbittorrent-url if proxy auth differs from qBittorrent)"
            ),
        )),
        ProxyChallengeOutcome::UnsupportedScheme(scheme) => Some(PinDaemonError::ExternalBackend(
            format!(
                "reverse proxy requires unsupported HTTP authentication scheme '{scheme}' (HTTP 401)"
            ),
        )),
    }
}

impl QbittorrentDriver {
    pub fn connect(cfg: QbittorrentBackendConfig) -> Result<Self, PinDaemonError> {
        let raw_url = cfg.normalized_url();
        let raw_low = raw_url.to_ascii_lowercase();
        if (!raw_low.starts_with("http://") && !raw_low.starts_with("https://"))
            || raw_url.contains('\\')
            || reqwest::Url::parse(&raw_url).is_err()
        {
            return Err(PinDaemonError::InvalidConfig(format!(
                "invalid --qbittorrent-url '{raw_url}' (must be a valid http:// or https:// URL without backslashes)"
            )));
        }

        let split = split_url_credentials(&raw_url);
        let base_url = split.clean_url;
        let form_user = cfg.username.as_deref().unwrap_or("").trim();
        let form_pass = cfg.password.as_deref().unwrap_or("");
        let (proxy_auth, login_username, login_password) = match split.credentials {
            Some((pu, pp)) => {
                let lu = if form_user.is_empty() && form_pass.is_empty() {
                    pu.clone()
                } else {
                    form_user.to_owned()
                };
                let lp = if form_user.is_empty() && form_pass.is_empty() {
                    pp.clone()
                } else {
                    form_pass.to_owned()
                };
                (HttpProxyAuthSession::new(&pu, &pp, true), lu, lp)
            }
            None => (
                HttpProxyAuthSession::new(form_user, form_pass, false),
                form_user.to_owned(),
                form_pass.to_owned(),
            ),
        };

        let mut builder = Client::builder()
            .timeout(cfg.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("raivo-library-pin/", env!("CARGO_PKG_VERSION")));

        let target_is_onion = reqwest::Url::parse(&base_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .is_some_and(|h| {
                let norm = h
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .trim_end_matches('.')
                    .to_ascii_lowercase();
                norm == "onion" || norm.ends_with(".onion")
            });
        let clean_proxy = cfg
            .http_proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if is_loopback_http_url(&base_url) {
            builder = builder.no_proxy();
        } else if let Some(trimmed) = clean_proxy {
            let proxy_url = if let Some(rest) = trimmed
                .get(..9)
                .filter(|p| p.eq_ignore_ascii_case("socks5://"))
                .map(|_| &trimmed[9..])
            {
                format!("socks5h://{rest}")
            } else if trimmed.contains("://") {
                trimmed.to_owned()
            } else {
                format!("socks5h://{trimmed}")
            };
            if target_is_onion
                && !proxy_url
                    .get(..10)
                    .is_some_and(|p| p.eq_ignore_ascii_case("socks5h://"))
            {
                return Err(PinDaemonError::ExternalBackend(
                    "refusing to resolve .onion qBittorrent URL without a SOCKS5h proxy (DNS leak protection)".into(),
                ));
            }
            let p = reqwest::Proxy::all(&proxy_url).map_err(|e| {
                PinDaemonError::ExternalBackend(format!(
                    "invalid proxy '{}': {e}",
                    crate::http_auth::redact_url_credentials(&proxy_url)
                ))
            })?;
            builder = builder.proxy(p);
        } else if target_is_onion {
            return Err(PinDaemonError::ExternalBackend(
                "refusing to resolve .onion qBittorrent URL without a SOCKS5h proxy (DNS leak protection)".into(),
            ));
        }

        let client = builder.build().map_err(|e| {
            PinDaemonError::ExternalBackend(format!("failed to build HTTP client: {e}"))
        })?;

        let mut driver = Self {
            cfg,
            base_url,
            login_username,
            login_password,
            proxy_auth,
            send_origin_headers: false,
            client,
            cookie_header: None,
            client_version: String::new(),
            last_list_at: None,
            cached_torrents: Vec::new(),
        };
        driver.login_and_probe()?;
        Ok(driver)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn tag(&self) -> &str {
        self.cfg.effective_tag()
    }

    pub fn client_version(&self) -> &str {
        &self.client_version
    }

    fn request_headers(&mut self, method: &str, full_url: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if self.send_origin_headers {
            if let Ok(val) = HeaderValue::from_str(&format!("{}/", self.base_url)) {
                headers.insert(REFERER, val);
            }
            if let Some(origin) = extract_clean_origin(&self.base_url) {
                if let Ok(val) = HeaderValue::from_str(&origin) {
                    headers.insert(ORIGIN, val);
                }
            }
        }
        if let Some(auth) = self.proxy_auth.authorization_header(method, full_url) {
            if let Ok(val) = HeaderValue::from_str(&auth) {
                headers.insert(AUTHORIZATION, val);
            }
        }
        if let Some(ref cookie) = self.cookie_header {
            if let Ok(val) = HeaderValue::from_str(cookie) {
                headers.insert(COOKIE, val);
            }
        }
        headers
    }

    fn probe_version(&mut self) -> Result<String, PinDaemonError> {
        let mut upgraded_https = false;
        for _ in 0..4 {
            let ver_url = format!("{}/api/v2/app/version", self.base_url);
            let headers = self.request_headers("GET", &ver_url);
            let resp = self
                .client
                .get(&ver_url)
                .headers(headers)
                .send()
                .map_err(|e| {
                    PinDaemonError::ExternalBackend(format!(
                        "qBittorrent version probe failed at {}: {e}",
                        self.base_url
                    ))
                })?;
            let status = resp.status();
            let code = status.as_u16();
            if (300..400).contains(&code) {
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if !upgraded_https {
                    if let Some(next_base) =
                        same_host_https_upgrade_base(&self.base_url, "/api/v2/app/version", &loc)
                    {
                        self.base_url = next_base;
                        upgraded_https = true;
                        continue;
                    }
                }
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent version probe redirected (HTTP {code} -> {loc})"
                )));
            }
            if code == 401 {
                let outcome = self.proxy_auth.handle_401(resp.headers());
                if matches!(outcome, ProxyChallengeOutcome::RetryWithAuth(_)) {
                    continue;
                }
                if let Some(err) = format_qbit_proxy_error(outcome) {
                    return Err(err);
                }
            } else {
                self.proxy_auth.note_auth_succeeded();
            }
            let text = read_response_text_capped(resp, MAX_EXTERNAL_TEXT_BYTES).unwrap_or_default();
            if !status.is_success() {
                let detail = concise_error_snippet(&text)
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default();
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent version probe rejected (HTTP {code}){detail}"
                )));
            }
            if looks_like_html(&text) {
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent URL {} returned HTML instead of WebUI API (check subpath)",
                    self.base_url
                )));
            }
            return Ok(text.trim().to_owned());
        }
        Err(PinDaemonError::ExternalBackend(
            "qBittorrent version probe failed after auth retries".into(),
        ))
    }

    fn login(&mut self) -> Result<(), PinDaemonError> {
        if self.login_username.is_empty() && self.login_password.is_empty() {
            return Ok(());
        }

        let body = format!(
            "username={}&password={}",
            url_encode(&self.login_username),
            url_encode(&self.login_password)
        );
        let mut tried_origin_fallback = false;
        let mut upgraded_https = false;

        for _ in 0..6 {
            let login_url = format!("{}/api/v2/auth/login", self.base_url);
            let headers = self.request_headers("POST", &login_url);
            let resp = self
                .client
                .post(&login_url)
                .headers(headers)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(body.clone())
                .send()
                .map_err(|e| {
                    PinDaemonError::ExternalBackend(format!(
                        "could not reach qBittorrent WebUI at {}: {e}",
                        self.base_url
                    ))
                })?;

            let status = resp.status();
            let code = status.as_u16();
            if (300..400).contains(&code) {
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if !upgraded_https {
                    if let Some(next_base) =
                        same_host_https_upgrade_base(&self.base_url, "/api/v2/auth/login", &loc)
                    {
                        self.base_url = next_base;
                        upgraded_https = true;
                        continue;
                    }
                }
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent login redirected (HTTP {code} -> {loc})"
                )));
            }

            if code == 401 {
                let outcome = self.proxy_auth.handle_401(resp.headers());
                if matches!(outcome, ProxyChallengeOutcome::RetryWithAuth(_)) {
                    continue;
                }
                if let Some(err) = format_qbit_proxy_error(outcome) {
                    return Err(err);
                }

                let text = read_response_text_capped(resp, MAX_EXTERNAL_TEXT_BYTES).unwrap_or_default();
                let low = text.trim().to_ascii_lowercase();
                let looks_like_bad_creds = low.contains("fails")
                    || low.contains("invalid")
                    || low.contains("password")
                    || low.contains("banned");
                if !self.send_origin_headers && !tried_origin_fallback && !looks_like_bad_creds {
                    self.send_origin_headers = true;
                    tried_origin_fallback = true;
                    continue;
                }
                if self.proxy_auth.is_active() && self.probe_version().is_ok() {
                    return Ok(());
                }
                let detail = concise_error_snippet(&text)
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default();
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent login rejected at {} (HTTP 401){detail}",
                    self.base_url
                )));
            }
            self.proxy_auth.note_auth_succeeded();

            if code == 403 {
                let text = read_response_text_capped(resp, MAX_EXTERNAL_TEXT_BYTES).unwrap_or_default();
                if !text.to_ascii_lowercase().contains("banned")
                    && !self.send_origin_headers
                    && !tried_origin_fallback
                {
                    self.send_origin_headers = true;
                    tried_origin_fallback = true;
                    continue;
                }
                let detail = concise_error_snippet(&text)
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default();
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent login rejected at {} (HTTP 403){detail}",
                    self.base_url
                )));
            }

            let cookies: Vec<String> = resp
                .headers()
                .get_all(reqwest::header::SET_COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .filter_map(|raw| raw.split(';').next())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            let text = read_response_text_capped(resp, MAX_EXTERNAL_TEXT_BYTES).unwrap_or_default();

            if !status.is_success() {
                let detail = concise_error_snippet(&text)
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default();
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent login rejected at {} (HTTP {code}){detail}",
                    self.base_url
                )));
            }
            if text.trim().eq_ignore_ascii_case("Fails.") {
                if self.proxy_auth.is_active() && self.probe_version().is_ok() {
                    return Ok(());
                }
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent login rejected at {} (HTTP {code}): Fails.",
                    self.base_url
                )));
            }
            if cookies.is_empty() && looks_like_html(&text) {
                return Err(PinDaemonError::ExternalBackend(format!(
                    "qBittorrent URL {} returned HTML instead of WebUI API (check subpath)",
                    self.base_url
                )));
            }
            if !cookies.is_empty() {
                self.cookie_header = Some(cookies.join("; "));
            }
            return Ok(());
        }

        Err(PinDaemonError::ExternalBackend(format!(
            "qBittorrent login failed at {} after auth retries",
            self.base_url
        )))
    }

    pub fn login_and_probe(&mut self) -> Result<String, PinDaemonError> {
        self.login()?;
        self.client_version = self.probe_version()?;
        Ok(self.client_version.clone())
    }

    /// Lists all torrents on qBittorrent, honoring a short TTL cache during rapid Web UI ticks.
    pub fn list_torrents(&mut self, force_refresh: bool) -> Result<&[QbitLiveTorrent], PinDaemonError> {
        if !force_refresh {
            if let Some(last) = self.last_list_at {
                if last.elapsed() < QBIT_STATUS_CACHE_TTL {
                    return Ok(&self.cached_torrents);
                }
            }
        }

        let info_url = format!("{}/api/v2/torrents/info", self.base_url);
        let headers = self.request_headers("GET", &info_url);
        let mut resp = self
            .client
            .get(&info_url)
            .headers(headers)
            .send()
            .map_err(|e| {
                PinDaemonError::ExternalBackend(format!("qBittorrent torrents/info failed: {e}"))
            })?;

        if resp.status().as_u16() == 401 {
            let outcome = self.proxy_auth.handle_401(resp.headers());
            if matches!(outcome, ProxyChallengeOutcome::RetryWithAuth(_)) {
                let retry_headers = self.request_headers("GET", &info_url);
                resp = self
                    .client
                    .get(&info_url)
                    .headers(retry_headers)
                    .send()
                    .map_err(|e| {
                        PinDaemonError::ExternalBackend(format!(
                            "qBittorrent torrents/info retry failed: {e}"
                        ))
                    })?;
            } else if let Some(err) = format_qbit_proxy_error(outcome) {
                return Err(err);
            }
        }
        if resp.status().as_u16() != 401 {
            self.proxy_auth.note_auth_succeeded();
        }

        if resp.status().as_u16() == 403 {
            self.login()?;
            let retry_headers = self.request_headers("GET", &info_url);
            resp = self
                .client
                .get(&info_url)
                .headers(retry_headers)
                .send()
                .map_err(|e| {
                    PinDaemonError::ExternalBackend(format!(
                        "qBittorrent torrents/info retry failed: {e}"
                    ))
                })?;
        }

        if !resp.status().is_success() {
            return Err(PinDaemonError::ExternalBackend(format!(
                "qBittorrent torrents/info returned HTTP {}",
                resp.status().as_u16()
            )));
        }

        let bytes = read_response_bytes_capped(resp, MAX_EXTERNAL_JSON_BYTES)?;
        let raw_list: Vec<QbitTorrentInfoRaw> = serde_json::from_slice(&bytes).map_err(|e| {
            PinDaemonError::ExternalBackend(format!(
                "invalid JSON from qBittorrent torrents/info: {e}"
            ))
        })?;

        let tag_lower = self.cfg.effective_tag().to_ascii_lowercase();
        self.cached_torrents = raw_list
            .into_iter()
            .map(|t| {
                let hash = t.hash.trim().to_ascii_lowercase();
                let infohash_v1 = non_empty_lower(&t.infohash_v1);
                let infohash_v2 = non_empty_lower(&t.infohash_v2);
                let tagged_managed = t
                    .tags
                    .split(',')
                    .map(str::trim)
                    .any(|tg| tg.eq_ignore_ascii_case(&tag_lower));
                let state_low = t.state.to_ascii_lowercase();
                let is_seeding = matches!(
                    state_low.as_str(),
                    "uploading" | "stalledup" | "forcedup" | "queuedup" | "checkingup"
                ) || t.progress >= 0.9999;
                let is_paused = state_low.contains("paused") || state_low.contains("stopped");
                let size = if t.total_size > 0 {
                    t.total_size as u64
                } else {
                    t.size.max(0) as u64
                };
                QbitLiveTorrent {
                    hash,
                    infohash_v1,
                    infohash_v2,
                    name: t.name,
                    state: t.state,
                    is_seeding,
                    is_paused,
                    progress_pct: (t.progress * 100.0).clamp(0.0, 100.0),
                    size_bytes: size,
                    uploaded_bytes: t.uploaded.max(0) as u64,
                    downloaded_bytes: t.downloaded.max(0) as u64,
                    upload_rate_bps: i32::try_from(t.upspeed.max(0)).unwrap_or(i32::MAX),
                    download_rate_bps: i32::try_from(t.dlspeed.max(0)).unwrap_or(i32::MAX),
                    num_peers: i32::try_from((t.num_seeds.max(0) + t.num_leechs.max(0)).max(0))
                        .unwrap_or(i32::MAX),
                    num_seeds: i32::try_from(t.num_seeds.max(0)).unwrap_or(i32::MAX),
                    num_complete: i32::try_from(t.num_complete.max(0)).unwrap_or(i32::MAX),
                    tagged_managed,
                }
            })
            .collect();
        self.last_list_at = Some(Instant::now());
        Ok(&self.cached_torrents)
    }

    pub fn existing_hash_set(&self) -> HashSet<String> {
        let mut set = HashSet::new();
        for t in &self.cached_torrents {
            for h in t.all_hashes() {
                set.insert(h);
            }
        }
        set
    }

    pub fn seed_hints(&self) -> HashMap<String, f64> {
        let mut map = HashMap::new();
        for t in &self.cached_torrents {
            let seeds = f64::from(t.num_complete.max(t.num_seeds).max(0));
            if seeds > 0.0 {
                for h in t.all_hashes() {
                    map.insert(h, seeds);
                }
            }
        }
        map
    }

    /// Pushes one candidate to qBittorrent via RFC 7578 multipart `/api/v2/torrents/add`.
    pub fn add_candidate(&mut self, cand: &SwarmCandidate) -> Result<(), PinDaemonError> {
        let torrent_bytes = match cand.torrent_path.as_ref() {
            Some(p) if p.is_file() => Some(fs::read(p)?),
            _ => None,
        };
        let filename = format!("{}.torrent", build_watch_file_stem(&cand.shard_id, &cand.infohash));
        let magnet = effective_magnet_uri(cand);

        let (content_type, body) = build_qbit_add_multipart(
            torrent_bytes.as_deref().map(|b| (filename.as_str(), b)),
            if torrent_bytes.is_none() {
                Some(magnet.as_str())
            } else {
                None
            },
            self.cfg.effective_tag(),
            self.cfg.category.as_deref(),
            self.cfg.save_path.as_deref(),
            self.cfg.paused,
        );

        let add_url = format!("{}/api/v2/torrents/add", self.base_url);
        let headers = self.request_headers("POST", &add_url);
        let mut resp = self
            .client
            .post(&add_url)
            .headers(headers)
            .header("Content-Type", &content_type)
            .body(body.clone())
            .send()
            .map_err(|e| {
                PinDaemonError::ExternalBackend(format!("qBittorrent torrents/add failed: {e}"))
            })?;

        if resp.status().as_u16() == 401 {
            let outcome = self.proxy_auth.handle_401(resp.headers());
            if matches!(outcome, ProxyChallengeOutcome::RetryWithAuth(_)) {
                let retry_headers = self.request_headers("POST", &add_url);
                resp = self
                    .client
                    .post(&add_url)
                    .headers(retry_headers)
                    .header("Content-Type", &content_type)
                    .body(body.clone())
                    .send()
                    .map_err(|e| {
                        PinDaemonError::ExternalBackend(format!(
                            "qBittorrent torrents/add retry failed: {e}"
                        ))
                    })?;
            } else if let Some(err) = format_qbit_proxy_error(outcome) {
                return Err(err);
            }
        }
        if resp.status().as_u16() != 401 {
            self.proxy_auth.note_auth_succeeded();
        }

        if resp.status().as_u16() == 403 {
            self.login()?;
            let retry_headers = self.request_headers("POST", &add_url);
            resp = self
                .client
                .post(&add_url)
                .headers(retry_headers)
                .header("Content-Type", &content_type)
                .body(body)
                .send()
                .map_err(|e| {
                    PinDaemonError::ExternalBackend(format!(
                        "qBittorrent torrents/add retry failed: {e}"
                    ))
                })?;
        }

        let status = resp.status();
        let text = read_response_text_capped(resp, MAX_EXTERNAL_TEXT_BYTES).unwrap_or_default();
        if !status.is_success() || text.trim().eq_ignore_ascii_case("Fails.") {
            return Err(PinDaemonError::ExternalBackend(format!(
                "qBittorrent rejected '{}' (HTTP {}): {}",
                cand.shard_id,
                status.as_u16(),
                text.trim()
            )));
        }

        self.last_list_at = None;
        Ok(())
    }

    /// Deletes a managed torrent from qBittorrent during surplus eviction.
    ///
    /// Refuses invalid/multi-hash inputs (e.g. `"all"` or `"a|b"`) and refuses to delete any
    /// torrent that does not currently carry our configured management tag.
    pub fn delete_torrent(&mut self, infohash: &str) -> Result<(), PinDaemonError> {
        let lower = infohash.trim().to_ascii_lowercase();
        if lower.is_empty() || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(PinDaemonError::ExternalBackend(format!(
                "refusing to delete invalid qBittorrent infohash '{infohash}'"
            )));
        }

        // Refresh live torrent list before authorizing deletion so we never delete an untagged
        // user torrent (or a torrent whose tag was removed externally).
        self.list_torrents(true)?;
        let target_hash = match self
            .cached_torrents
            .iter()
            .find(|t| t.matches_infohash(&lower))
        {
            Some(t) if t.tagged_managed => t.hash.clone(),
            Some(t) => {
                return Err(PinDaemonError::ExternalBackend(format!(
                    "refusing to delete untagged qBittorrent torrent '{}' (missing tag '{}')",
                    t.hash,
                    self.cfg.effective_tag()
                )));
            }
            None => {
                tracing::warn!(
                    infohash = %lower,
                    "skipping qBittorrent delete; torrent is no longer present"
                );
                return Ok(());
            }
        };

        let del_url = format!("{}/api/v2/torrents/delete", self.base_url);
        let body = format!(
            "hashes={}&deleteFiles={}",
            url_encode(&target_hash),
            if self.cfg.delete_files_on_evict {
                "true"
            } else {
                "false"
            }
        );

        let headers = self.request_headers("POST", &del_url);
        let mut resp = self
            .client
            .post(&del_url)
            .headers(headers)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body.clone())
            .send()
            .map_err(|e| {
                PinDaemonError::ExternalBackend(format!("qBittorrent torrents/delete failed: {e}"))
            })?;

        if resp.status().as_u16() == 401 {
            let outcome = self.proxy_auth.handle_401(resp.headers());
            if matches!(outcome, ProxyChallengeOutcome::RetryWithAuth(_)) {
                let retry_headers = self.request_headers("POST", &del_url);
                resp = self
                    .client
                    .post(&del_url)
                    .headers(retry_headers)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body.clone())
                    .send()
                    .map_err(|e| {
                        PinDaemonError::ExternalBackend(format!(
                            "qBittorrent torrents/delete retry failed: {e}"
                        ))
                    })?;
            } else if let Some(err) = format_qbit_proxy_error(outcome) {
                return Err(err);
            }
        }
        if resp.status().as_u16() != 401 {
            self.proxy_auth.note_auth_succeeded();
        }

        if resp.status().as_u16() == 403 {
            self.login()?;
            let retry_headers = self.request_headers("POST", &del_url);
            resp = self
                .client
                .post(&del_url)
                .headers(retry_headers)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(body)
                .send()
                .map_err(|e| {
                    PinDaemonError::ExternalBackend(format!(
                        "qBittorrent torrents/delete retry failed: {e}"
                    ))
                })?;
        }

        if !resp.status().is_success() {
            return Err(PinDaemonError::ExternalBackend(format!(
                "qBittorrent torrents/delete returned HTTP {}",
                resp.status().as_u16()
            )));
        }

        self.last_list_at = None;
        Ok(())
    }
}

fn non_empty_lower(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_ascii_lowercase())
    }
}

fn synthesize_magnet(infohash: &str, display_name: &str) -> String {
    let clean = infohash.trim().to_ascii_lowercase();
    let dn = url_encode(display_name);
    if clean.len() == 64 {
        format!("magnet:?xt=urn:btmh:1220{clean}&dn={dn}")
    } else {
        format!("magnet:?xt=urn:btih:{clean}&dn={dn}")
    }
}

pub(crate) fn effective_magnet_uri(cand: &SwarmCandidate) -> String {
    cand.magnet_uri
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| synthesize_magnet(&cand.infohash, &cand.shard_id))
}

fn build_watch_file_stem(shard_id: &str, infohash: &str) -> String {
    let safe: String = shard_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let safe_trimmed = safe.trim_matches('_');
    let stem = if safe_trimmed.is_empty() {
        "shard"
    } else {
        safe_trimmed
    };
    let ih_hex: String = infohash
        .trim()
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .take(12)
        .collect();
    let ih_short = if ih_hex.is_empty() {
        "000000000000"
    } else {
        ih_hex.as_str()
    };
    format!("raivo_{stem}_{ih_short}")
}

fn remove_watch_file_if_contained(watch_dir: &Path, candidate: &Path) {
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        warn!(
            path = %candidate.display(),
            "refusing to remove watch-dir file with parent traversal"
        );
        return;
    }
    let Ok(canon_watch) = fs::canonicalize(watch_dir) else {
        return;
    };
    let Ok(meta) = fs::symlink_metadata(candidate) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        warn!(
            path = %candidate.display(),
            "refusing to remove symlink or non-regular watch-dir path"
        );
        return;
    }
    let Ok(canon_cand) = fs::canonicalize(candidate) else {
        return;
    };
    if canon_cand.parent() != Some(canon_watch.as_path()) {
        warn!(
            path = %candidate.display(),
            "refusing to remove watch-dir file outside canonical watch directory"
        );
        return;
    }
    if let Err(err) = fs::remove_file(&canon_cand) {
        warn!(path = %canon_cand.display(), %err, "failed to remove evicted watch-dir file");
    }
}

fn atomic_write_file(dest: &Path, data: &[u8]) -> Result<(), PinDaemonError> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = dest.with_extension("raivo.tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn is_loopback_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.contains('\\') {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if unbracketed.trim_end_matches('.').eq_ignore_ascii_case("localhost") {
        return true;
    }
    unbracketed
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn url_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn build_qbit_add_multipart(
    torrent_file: Option<(&str, &[u8])>,
    magnet_url: Option<&str>,
    tag: &str,
    category: Option<&str>,
    save_path: Option<&str>,
    paused: bool,
) -> (String, Vec<u8>) {
    let mut rnd = [0u8; 8];
    let _ = getrandom::fill(&mut rnd);
    let boundary = format!("----RaivoPinBoundary{}", hex::encode(rnd));
    let mut body = Vec::new();

    if let Some((filename, bytes)) = torrent_file {
        let safe_name: String = filename
            .chars()
            .map(|c| if c == '"' || c == '\r' || c == '\n' { '_' } else { c })
            .collect();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"torrents\"; filename=\"{safe_name}\"\r\n\
                 Content-Type: application/x-bittorrent\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }

    let mut push_field = |name: &str, value: &str| {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    };

    if torrent_file.is_none() {
        if let Some(magnet) = magnet_url {
            push_field("urls", magnet);
        }
    }

    if !tag.trim().is_empty() {
        push_field("tags", tag.trim());
    }
    if let Some(cat) = category.map(str::trim).filter(|s| !s.is_empty()) {
        push_field("category", cat);
    }
    if let Some(sp) = save_path.map(str::trim).filter(|s| !s.is_empty()) {
        push_field("savepath", sp);
    }
    if paused {
        push_field("paused", "true");
        push_field("stopped", "true");
    }

    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn qbittorrent_driver_negotiates_reverse_proxy_basic_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("user:rpass")
        );
        let expected_bg = expected.clone();

        thread::spawn(move || {
            for _ in 0..5 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("");
                let authed = req
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case(&format!("authorization: {expected_bg}")));

                let (status, extra_hdr, body) = if !authed {
                    (
                        "401 Unauthorized",
                        "WWW-Authenticate: Basic realm=\"Seedbox\"\r\n",
                        "Unauthorized".to_owned(),
                    )
                } else if first.starts_with("POST /api/v2/auth/login") {
                    ("200 OK", "Set-Cookie: SID=pin-sid; Path=/\r\n", "Ok.".to_owned())
                } else if first.starts_with("GET /api/v2/app/version") {
                    assert!(req.contains("SID=pin-sid"));
                    ("200 OK", "", "v5.1.0".to_owned())
                } else if first.starts_with("GET /api/v2/torrents/info") {
                    assert!(req.contains("SID=pin-sid"));
                    ("200 OK", "Content-Type: application/json\r\n", "[]".to_owned())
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

        let mut driver = QbittorrentDriver::connect(QbittorrentBackendConfig {
            url: format!("http://{addr}"),
            username: Some("user".into()),
            password: Some("rpass".into()),
            tag: DEFAULT_QBIT_TAG.into(),
            category: None,
            save_path: None,
            paused: false,
            delete_files_on_evict: false,
            http_proxy: None,
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        assert_eq!(driver.client_version(), "v5.1.0");
        assert!(driver.list_torrents(true).unwrap().is_empty());
    }

    #[test]
    fn watch_file_stem_sanitizes_traversal_inputs() {
        let stem = build_watch_file_stem("..", "../../evil");
        assert!(!stem.contains('/'));
        assert!(!stem.contains('\\'));
        assert!(!stem.contains(".."));
        assert_eq!(stem, "raivo_shard_e");
        let empty = build_watch_file_stem("///", "not-hex!!!");
        assert!(!empty.contains('/'));
        assert!(!empty.contains(".."));
        assert_eq!(empty, "raivo_shard_e");
        let no_hex = build_watch_file_stem("..", "////");
        assert_eq!(no_hex, "raivo_shard_000000000000");
    }

    #[test]
    fn watch_dir_remove_dropped_refuses_traversal_and_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let watch_dir = tmp.path().join("watch");
        fs::create_dir_all(&watch_dir).unwrap();
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, b"keep-me").unwrap();

        let driver = WatchDirDriver::new(watch_dir.clone()).unwrap();
        let rec = PinnedShardRecord {
            shard_id: "..".into(),
            infohash: "../../evil".into(),
            size_bytes: 10,
            tier: crate::ShardTier::CoreLibrary,
            torrent_path: None,
            magnet_uri: None,
            watch_file_path: Some(watch_dir.join("../victim.txt")),
            pinned_at: 0,
            last_estimated_seeds: 0.0,
            bytes_downloaded: 0,
            bytes_uploaded: 0,
            is_seeding: false,
        };
        driver.remove_dropped(&rec);
        assert!(victim.is_file(), "traversal watch_file_path must not delete victim");

        #[cfg(unix)]
        {
            let link_path = watch_dir.join("raivo_shard_000000000000.torrent");
            std::os::unix::fs::symlink(&victim, &link_path).unwrap();
            let sym_rec = PinnedShardRecord {
                shard_id: "..".into(),
                infohash: "////".into(),
                watch_file_path: Some(link_path.clone()),
                ..rec
            };
            driver.remove_dropped(&sym_rec);
            assert!(victim.is_file(), "symlink must not delete victim");
            assert!(
                fs::symlink_metadata(&link_path).is_ok(),
                "symlink itself should be left untouched"
            );
        }
    }

    #[test]
    fn is_loopback_http_url_rejects_backslash_and_userinfo_confusion() {
        assert!(!is_loopback_http_url("https://evil.com\\@127.0.0.1/api"));
        assert!(!is_loopback_http_url("http://evil.com\\@localhost:8080"));
        assert!(!is_loopback_http_url("http://127.0.0.1@evil.com:8080"));
        assert!(!is_loopback_http_url("http://localhost.evil.com:8080"));

        assert!(is_loopback_http_url("http://127.0.0.1:8080"));
        assert!(is_loopback_http_url("https://localhost/qbit"));
        assert!(is_loopback_http_url("http://[::1]:8080"));
        assert!(is_loopback_http_url("http://user:pass@127.0.0.1:8080"));
        assert!(is_loopback_http_url("http://localhost.:8080"));
    }

    #[test]
    fn read_response_bytes_capped_rejects_oversized_body() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let body = vec![b'A'; 2048];
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&body);
            }
        });

        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let resp = client.get(format!("http://{addr}/big")).send().unwrap();
        let err = read_response_bytes_capped(resp, 512).unwrap_err();
        assert!(err.to_string().contains("safety cap"), "unexpected err: {err}");
        let _ = srv.join();
    }

    #[test]
    fn qbittorrent_delete_torrent_refuses_invalid_and_untagged_torrents() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let tagged_ih = "1111111111111111111111111111111111111111";
        let untagged_ih = "2222222222222222222222222222222222222222";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits_srv = Arc::clone(&delete_hits);
        let list_json = serde_json::json!([
            {
                "hash": tagged_ih,
                "name": "managed-shard",
                "tags": "raivo-archive",
                "state": "uploading",
                "progress": 1.0,
                "size": 100
            },
            {
                "hash": untagged_ih,
                "name": "personal-torrent",
                "tags": "linux-isos",
                "state": "uploading",
                "progress": 1.0,
                "size": 200
            }
        ])
        .to_string();

        let srv = std::thread::spawn(move || {
            for stream in listener.incoming().take(4) {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (code, body, ctype) = if first_line.contains("/api/v2/app/version") {
                    ("200 OK", "v4.6.5", "text/plain")
                } else if first_line.contains("/api/v2/torrents/info") {
                    ("200 OK", list_json.as_str(), "application/json")
                } else if first_line.contains("/api/v2/torrents/delete") {
                    delete_hits_srv.fetch_add(1, Ordering::SeqCst);
                    ("200 OK", "", "text/plain")
                } else {
                    ("404 Not Found", "", "text/plain")
                };
                let resp = format!(
                    "HTTP/1.1 {code}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let cfg = QbittorrentBackendConfig {
            url: format!("http://{addr}"),
            username: None,
            password: None,
            tag: "raivo-archive".into(),
            category: None,
            save_path: None,
            paused: false,
            delete_files_on_evict: false,
            http_proxy: None,
            timeout: Duration::from_secs(5),
        };
        let mut drv = QbittorrentDriver::connect(cfg).unwrap();

        // Invalid / wildcard / multi-hash strings rejected before touching HTTP.
        assert!(drv.delete_torrent("all").is_err());
        assert!(drv.delete_torrent(&format!("{tagged_ih}|{untagged_ih}")).is_err());
        assert!(drv.delete_torrent("").is_err());

        // Untagged torrent must return Err and never hit /api/v2/torrents/delete.
        assert!(drv.delete_torrent(untagged_ih).is_err());
        assert_eq!(delete_hits.load(Ordering::SeqCst), 0);

        // Tagged torrent succeeds and calls /api/v2/torrents/delete exactly once.
        drv.delete_torrent(tagged_ih).unwrap();
        assert_eq!(delete_hits.load(Ordering::SeqCst), 1);

        let _ = srv.join();
    }
}

