//! GitHub Releases update checker and SHA-256-verified installer downloader.
//!
//! Queries the public GitHub Releases API (`https://api.github.com/repos/Raviolli1/Raivo-Archive/releases/latest`),
//! compares semantic versions cleanly, honors the user's configured `PrivacyTransport` (fail-closed
//! under I2P SAM, `SOCKS5h` under Tor/SOCKS5), and cryptographically verifies downloaded installers
//! against the release's `SHA256SUMS.txt` before execution.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use manifest::fetch_url_bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::ReaderCoreError;

/// Default GitHub Releases API endpoint for Raivo Archive.
pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/Raviolli1/Raivo-Archive/releases/latest";
/// Public human-readable GitHub Releases page URL.
pub const DEFAULT_RELEASES_PAGE_URL: &str =
    "https://github.com/Raviolli1/Raivo-Archive/releases";

const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 256 * 1024;
const MAX_INSTALLER_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;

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
    /// True when this platform can directly download, verify, and launch the installer (Windows `.msi`).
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

/// Queries the GitHub Releases API (or custom mirror/test endpoint) and compares against `current_version`.
pub fn check_latest_github_release(
    current_version: &str,
    api_url: &str,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<UpdateCheckResult, ReaderCoreError> {
    let bytes = fetch_url_bytes(
        api_url,
        socks5_proxy,
        timeout,
        MAX_RELEASE_JSON_BYTES,
        Some("application/vnd.github+json"),
    )?;
    let release: GithubLatestRelease = serde_json::from_slice(&bytes)?;
    let latest_tag = release.tag_name.trim().to_owned();
    let latest_version = latest_tag
        .strip_prefix('v')
        .or_else(|| latest_tag.strip_prefix('V'))
        .unwrap_or(&latest_tag)
        .to_owned();

    let update_available = is_newer_version(current_version, &latest_version);
    let release_url = if release.html_url.trim().is_empty() {
        DEFAULT_RELEASES_PAGE_URL.to_owned()
    } else {
        release.html_url.trim().to_owned()
    };

    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|a| a.browser_download_url.clone());

    let preferred_asset = select_platform_asset(&release.assets);
    let direct_install_supported = preferred_asset
        .map(|a| {
            let lower = a.name.to_ascii_lowercase();
            (cfg!(target_os = "windows") && lower.ends_with(".msi"))
                || (cfg!(target_os = "macos") && lower.ends_with(".dmg"))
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
        "windows" => find_asset_with_ext(assets, ".msi", target_arch)
            .or_else(|| find_asset_with_ext(assets, ".exe", target_arch)),
        "macos" => find_asset_with_ext(assets, ".dmg", target_arch),
        _ => find_asset_with_ext(assets, ".appimage", target_arch)
            .or_else(|| find_asset_with_ext(assets, ".deb", target_arch))
            .or_else(|| find_asset_with_ext(assets, ".flatpak", target_arch))
            .or_else(|| find_asset_with_ext(assets, ".msi", target_arch)),
    }
}

fn select_platform_asset(assets: &[GithubReleaseAsset]) -> Option<&GithubReleaseAsset> {
    select_platform_asset_for(assets, std::env::consts::OS, std::env::consts::ARCH)
}

/// Downloads the release installer asset into `updates_dir` and strictly verifies its SHA-256
/// digest against `SHA256SUMS.txt` whenever a checksums asset is published on the release.
pub fn download_and_verify_update(
    check: &UpdateCheckResult,
    updates_dir: &Path,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<DownloadedUpdate, ReaderCoreError> {
    let download_url = check.installer_download_url.as_deref().ok_or_else(|| {
        ReaderCoreError::DownloadFailed(format!(
            "release {} does not contain a downloadable installer asset for this platform",
            check.latest_tag
        ))
    })?;
    let raw_name = check
        .installer_asset_name
        .as_deref()
        .unwrap_or("Raivo-Archive-update.msi");
    let safe_name: String = raw_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if safe_name.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "invalid installer asset filename".into(),
        ));
    }

    let bytes = fetch_url_bytes(
        download_url,
        socks5_proxy,
        timeout,
        MAX_INSTALLER_DOWNLOAD_BYTES,
        Some("application/octet-stream, */*;q=0.8"),
    )?;
    if bytes.is_empty() {
        return Err(ReaderCoreError::DownloadFailed(
            "downloaded update installer was empty".into(),
        ));
    }
    let actual_sha256 = hex::encode(Sha256::digest(&bytes));

    let mut checksum_verified = false;
    if let Some(ref sums_url) = check.checksums_url {
        let sums_bytes = fetch_url_bytes(
            sums_url,
            socks5_proxy,
            Duration::from_secs(20),
            MAX_CHECKSUM_BYTES,
            Some("text/plain, */*;q=0.8"),
        )?;
        let sums_text = String::from_utf8_lossy(&sums_bytes);
        let expected = parse_sha256sums(&sums_text, raw_name).ok_or_else(|| {
            ReaderCoreError::DownloadFailed(format!(
                "SHA256SUMS.txt did not contain a checksum entry for '{raw_name}'"
            ))
        })?;
        if !actual_sha256.eq_ignore_ascii_case(&expected) {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "installer SHA-256 verification failed: expected {expected}, got {actual_sha256}"
            )));
        }
        checksum_verified = true;
    }

    fs::create_dir_all(updates_dir)?;
    let dest_path = updates_dir.join(&safe_name);
    let tmp_path = updates_dir.join(format!("{safe_name}.tmp"));
    fs::write(&tmp_path, &bytes)?;
    fs::rename(&tmp_path, &dest_path)?;

    Ok(DownloadedUpdate {
        version: check.latest_version.clone(),
        asset_name: safe_name,
        installer_path: dest_path,
        sha256_hex: actual_sha256,
        checksum_verified,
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
    fn check_and_download_update_verifies_sha256_and_rejects_tampered_installer() {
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

        let check = check_latest_github_release(
            "0.3.0",
            &format!("http://{addr}/latest"),
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(check.update_available);
        assert_eq!(check.latest_version, "0.4.0");
        assert_eq!(check.installer_asset_name.as_deref(), Some(expected_asset));

        let dl = download_and_verify_update(
            &check,
            &tmp.path().join("updates"),
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(dl.checksum_verified);
        assert_eq!(dl.sha256_hex, good_sha);
        assert_eq!(fs::read(&dl.installer_path).unwrap(), msi_bytes);

        // Tampered checksum MUST be rejected cleanly
        let mut bad_check = check.clone();
        bad_check.checksums_url = Some(format!("http://{addr}/SHA256SUMS_bad.txt"));
        let err = download_and_verify_update(
            &bad_check,
            &tmp.path().join("updates_bad"),
            None,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 verification failed"));

        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn select_platform_asset_matches_os_and_cpu_architecture() {
        let mk = |name: &str| GithubReleaseAsset {
            name: name.to_owned(),
            browser_download_url: format!("https://example.invalid/{name}"),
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
    }
}
