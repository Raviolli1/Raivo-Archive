//! GitHub Releases update checker and SHA-256-verified installer downloader.
//!
//! Queries the public GitHub Releases API (`https://api.github.com/repos/Raviolli1/Raivo-Archive/releases/latest`),
//! compares semantic versions cleanly, honors the user's configured `PrivacyTransport` (fail-closed
//! under I2P SAM, `SOCKS5h` under Tor/SOCKS5), enforces strict HTTPS GitHub Releases origin and
//! redirect allowlists, requires mandatory `SHA256SUMS.txt` verification, and restricts staged
//! installer paths and extensions per platform before execution.

use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::ReaderCoreError;

/// Default GitHub Releases API endpoint for Raivo Archive.
pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/Raviolli1/Raivo-Archive/releases/latest";
/// Public human-readable GitHub Releases page URL.
pub const DEFAULT_RELEASES_PAGE_URL: &str =
    "https://github.com/Raviolli1/Raivo-Archive/releases";

const TRUSTED_REPO_OWNER: &str = "raviolli1";
const TRUSTED_REPO_NAME: &str = "raivo-archive";
const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 256 * 1024;
const MAX_INSTALLER_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;
const MAX_INSTALLER_FILENAME_LEN: usize = 160;
const MAX_UPDATE_REDIRECTS: usize = 5;

/// Structured update-check result returned to the native desktop/mobile UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub latest_tag: String,
    pub update_available: bool,
    pub release_url: String,
    pub release_notes: String,
    pub published_at: Option<String>,
    pub installer_asset_name: Option<String>,
    pub installer_download_url: Option<String>,
    pub installer_size_bytes: Option<u64>,
    pub checksums_url: Option<String>,
    /// True when this platform can directly download, verify against `SHA256SUMS.txt`, and launch
    /// the installer (Windows `.msi` or macOS `.dmg`).
    pub direct_install_supported: bool,
    pub checked_at: u64,
}

/// Verified downloaded release installer staged on disk ready to launch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadedUpdate {
    pub version: String,
    pub asset_name: String,
    pub installer_path: PathBuf,
    pub sha256_hex: String,
    pub checksum_verified: bool,
    pub size_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Deserialize)]
struct GithubLatestRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GithubReleaseAsset>,
}

/// Parses a semantic version string such as `"v0.3.0"`, `"0.4.0"`, or `"v0.4.0-rc.1"`.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64, Option<String>)> {
    let trimmed = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim());
    let without_build = trimmed.split('+').next()?.trim();
    if without_build.is_empty() {
        return None;
    }
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p.to_owned())),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, pre))
}

/// Returns `true` strictly when `candidate` is a newer semantic version than `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    let core_cmp = (cand.0, cand.1, cand.2).cmp(&(cur.0, cur.1, cur.2));
    match core_cmp {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (&cur.3, &cand.3) {
            // Stable release beats pre-release of the same major.minor.patch
            (Some(_), None) => true,
            (None, _) => false,
            (Some(a), Some(b)) => b > a,
        },
    }
}

fn raw_url_has_forbidden_sequences(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    raw.contains('\\')
        || raw.contains("..")
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn is_loopback_url(parsed: &Url) -> bool {
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    clean
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Validates a human-facing Raivo Archive GitHub / GitHub Pages URL before opening it externally.
///
/// Uses full WHATWG URL parsing (eliminating `..` dot-segment traversal, userinfo confusion,
/// non-HTTPS schemes, and non-443 ports) and strictly limits destinations to the official
/// `Raviolli1/Raivo-Archive` GitHub repository or GitHub Pages site.
pub fn validate_trusted_release_page_url(raw: &str) -> Result<String, ReaderCoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || raw_url_has_forbidden_sequences(trimmed) {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to open untrusted or malformed external URL.".into(),
        ));
    }
    let safe_chars = trimmed.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '.' | '-' | '_' | '~' | '#' | '?' | '=' | '&')
    });
    if !safe_chars {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to open external URL containing unsupported characters.".into(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        ReaderCoreError::InvalidRequest("Refusing to open malformed external URL.".into())
    })?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to open non-HTTPS or credentialed external URL.".into(),
        ));
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|it| it.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    let allowed = match host.as_str() {
        "github.com" => {
            segs.len() >= 2
                && segs[0].eq_ignore_ascii_case(TRUSTED_REPO_OWNER)
                && segs[1].eq_ignore_ascii_case(TRUSTED_REPO_NAME)
        }
        "raviolli1.github.io" => {
            !segs.is_empty() && segs[0].eq_ignore_ascii_case(TRUSTED_REPO_NAME)
        }
        _ => false,
    };
    if !allowed {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to open URL outside the official Raivo Archive repository.".into(),
        ));
    }
    Ok(parsed.to_string())
}

/// Validates a GitHub Releases API URL (`https://api.github.com/repos/Raviolli1/Raivo-Archive/releases/...`).
fn validate_trusted_releases_api_url(raw: &str, allow_loopback_http: bool) -> Result<Url, ReaderCoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || raw_url_has_forbidden_sequences(trimmed) {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to query untrusted or malformed update API URL.".into(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        ReaderCoreError::InvalidRequest("Refusing to query malformed update API URL.".into())
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ReaderCoreError::InvalidRequest(
            "Update API URL must not contain embedded credentials.".into(),
        ));
    }
    if allow_loopback_http && parsed.scheme() == "http" && is_loopback_url(&parsed) {
        return Ok(parsed);
    }
    if parsed.scheme() != "https" || parsed.port().is_some() {
        return Err(ReaderCoreError::InvalidRequest(
            "Update API URL must use standard HTTPS.".into(),
        ));
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|it| it.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let valid = host == "api.github.com"
        && segs.len() >= 4
        && segs[0] == "repos"
        && segs[1].eq_ignore_ascii_case(TRUSTED_REPO_OWNER)
        && segs[2].eq_ignore_ascii_case(TRUSTED_REPO_NAME)
        && segs[3] == "releases";
    if !valid {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to query update metadata from an untrusted API origin.".into(),
        ));
    }
    Ok(parsed)
}

/// Validates a GitHub Release asset download URL (`https://github.com/Raviolli1/Raivo-Archive/releases/download/<tag>/<file>`).
pub fn validate_trusted_release_asset_url(
    raw: &str,
    require_sha256sums_file: bool,
) -> Result<String, ReaderCoreError> {
    validate_trusted_release_asset_url_inner(raw, require_sha256sums_file, false)
        .map(|u| u.to_string())
}

fn validate_trusted_release_asset_url_inner(
    raw: &str,
    require_sha256sums_file: bool,
    allow_loopback_http: bool,
) -> Result<Url, ReaderCoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || raw_url_has_forbidden_sequences(trimmed) {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to download update asset from untrusted or malformed URL.".into(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        ReaderCoreError::InvalidRequest(
            "Refusing to download update asset from malformed URL.".into(),
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ReaderCoreError::InvalidRequest(
            "Update asset URL must not contain embedded credentials.".into(),
        ));
    }
    if allow_loopback_http && parsed.scheme() == "http" && is_loopback_url(&parsed) {
        return Ok(parsed);
    }
    if parsed.scheme() != "https" || parsed.port().is_some() {
        return Err(ReaderCoreError::InvalidRequest(
            "Update asset URL must use standard HTTPS.".into(),
        ));
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|it| it.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    let is_repo_release_download = host == "github.com"
        && segs.len() == 6
        && segs[0].eq_ignore_ascii_case(TRUSTED_REPO_OWNER)
        && segs[1].eq_ignore_ascii_case(TRUSTED_REPO_NAME)
        && segs[2] == "releases"
        && segs[3] == "download"
        && !segs[4].is_empty()
        && !segs[5].is_empty();

    if !is_repo_release_download {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to download update asset from outside the official GitHub Releases repository."
                .into(),
        ));
    }
    if require_sha256sums_file && !segs[5].eq_ignore_ascii_case("SHA256SUMS.txt") {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to fetch release checksums from a non-SHA256SUMS.txt asset.".into(),
        ));
    }
    Ok(parsed)
}

fn is_allowed_update_redirect_target(target: &Url, allow_loopback_http: bool) -> bool {
    if !target.username().is_empty() || target.password().is_some() {
        return false;
    }
    if allow_loopback_http && target.scheme() == "http" && is_loopback_url(target) {
        return true;
    }
    if target.scheme() != "https" || target.port().is_some() {
        return false;
    }
    let host = target.host_str().unwrap_or("").to_ascii_lowercase();
    match host.as_str() {
        // GitHub Releases asset CDN redirect hosts.
        "objects.githubusercontent.com"
        | "release-assets.githubusercontent.com"
        | "github-releases.githubusercontent.com" => true,
        "github.com" => {
            let segs: Vec<&str> = target
                .path_segments()
                .map(|it| it.filter(|s| !s.is_empty()).collect())
                .unwrap_or_default();
            segs.len() >= 4
                && segs[0].eq_ignore_ascii_case(TRUSTED_REPO_OWNER)
                && segs[1].eq_ignore_ascii_case(TRUSTED_REPO_NAME)
                && segs[2] == "releases"
        }
        _ => false,
    }
}

fn fetch_trusted_update_bytes(
    url: &Url,
    socks5_proxy: Option<&str>,
    timeout: Duration,
    max_bytes: usize,
    accept: Option<&str>,
    allow_loopback_http: bool,
) -> Result<Vec<u8>, ReaderCoreError> {
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .user_agent(concat!("raivo-archive/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_UPDATE_REDIRECTS {
                return attempt.error("too many redirects while downloading update");
            }
            if !is_allowed_update_redirect_target(attempt.url(), allow_loopback_http) {
                return attempt.error("refusing to follow update redirect to an untrusted origin");
            }
            attempt.follow()
        }));

    if allow_loopback_http && is_loopback_url(url) {
        builder = builder.no_proxy();
    } else if let Some(proxy_addr) = socks5_proxy.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy_url = if let Some(rest) = proxy_addr.strip_prefix("socks5://") {
            // Upgrade to socks5h:// so DNS resolution stays remote.
            format!("socks5h://{rest}")
        } else if proxy_addr.contains("://") {
            proxy_addr.to_owned()
        } else {
            format!("socks5h://{proxy_addr}")
        };
        let proxy = reqwest::Proxy::all(&proxy_url).map_err(|e| {
            ReaderCoreError::DownloadFailed(format!("invalid SOCKS5h proxy configuration: {e}"))
        })?;
        builder = builder.proxy(proxy);
    }

    let client = builder.build().map_err(|e| {
        ReaderCoreError::DownloadFailed(format!("failed to build update HTTP client: {e}"))
    })?;
    let mut req = client.get(url.clone());
    if let Some(acc) = accept {
        req = req.header(reqwest::header::ACCEPT, acc);
    }
    let resp = req.send().map_err(|e| {
        ReaderCoreError::DownloadFailed(format!("update HTTP request failed: {e}"))
    })?;
    if !resp.status().is_success() {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "update server returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    let mut buf = Vec::new();
    let mut limited = resp.take((max_bytes + 1) as u64);
    limited.read_to_end(&mut buf).map_err(|e| {
        ReaderCoreError::DownloadFailed(format!("failed reading update response body: {e}"))
    })?;
    if buf.len() > max_bytes {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "update payload exceeded safety limit of {max_bytes} bytes"
        )));
    }
    Ok(buf)
}

/// Validates and sanitizes an installer asset filename for `target_os`, rejecting path separators,
/// dot-segments (`"."`, `".."`), hidden leading-dot filenames, and any non-allowlisted extension.
pub fn validate_installer_filename_for_os(
    raw_name: &str,
    target_os: &str,
) -> Result<String, ReaderCoreError> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_INSTALLER_FILENAME_LEN
        || trimmed == "."
        || trimmed == ".."
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains(['/', '\\', '\0'])
    {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing invalid or traversal installer asset filename.".into(),
        ));
    }

    let clean_name: String = trimmed
        .chars()
        .map(|c| if c == ' ' { '.' } else { c })
        .collect();
    if !clean_name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        || clean_name.starts_with('.')
        || clean_name.contains("..")
    {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing installer filename with unsupported characters.".into(),
        ));
    }

    let mut comps = Path::new(&clean_name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => {
            return Err(ReaderCoreError::InvalidRequest(
                "Installer filename must be a single normal path component.".into(),
            ));
        }
    }

    let lower = clean_name.to_ascii_lowercase();
    let allowed_ext = match target_os {
        "windows" => lower.ends_with(".msi"),
        "macos" => lower.ends_with(".dmg"),
        _ => {
            lower.ends_with(".appimage")
                || lower.ends_with(".deb")
                || lower.ends_with(".flatpak")
        }
    };
    if !allowed_ext {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "Refusing installer asset '{clean_name}': disallowed file extension for platform '{target_os}'."
        )));
    }

    Ok(clean_name)
}

/// Strictly validates a staged installer file right before OS execution (`msiexec.exe` / `open`):
/// requires `checksum_verified == true`, regular non-symlink file containment inside `updates_dir`,
/// and exact platform installer extension (`.msi` on Windows, `.dmg` on macOS).
pub fn validate_staged_installer_for_os(
    installer_path: &Path,
    updates_dir: &Path,
    checksum_verified: bool,
    target_os: &str,
) -> Result<PathBuf, ReaderCoreError> {
    if !checksum_verified {
        return Err(ReaderCoreError::DownloadFailed(
            "Refusing to execute unverified update installer.".into(),
        ));
    }
    let meta = fs::symlink_metadata(installer_path).map_err(|e| {
        ReaderCoreError::DownloadFailed(format!("staged update installer is missing: {e}"))
    })?;
    if !meta.file_type().is_file() || meta.file_type().is_symlink() {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to execute non-regular or symlink update installer.".into(),
        ));
    }

    let canon_updates_dir = fs::canonicalize(updates_dir).map_err(|e| {
        ReaderCoreError::DownloadFailed(format!("failed resolving updates directory: {e}"))
    })?;
    let canon_installer = fs::canonicalize(installer_path).map_err(|e| {
        ReaderCoreError::DownloadFailed(format!("failed resolving staged installer path: {e}"))
    })?;
    if canon_installer.parent() != Some(canon_updates_dir.as_path()) {
        return Err(ReaderCoreError::InvalidRequest(
            "Refusing to execute installer outside the verified updates directory.".into(),
        ));
    }

    let fname = canon_installer
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            ReaderCoreError::InvalidRequest("staged installer filename is not valid UTF-8".into())
        })?;
    validate_installer_filename_for_os(fname, target_os)?;

    Ok(canon_installer)
}

/// Normalizes a release asset name so GitHub's space-to-dot upload mangling
/// (`"Raivo Archive_0.3.0_x64_en-US.msi"` vs `"Raivo.Archive_0.3.0_x64_en-US.msi"`)
/// matches identically when verifying `SHA256SUMS.txt`.
fn normalize_asset_key(name: &str) -> String {
    let base = name
        .trim()
        .trim_start_matches('*')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name.trim());
    base.chars()
        .map(|c| {
            if c == ' ' || c == '.' || c == '-' {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect()
}

/// Extracts the expected 64-char lowercase SHA-256 hex digest for `target_asset_name`
/// from a `SHA256SUMS.txt` file.
pub fn parse_sha256sums(contents: &str, target_asset_name: &str) -> Option<String> {
    let wanted = normalize_asset_key(target_asset_name);
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
        let hash = parts.next()?.trim();
        let filename = parts.next()?.trim();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if normalize_asset_key(filename) == wanted {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Queries the official GitHub Releases API and compares against `current_version`.
pub fn check_latest_github_release(
    current_version: &str,
    api_url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<UpdateCheckResult, ReaderCoreError> {
    check_latest_github_release_inner(current_version, api_url, socks5_proxy, timeout, false)
}

fn check_latest_github_release_inner(
    current_version: &str,
    api_url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
    allow_loopback_http: bool,
) -> Result<UpdateCheckResult, ReaderCoreError> {
    let parsed_api_url = validate_trusted_releases_api_url(api_url, allow_loopback_http)?;
    let bytes = fetch_trusted_update_bytes(
        &parsed_api_url,
        socks5_proxy,
        timeout,
        MAX_RELEASE_JSON_BYTES,
        Some("application/vnd.github+json"),
        allow_loopback_http,
    )?;
    let release: GithubLatestRelease = serde_json::from_slice(&bytes)?;
    let latest_tag = release.tag_name.trim().to_owned();
    let latest_version = latest_tag
        .strip_prefix('v')
        .or_else(|| latest_tag.strip_prefix('V'))
        .unwrap_or(&latest_tag)
        .to_owned();

    let update_available = is_newer_version(current_version, &latest_version);
    let release_url = validate_trusted_release_page_url(&release.html_url)
        .unwrap_or_else(|_| DEFAULT_RELEASES_PAGE_URL.to_owned());

    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .and_then(|a| {
            validate_trusted_release_asset_url_inner(
                &a.browser_download_url,
                true,
                allow_loopback_http,
            )
            .ok()
            .map(|u| u.to_string())
        });

    let trusted_assets: Vec<GithubReleaseAsset> = release
        .assets
        .into_iter()
        .filter(|a| {
            validate_trusted_release_asset_url_inner(
                &a.browser_download_url,
                false,
                allow_loopback_http,
            )
            .is_ok()
        })
        .collect();
    let preferred_asset = select_platform_asset(&trusted_assets);
    let direct_install_supported = checksums_url.is_some()
        && preferred_asset
            .map(|a| {
                let valid_name =
                    validate_installer_filename_for_os(&a.name, std::env::consts::OS).is_ok();
                valid_name && (cfg!(target_os = "windows") || cfg!(target_os = "macos"))
            })
            .unwrap_or(false);

    Ok(UpdateCheckResult {
        current_version: current_version.trim().trim_start_matches(['v', 'V']).to_owned(),
        latest_version,
        latest_tag,
        update_available,
        release_url,
        release_notes: release.body.unwrap_or_default(),
        published_at: release.published_at,
        installer_asset_name: preferred_asset.map(|a| a.name.clone()),
        installer_download_url: preferred_asset.map(|a| a.browser_download_url.clone()),
        installer_size_bytes: preferred_asset.map(|a| a.size),
        checksums_url,
        direct_install_supported,
        checked_at: now_unix_secs(),
    })
}

fn asset_matches_arch(lower_name: &str, target_arch: &str) -> bool {
    match target_arch {
        "aarch64" => {
            lower_name.contains("aarch64")
                || lower_name.contains("arm64")
                || lower_name.contains("universal")
        }
        "x86_64" => {
            lower_name.contains("x86_64")
                || lower_name.contains("amd64")
                || lower_name.contains("_x64")
                || lower_name.contains("-x64")
                || lower_name.contains(".x64")
                || lower_name.contains("intel")
                || lower_name.contains("universal")
        }
        _ => false,
    }
}

fn find_asset_with_ext<'a>(
    assets: &'a [GithubReleaseAsset],
    ext: &str,
    target_arch: &str,
) -> Option<&'a GithubReleaseAsset> {
    let matching_ext: Vec<&GithubReleaseAsset> = assets
        .iter()
        .filter(|a| a.name.to_ascii_lowercase().ends_with(ext))
        .collect();
    if matching_ext.is_empty() {
        return None;
    }
    if let Some(exact) = matching_ext
        .iter()
        .copied()
        .find(|a| asset_matches_arch(&a.name.to_ascii_lowercase(), target_arch))
    {
        return Some(exact);
    }
    // Avoid picking the wrong architecture when multiple arch-specific installers exist.
    let other_arch = if target_arch == "aarch64" {
        "x86_64"
    } else {
        "aarch64"
    };
    matching_ext
        .into_iter()
        .find(|a| !asset_matches_arch(&a.name.to_ascii_lowercase(), other_arch))
}

fn select_platform_asset_for<'a>(
    assets: &'a [GithubReleaseAsset],
    target_os: &str,
    target_arch: &str,
) -> Option<&'a GithubReleaseAsset> {
    match target_os {
        "windows" => find_asset_with_ext(assets, ".msi", target_arch),
        "macos" => find_asset_with_ext(assets, ".dmg", target_arch),
        _ => find_asset_with_ext(assets, ".appimage", target_arch)
            .or_else(|| find_asset_with_ext(assets, ".deb", target_arch))
            .or_else(|| find_asset_with_ext(assets, ".flatpak", target_arch)),
    }
}

fn select_platform_asset(assets: &[GithubReleaseAsset]) -> Option<&GithubReleaseAsset> {
    select_platform_asset_for(assets, std::env::consts::OS, std::env::consts::ARCH)
}

/// Downloads the release installer asset into `updates_dir` and strictly verifies its SHA-256
/// digest against the release's mandatory `SHA256SUMS.txt` over allowlisted HTTPS GitHub Releases
/// origins.
pub fn download_and_verify_update(
    check: &UpdateCheckResult,
    updates_dir: &Path,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<DownloadedUpdate, ReaderCoreError> {
    download_and_verify_update_inner(
        check,
        updates_dir,
        socks5_proxy,
        timeout,
        std::env::consts::OS,
        false,
    )
}

fn download_and_verify_update_inner(
    check: &UpdateCheckResult,
    updates_dir: &Path,
    socks5_proxy: Option<&str>,
    timeout: Duration,
    target_os: &str,
    allow_loopback_http: bool,
) -> Result<DownloadedUpdate, ReaderCoreError> {
    let download_url_raw = check.installer_download_url.as_deref().ok_or_else(|| {
        ReaderCoreError::DownloadFailed(format!(
            "release {} does not contain a downloadable installer asset for this platform",
            check.latest_tag
        ))
    })?;
    let sums_url_raw = check.checksums_url.as_deref().ok_or_else(|| {
        ReaderCoreError::DownloadFailed(format!(
            "refusing to install unverified update {}: release is missing SHA256SUMS.txt",
            check.latest_tag
        ))
    })?;
    let raw_name = check.installer_asset_name.as_deref().ok_or_else(|| {
        ReaderCoreError::InvalidRequest("missing installer asset filename".into())
    })?;

    let safe_name = validate_installer_filename_for_os(raw_name, target_os)?;
    let download_url =
        validate_trusted_release_asset_url_inner(download_url_raw, false, allow_loopback_http)?;
    let sums_url =
        validate_trusted_release_asset_url_inner(sums_url_raw, true, allow_loopback_http)?;

    let sums_bytes = fetch_trusted_update_bytes(
        &sums_url,
        socks5_proxy,
        Duration::from_secs(20),
        MAX_CHECKSUM_BYTES,
        Some("text/plain, */*;q=0.8"),
        allow_loopback_http,
    )?;
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected = parse_sha256sums(&sums_text, raw_name).ok_or_else(|| {
        ReaderCoreError::DownloadFailed(format!(
            "SHA256SUMS.txt did not contain a checksum entry for '{raw_name}'"
        ))
    })?;

    let bytes = fetch_trusted_update_bytes(
        &download_url,
        socks5_proxy,
        timeout,
        MAX_INSTALLER_DOWNLOAD_BYTES,
        Some("application/octet-stream, */*;q=0.8"),
        allow_loopback_http,
    )?;
    if bytes.is_empty() {
        return Err(ReaderCoreError::DownloadFailed(
            "downloaded update installer was empty".into(),
        ));
    }
    let actual_sha256 = hex::encode(Sha256::digest(&bytes));
    if !actual_sha256.eq_ignore_ascii_case(&expected) {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "installer SHA-256 verification failed: expected {expected}, got {actual_sha256}"
        )));
    }

    fs::create_dir_all(updates_dir)?;
    let dest_path = updates_dir.join(&safe_name);
    if let Ok(meta) = fs::symlink_metadata(&dest_path) {
        if meta.file_type().is_symlink() {
            let _ = fs::remove_file(&dest_path);
        }
    }
    let tmp_path = updates_dir.join(format!("{safe_name}.{}.tmp", std::process::id()));
    fs::write(&tmp_path, &bytes)?;
    fs::rename(&tmp_path, &dest_path)?;

    let verified_path =
        validate_staged_installer_for_os(&dest_path, updates_dir, true, target_os)?;

    Ok(DownloadedUpdate {
        version: check.latest_version.clone(),
        asset_name: safe_name,
        installer_path: verified_path,
        sha256_hex: actual_sha256,
        checksum_verified: true,
        size_bytes: bytes.len() as u64,
    })
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn semver_comparison_handles_tags_multi_digit_and_prereleases() {
        assert!(is_newer_version("0.3.0", "v0.4.0"));
        assert!(is_newer_version("0.3.0", "0.10.0"));
        assert!(is_newer_version("0.4.0-rc.1", "0.4.0"));
        assert!(!is_newer_version("0.4.0", "0.4.0"));
        assert!(!is_newer_version("0.4.0", "v0.3.9"));
        assert!(!is_newer_version("0.4.0", "0.4.0-rc.2"));
    }

    #[test]
    fn sha256sums_parser_matches_github_space_to_dot_asset_names() {
        let digest = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let txt = format!("{digest}  Raivo Archive_0.4.0_x64_en-US.msi\n");
        assert_eq!(
            parse_sha256sums(&txt, "Raivo.Archive_0.4.0_x64_en-US.msi").as_deref(),
            Some(digest)
        );
        assert_eq!(
            parse_sha256sums(&txt, "Raivo Archive_0.4.0_x64_en-US.msi").as_deref(),
            Some(digest)
        );
        assert!(parse_sha256sums(&txt, "Other.msi").is_none());
    }

    #[test]
    fn trusted_url_and_filename_validators_reject_forged_origins_traversal_and_scripts() {
        // Valid URLs
        assert!(validate_trusted_release_page_url(
            "https://github.com/Raviolli1/Raivo-Archive/releases/tag/v0.16.1"
        )
        .is_ok());
        assert!(validate_trusted_release_page_url("https://raviolli1.github.io/Raivo-Archive").is_ok());
        assert!(validate_trusted_release_asset_url(
            "https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.16.1/Raivo.Archive_0.16.1_x64_en-US.msi",
            false
        )
        .is_ok());
        assert!(validate_trusted_release_asset_url(
            "https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.16.1/SHA256SUMS.txt",
            true
        )
        .is_ok());

        // Untrusted / traversal / downgrade URLs must all be rejected
        for bad in [
            "http://github.com/Raviolli1/Raivo-Archive/releases/tag/v0.16.1",
            "https://github.com/Raviolli1/Raivo-Archive/../../Attacker/Repo",
            "https://github.com/Raviolli1/Raivo-Archive/%2e%2e/Attacker/Repo",
            "https://evil.example.com/Raviolli1/Raivo-Archive/releases/tag/v0.16.1",
            "https://user:pass@github.com/Raviolli1/Raivo-Archive/releases/tag/v0.16.1",
            "https://github.com:8443/Raviolli1/Raivo-Archive/releases/tag/v0.16.1",
            "javascript:alert(1)",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_trusted_release_page_url(bad).is_err(),
                "expected release page URL to be rejected: {bad}"
            );
        }

        for bad_asset in [
            "http://127.0.0.1:8080/Raivo.Archive_0.16.1_x64_en-US.msi",
            "https://evil.example.com/Raivo.Archive_0.16.1_x64_en-US.msi",
            "https://github.com/Attacker/Raivo-Archive/releases/download/v1.0.0/evil.msi",
            "https://github.com/Raviolli1/Raivo-Archive/releases/download/../../Attacker/evil.msi",
            "https://github.com/Raviolli1/Raivo-Archive/raw/main/evil.msi",
            "https://user@github.com/Raviolli1/Raivo-Archive/releases/download/v1/a.msi",
        ] {
            assert!(
                validate_trusted_release_asset_url(bad_asset, false).is_err(),
                "expected release asset URL to be rejected: {bad_asset}"
            );
        }

        // SHA256SUMS URL must point specifically to SHA256SUMS.txt
        assert!(validate_trusted_release_asset_url(
            "https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.16.1/not-sums.txt",
            true
        )
        .is_err());

        // Filename & platform extension allowlist checks
        assert!(validate_installer_filename_for_os("Raivo.Archive_0.16.1_x64_en-US.msi", "windows").is_ok());
        assert!(validate_installer_filename_for_os("Raivo.Archive_0.16.1_aarch64.dmg", "macos").is_ok());
        assert!(validate_installer_filename_for_os("Raivo.Archive_0.16.1_amd64.AppImage", "linux").is_ok());

        for (bad_name, os) in [
            ("..", "windows"),
            (".", "macos"),
            ("..msi", "windows"),
            (".hidden.msi", "windows"),
            ("../evil.msi", "windows"),
            ("sub/evil.msi", "windows"),
            ("payload.exe", "windows"),
            ("payload.bat", "windows"),
            ("payload.dmg", "windows"),
            ("payload.command", "macos"),
            ("payload.scpt", "macos"),
            ("payload.terminal", "macos"),
            ("payload.app", "macos"),
            ("payload.sh", "macos"),
            ("payload.msi", "macos"),
            ("payload.sh", "linux"),
        ] {
            assert!(
                validate_installer_filename_for_os(bad_name, os).is_err(),
                "expected filename '{bad_name}' on '{os}' to be rejected"
            );
        }
    }

    #[test]
    fn public_download_and_verify_rejects_missing_checksums_untrusted_url_and_bad_filename() {
        let tmp = tempdir().unwrap();
        let os_asset_name = match std::env::consts::OS {
            "windows" => "Raivo.Archive_0.16.1_x64_en-US.msi",
            "macos" => "Raivo.Archive_0.16.1_aarch64.dmg",
            _ => "Raivo.Archive_0.16.1_amd64.AppImage",
        };
        let base_check = UpdateCheckResult {
            current_version: "0.16.0".into(),
            latest_version: "0.16.1".into(),
            latest_tag: "v0.16.1".into(),
            update_available: true,
            release_url: "https://github.com/Raviolli1/Raivo-Archive/releases/tag/v0.16.1".into(),
            release_notes: String::new(),
            published_at: None,
            installer_asset_name: Some(os_asset_name.into()),
            installer_download_url: Some(format!(
                "https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.16.1/{os_asset_name}"
            )),
            installer_size_bytes: Some(128),
            checksums_url: Some(
                "https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.16.1/SHA256SUMS.txt"
                    .into(),
            ),
            direct_install_supported: false,
            checked_at: 0,
        };

        // 1. Missing checksums_url MUST fail closed (never silently skip SHA-256 verification).
        let mut no_sums = base_check.clone();
        no_sums.checksums_url = None;
        let err = download_and_verify_update(&no_sums, tmp.path(), None, Duration::from_secs(2))
            .unwrap_err();
        assert!(err.to_string().contains("SHA256SUMS.txt"));

        // 2. Arbitrary attacker download URL MUST be rejected before any network call.
        let mut evil_url = base_check.clone();
        evil_url.installer_download_url = Some(format!("https://evil.invalid/{os_asset_name}"));
        let err = download_and_verify_update(&evil_url, tmp.path(), None, Duration::from_secs(2))
            .unwrap_err();
        assert!(err.to_string().contains("official GitHub Releases"));

        for (target_os, asset) in [
            ("windows", "Raivo.Archive_0.16.1_x64_en-US.msi"),
            ("macos", "Raivo.Archive_0.16.1_aarch64.dmg"),
            ("linux", "Raivo.Archive_0.16.1_amd64.AppImage"),
        ] {
            let mut target_evil = base_check.clone();
            target_evil.installer_asset_name = Some(asset.into());
            target_evil.installer_download_url = Some(format!("https://evil.invalid/{asset}"));
            let err = download_and_verify_update_inner(
                &target_evil,
                tmp.path(),
                None,
                Duration::from_secs(2),
                target_os,
                false,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("official GitHub Releases"),
                "expected GitHub Releases rejection for {target_os}/{asset}, got: {err}"
            );
        }

        // 3. Loopback HTTP URL MUST be rejected in the public production entry point.
        let mut local_http = base_check.clone();
        local_http.installer_download_url = Some(format!("http://127.0.0.1:9/{os_asset_name}"));
        assert!(
            download_and_verify_update(&local_http, tmp.path(), None, Duration::from_secs(2))
                .is_err()
        );

        // 4. Dot-segment filename ("..") or script extension MUST be rejected.
        let mut dotdot = base_check.clone();
        dotdot.installer_asset_name = Some("..".into());
        assert!(
            download_and_verify_update(&dotdot, tmp.path(), None, Duration::from_secs(2)).is_err()
        );

        let mut mac_script = base_check;
        mac_script.installer_asset_name = Some("evil.command".into());
        assert!(download_and_verify_update_inner(
            &mac_script,
            tmp.path(),
            None,
            Duration::from_secs(2),
            "macos",
            false
        )
        .is_err());
    }

    #[test]
    fn staged_installer_validation_enforces_checksum_containment_non_symlink_and_os_ext() {
        let tmp = tempdir().unwrap();
        let updates_dir = tmp.path().join("updates");
        fs::create_dir_all(&updates_dir).unwrap();

        let good_msi = updates_dir.join("Raivo.Archive_0.16.1_x64_en-US.msi");
        let good_dmg = updates_dir.join("Raivo.Archive_0.16.1_aarch64.dmg");
        let evil_cmd = updates_dir.join("evil.command");
        let outside_msi = tmp.path().join("outside.msi");
        fs::write(&good_msi, b"msi").unwrap();
        fs::write(&good_dmg, b"dmg").unwrap();
        fs::write(&evil_cmd, b"#!/bin/sh\nid\n").unwrap();
        fs::write(&outside_msi, b"msi").unwrap();

        assert!(validate_staged_installer_for_os(&good_msi, &updates_dir, true, "windows").is_ok());
        assert!(validate_staged_installer_for_os(&good_dmg, &updates_dir, true, "macos").is_ok());
        // Must reject unverified
        assert!(validate_staged_installer_for_os(&good_msi, &updates_dir, false, "windows").is_err());
        // Must reject macOS .command and wrong-OS .msi on macOS
        assert!(validate_staged_installer_for_os(&evil_cmd, &updates_dir, true, "macos").is_err());
        assert!(validate_staged_installer_for_os(&good_msi, &updates_dir, true, "macos").is_err());
        // Must reject file outside updates_dir
        assert!(
            validate_staged_installer_for_os(&outside_msi, &updates_dir, true, "windows").is_err()
        );

        #[cfg(unix)]
        {
            let link_dmg = updates_dir.join("link.dmg");
            std::os::unix::fs::symlink(&good_dmg, &link_dmg).unwrap();
            assert!(
                validate_staged_installer_for_os(&link_dmg, &updates_dir, true, "macos").is_err()
            );
        }
    }

    #[test]
    fn check_and_download_update_verifies_sha256_and_rejects_tampered_and_untrusted_redirects() {
        let tmp = tempdir().unwrap();
        let msi_bytes = b"fake-msi-installer-payload-v0.4.0".to_vec();
        let good_sha = hex::encode(Sha256::digest(&msi_bytes));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let release_json = serde_json::json!({
            "tag_name": "v0.4.0",
            "html_url": "https://github.com/Raviolli1/Raivo-Archive/releases/tag/v0.4.0",
            "body": "### Highlights\n- In-app updater\n- Custom books storage directory",
            "published_at": "2026-12-20T19:00:00Z",
            "assets": [
                {
                    "name": "Raivo.Archive_0.4.0_x64_en-US.msi",
                    "browser_download_url": format!("http://{addr}/Raivo.Archive_0.4.0_x64_en-US.msi"),
                    "size": msi_bytes.len()
                },
                {
                    "name": "Raivo.Archive_0.4.0_aarch64.dmg",
                    "browser_download_url": format!("http://{addr}/Raivo.Archive_0.4.0_aarch64.dmg"),
                    "size": msi_bytes.len()
                },
                {
                    "name": "Raivo.Archive_0.4.0_x64.dmg",
                    "browser_download_url": format!("http://{addr}/Raivo.Archive_0.4.0_x64.dmg"),
                    "size": msi_bytes.len()
                },
                {
                    "name": "Raivo.Archive_0.4.0_amd64.AppImage",
                    "browser_download_url": format!("http://{addr}/Raivo.Archive_0.4.0_amd64.AppImage"),
                    "size": msi_bytes.len()
                },
                {
                    "name": "Raivo.Archive_0.4.0_aarch64.AppImage",
                    "browser_download_url": format!("http://{addr}/Raivo.Archive_0.4.0_aarch64.AppImage"),
                    "size": msi_bytes.len()
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": format!("http://{addr}/SHA256SUMS.txt"),
                    "size": 400
                }
            ]
        })
        .to_string();

        let sums_good = format!(
            "{good_sha}  Raivo Archive_0.4.0_x64_en-US.msi\n\
             {good_sha}  Raivo.Archive_0.4.0_aarch64.dmg\n\
             {good_sha}  Raivo.Archive_0.4.0_x64.dmg\n\
             {good_sha}  Raivo.Archive_0.4.0_amd64.AppImage\n\
             {good_sha}  Raivo.Archive_0.4.0_aarch64.AppImage\n"
        );
        let bad_sha = "0".repeat(64);
        let sums_bad = format!(
            "{bad_sha}  Raivo Archive_0.4.0_x64_en-US.msi\n\
             {bad_sha}  Raivo.Archive_0.4.0_aarch64.dmg\n\
             {bad_sha}  Raivo.Archive_0.4.0_x64.dmg\n\
             {bad_sha}  Raivo.Archive_0.4.0_amd64.AppImage\n\
             {bad_sha}  Raivo.Archive_0.4.0_aarch64.AppImage\n"
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let msi_clone = msi_bytes.clone();

        let server = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            if path == "/redirect-evil" {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 302 Found\r\nLocation: https://evil.example.invalid/payload.msi\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            }
                            let body: Vec<u8> = match path {
                                "/latest" => release_json.as_bytes().to_vec(),
                                "/Raivo.Archive_0.4.0_x64_en-US.msi"
                                | "/Raivo.Archive_0.4.0_aarch64.dmg"
                                | "/Raivo.Archive_0.4.0_x64.dmg"
                                | "/Raivo.Archive_0.4.0_amd64.AppImage"
                                | "/Raivo.Archive_0.4.0_aarch64.AppImage" => msi_clone.clone(),
                                "/SHA256SUMS.txt" => sums_good.as_bytes().to_vec(),
                                "/SHA256SUMS_bad.txt" => sums_bad.as_bytes().to_vec(),
                                _ => {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                    continue;
                                }
                            };
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(&body);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let expected_asset = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("windows", _) => "Raivo.Archive_0.4.0_x64_en-US.msi",
            ("macos", "aarch64") => "Raivo.Archive_0.4.0_aarch64.dmg",
            ("macos", _) => "Raivo.Archive_0.4.0_x64.dmg",
            (_, "aarch64") => "Raivo.Archive_0.4.0_aarch64.AppImage",
            _ => "Raivo.Archive_0.4.0_amd64.AppImage",
        };

        let check = check_latest_github_release_inner(
            "0.3.0",
            &format!("http://{addr}/latest"),
            None,
            Duration::from_secs(5),
            true,
        )
        .unwrap();
        assert!(check.update_available);
        assert_eq!(check.latest_version, "0.4.0");
        assert_eq!(check.installer_asset_name.as_deref(), Some(expected_asset));

        let dl = download_and_verify_update_inner(
            &check,
            &tmp.path().join("updates"),
            None,
            Duration::from_secs(5),
            std::env::consts::OS,
            true,
        )
        .unwrap();
        assert!(dl.checksum_verified);
        assert_eq!(dl.sha256_hex, good_sha);
        assert_eq!(fs::read(&dl.installer_path).unwrap(), msi_bytes);

        // Tampered checksum MUST be rejected cleanly
        let mut bad_check = check.clone();
        bad_check.checksums_url = Some(format!("http://{addr}/SHA256SUMS_bad.txt"));
        let err = download_and_verify_update_inner(
            &bad_check,
            &tmp.path().join("updates_bad"),
            None,
            Duration::from_secs(5),
            std::env::consts::OS,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 verification failed"));

        // Redirect to an untrusted external origin MUST be blocked by redirect policy
        let mut evil_redir = check;
        evil_redir.installer_download_url = Some(format!("http://{addr}/redirect-evil"));
        let err = download_and_verify_update_inner(
            &evil_redir,
            &tmp.path().join("updates_redir"),
            None,
            Duration::from_secs(5),
            std::env::consts::OS,
            true,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("untrusted origin")
                || err.to_string().contains("update HTTP request failed"),
            "unexpected redirect error: {err}"
        );

        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn select_platform_asset_matches_os_and_cpu_architecture() {
        let mk = |name: &str| GithubReleaseAsset {
            name: name.to_owned(),
            browser_download_url: format!(
                "https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.9.0/{name}"
            ),
            size: 1024,
        };
        let assets = vec![
            mk("Raivo.Archive_0.9.0_x64_en-US.msi"),
            mk("Raivo.Archive_0.9.0_x64.dmg"),
            mk("Raivo.Archive_0.9.0_aarch64.dmg"),
            mk("Raivo.Archive_0.9.0_amd64.AppImage"),
            mk("Raivo.Archive_0.9.0_amd64.deb"),
            mk("Raivo.Archive_0.9.0_x86_64.flatpak"),
            mk("SHA256SUMS.txt"),
        ];

        assert_eq!(
            select_platform_asset_for(&assets, "windows", "x86_64").map(|a| a.name.as_str()),
            Some("Raivo.Archive_0.9.0_x64_en-US.msi")
        );
        assert_eq!(
            select_platform_asset_for(&assets, "macos", "aarch64").map(|a| a.name.as_str()),
            Some("Raivo.Archive_0.9.0_aarch64.dmg")
        );
        assert_eq!(
            select_platform_asset_for(&assets, "macos", "x86_64").map(|a| a.name.as_str()),
            Some("Raivo.Archive_0.9.0_x64.dmg")
        );
        assert_eq!(
            select_platform_asset_for(&assets, "linux", "x86_64").map(|a| a.name.as_str()),
            Some("Raivo.Archive_0.9.0_amd64.AppImage")
        );

        let flatpak_only = vec![mk("Raivo.Archive_0.9.0_x86_64.flatpak")];
        assert_eq!(
            select_platform_asset_for(&flatpak_only, "linux", "x86_64").map(|a| a.name.as_str()),
            Some("Raivo.Archive_0.9.0_x86_64.flatpak")
        );

        // Disallowed executable extensions must never be selected
        let exe_only = vec![mk("Raivo.Archive_0.9.0_x64.exe")];
        assert!(select_platform_asset_for(&exe_only, "windows", "x86_64").is_none());
    }
}
