//! Shared HTTP reverse-proxy authentication & URL credential utilities for seedbox clients
//! (`reader-core` Seedbox Mode and `pin-daemon` `QbittorrentDriver`).
//!
//! Supports:
//! - Safe URL credential extraction (`https://proxyuser:proxypass@host`), stripping `userinfo@`
//!   before building `Origin`, `Referer`, UI views, status snapshots, or error messages.
//! - HTTP Basic Authentication (`Authorization: Basic ...`).
//! - RFC 2617 / RFC 7616 HTTP Digest Authentication (`MD5`, `MD5-sess`, `SHA-256`, `SHA-256-sess`,
//!   `qop=auth`, `opaque`, and `stale=true` nonce renewal) — used by Nginx/Apache reverse proxies
//!   on RapidSeedbox, Swizzin, QuickBox, Ultra.cc, and shared seedboxes.

use base64::Engine as _;
use md5::{Digest as _, Md5};
use reqwest::header::{HeaderMap, WWW_AUTHENTICATE};
use sha2::Sha256;

/// Pure-ASCII RFC 3986 userinfo sentinel used when redacting embedded URL passwords in UI views.
pub const REDACTED_URL_PASSWORD_SENTINEL: &str = "***";

/// Result of splitting optional embedded `user:pass@` credentials out of an HTTP(S) URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitUrl {
    /// Normalized URL with any embedded `user:pass@` stripped and trailing slashes trimmed.
    pub clean_url: String,
    /// Decoded `(username, password)` extracted from the URL authority, if present.
    pub credentials: Option<(String, String)>,
}

/// Splits optional `user:pass@` credentials out of `raw_url` and returns a clean URL without
/// embedded secrets alongside the percent-decoded `(username, password)` pair.
pub fn split_url_credentials(raw_url: &str) -> SplitUrl {
    let trimmed = raw_url.trim().trim_end_matches('/');
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return SplitUrl {
            clean_url: trimmed.to_owned(),
            credentials: None,
        };
    };

    let split_idx = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..split_idx];
    let tail = &rest[split_idx..];

    // Use `rsplit_once('@')` so unencoded `@` inside passwords still splits cleanly before the host.
    let Some((userinfo, host_port)) = authority.rsplit_once('@') else {
        return SplitUrl {
            clean_url: trimmed.to_owned(),
            credentials: None,
        };
    };
    if host_port.is_empty() {
        return SplitUrl {
            clean_url: trimmed.to_owned(),
            credentials: None,
        };
    }

    let (raw_user, raw_pass) = match userinfo.split_once(':') {
        Some((u, p)) => (u, p),
        None => (userinfo, ""),
    };
    let clean_url = format!("{scheme}://{host_port}{tail}")
        .trim_end_matches('/')
        .to_owned();
    SplitUrl {
        clean_url,
        credentials: Some((percent_decode(raw_user), percent_decode(raw_pass))),
    }
}

/// Redacts any embedded URL password (`https://user:secret@host` -> `https://user:***@host`)
/// so plaintext passwords never leak into UI projections, logs, or status snapshots.
pub fn redact_url_credentials(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return trimmed.to_owned();
    };
    let split_idx = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..split_idx];
    let tail = &rest[split_idx..];
    let Some((userinfo, host_port)) = authority.rsplit_once('@') else {
        return trimmed.to_owned();
    };
    if host_port.is_empty() {
        return trimmed.to_owned();
    }
    match userinfo.split_once(':') {
        Some((raw_user, raw_pass)) if !raw_pass.is_empty() => {
            format!("{scheme}://{raw_user}:{REDACTED_URL_PASSWORD_SENTINEL}@{host_port}{tail}")
        }
        _ => trimmed.to_owned(),
    }
}

/// If `incoming_url` contains the redacted password sentinel (`***`) for the same host and
/// username as `previous_url`, preserves the previously saved embedded URL password.
pub fn restore_redacted_url_password(incoming_url: &str, previous_url: &str) -> String {
    let inc = split_url_credentials(incoming_url);
    let Some((ref inc_user, ref inc_pass)) = inc.credentials else {
        return incoming_url.to_owned();
    };
    if inc_pass != REDACTED_URL_PASSWORD_SENTINEL {
        return incoming_url.to_owned();
    }
    let prev = split_url_credentials(previous_url);
    if let Some((ref prev_user, ref prev_pass)) = prev.credentials {
        if inc.clean_url.eq_ignore_ascii_case(&prev.clean_url)
            && inc_user == prev_user
            && !prev_pass.is_empty()
        {
            return previous_url.trim().trim_end_matches('/').to_owned();
        }
    }
    incoming_url.to_owned()
}

/// Extracts `scheme://host[:port]` from an HTTP(S) URL, stripping any path and embedded credentials.
pub fn extract_clean_origin(url: &str) -> Option<String> {
    let clean = split_url_credentials(url).clean_url;
    let (scheme, rest) = clean.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// Extracts the RFC 7616 `digest-uri` (request path + optional query) from a full URL.
pub fn extract_request_uri(full_url: &str) -> String {
    let Some((_, rest)) = full_url.split_once("://") else {
        return if full_url.starts_with('/') {
            full_url.to_owned()
        } else {
            format!("/{full_url}")
        };
    };
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    match without_fragment.find('/') {
        Some(idx) => without_fragment[idx..].to_owned(),
        None => "/".to_owned(),
    }
}

/// Checks if a `3xx` `Location` header is a pure `http://` -> `https://` upgrade for the exact
/// same host and request path so `POST` requests can retry cleanly without dropping their body.
pub fn same_host_https_upgrade_base(clean_base_url: &str, request_suffix: &str, location: &str) -> Option<String> {
    let rest_http = clean_base_url.strip_prefix("http://")?;
    let expected_https_full = format!("https://{rest_http}{request_suffix}");
    let loc_trimmed = location.trim();
    if loc_trimmed.eq_ignore_ascii_case(&expected_https_full) {
        return Some(format!("https://{rest_http}"));
    }
    None
}

/// Builds an HTTP `Authorization: Basic ...` header value.
pub fn basic_auth_header(username: &str, password: &str) -> String {
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    format!("Basic {token}")
}

/// Supported HTTP Digest hash algorithms (RFC 2617 & RFC 7616).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestAlgorithm {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

impl DigestAlgorithm {
    fn parse(raw: Option<&str>) -> Option<Self> {
        let norm = raw.unwrap_or("MD5").trim().to_ascii_uppercase();
        match norm.as_str() {
            "" | "MD5" => Some(Self::Md5),
            "MD5-SESS" => Some(Self::Md5Sess),
            "SHA-256" | "SHA256" => Some(Self::Sha256),
            "SHA-256-SESS" | "SHA256-SESS" => Some(Self::Sha256Sess),
            _ => None,
        }
    }

    fn as_header_token(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    fn is_sess(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }

    fn hash_hex(self, input: &str) -> String {
        match self {
            Self::Md5 | Self::Md5Sess => {
                let digest = Md5::digest(input.as_bytes());
                hex::encode(digest)
            }
            Self::Sha256 | Self::Sha256Sess => {
                let digest = Sha256::digest(input.as_bytes());
                hex::encode(digest)
            }
        }
    }
}

/// Parsed HTTP `WWW-Authenticate: Digest ...` challenge parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub opaque: Option<String>,
    pub qop: Option<String>,
    pub algorithm: DigestAlgorithm,
    pub stale: bool,
}

impl DigestChallenge {
    /// Computes an RFC 2617 / RFC 7616 `Authorization: Digest ...` header for `(method, uri)`.
    pub fn authorize(
        &self,
        method: &str,
        uri: &str,
        username: &str,
        password: &str,
        nc: u32,
    ) -> String {
        let cnonce = random_cnonce();
        self.authorize_with_cnonce(method, uri, username, password, nc, &cnonce)
    }

    pub(crate) fn authorize_with_cnonce(
        &self,
        method: &str,
        uri: &str,
        username: &str,
        password: &str,
        nc: u32,
        cnonce: &str,
    ) -> String {
        let base_ha1 = self
            .algorithm
            .hash_hex(&format!("{username}:{}:{password}", self.realm));
        let ha1 = if self.algorithm.is_sess() {
            self.algorithm
                .hash_hex(&format!("{base_ha1}:{}:{cnonce}", self.nonce))
        } else {
            base_ha1
        };
        let ha2 = self
            .algorithm
            .hash_hex(&format!("{}:{uri}", method.to_ascii_uppercase()));

        let nc_hex = format!("{nc:08x}");
        let response = if let Some(ref qop) = self.qop {
            self.algorithm.hash_hex(&format!(
                "{ha1}:{}:{nc_hex}:{cnonce}:{qop}:{ha2}",
                self.nonce
            ))
        } else {
            self.algorithm.hash_hex(&format!("{ha1}:{}:{ha2}", self.nonce))
        };

        let mut parts = vec![
            format!("username=\"{}\"", escape_quoted(username)),
            format!("realm=\"{}\"", escape_quoted(&self.realm)),
            format!("nonce=\"{}\"", escape_quoted(&self.nonce)),
            format!("uri=\"{}\"", escape_quoted(uri)),
            format!("algorithm={}", self.algorithm.as_header_token()),
            format!("response=\"{response}\""),
        ];
        if let Some(ref qop) = self.qop {
            parts.push(format!("qop={qop}"));
            parts.push(format!("nc={nc_hex}"));
            parts.push(format!("cnonce=\"{}\"", escape_quoted(cnonce)));
        }
        if let Some(ref opaque) = self.opaque {
            parts.push(format!("opaque=\"{}\"", escape_quoted(opaque)));
        }
        format!("Digest {}", parts.join(", "))
    }
}

/// Parsed HTTP `WWW-Authenticate` challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WwwAuthChallenge {
    Basic { realm: Option<String> },
    Digest(DigestChallenge),
    Unsupported { scheme: String },
}

/// Outcome of handling an HTTP `401 Unauthorized` response in [`HttpProxyAuthSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyChallengeOutcome {
    /// Response had no `WWW-Authenticate` header (so the `401` came from the upstream app, not a proxy).
    NoProxyChallenge,
    /// Proxy auth challenge accepted; retry the request with the newly populated `Authorization` header.
    RetryWithAuth(&'static str),
    /// Proxy requires HTTP auth, but no username/password was supplied.
    MissingCredentials(&'static str),
    /// Proxy rejected the credentials we already attempted for this scheme.
    CredentialsRejected(&'static str),
    /// Proxy demanded an auth scheme other than Basic or supported Digest (e.g. `Bearer`, `NTLM`).
    UnsupportedScheme(String),
}

#[derive(Debug, Clone)]
enum ActiveProxyAuth {
    None,
    Basic(String),
    Digest {
        challenge: DigestChallenge,
        nc: u32,
    },
}

const MAX_STALE_DIGEST_RETRIES: u8 = 2;

/// Stateful HTTP reverse-proxy authentication manager supporting Basic and Digest Auth.
#[derive(Debug, Clone)]
pub struct HttpProxyAuthSession {
    username: String,
    password: String,
    active: ActiveProxyAuth,
    tried_basic: bool,
    tried_digest: bool,
    consecutive_stale_retries: u8,
}

impl HttpProxyAuthSession {
    /// Creates a new proxy-auth session.
    ///
    /// Set `preemptive_basic = true` when the caller explicitly embedded `user:pass@` in the URL
    /// or when talking to a client that always uses HTTP Basic Auth (like Transmission RPC).
    pub fn new(username: &str, password: &str, preemptive_basic: bool) -> Self {
        let has_creds = !username.is_empty() || !password.is_empty();
        let (active, tried_basic) = if preemptive_basic && has_creds {
            (
                ActiveProxyAuth::Basic(basic_auth_header(username, password)),
                true,
            )
        } else {
            (ActiveProxyAuth::None, false)
        };
        Self {
            username: username.to_owned(),
            password: password.to_owned(),
            active,
            tried_basic,
            tried_digest: false,
            consecutive_stale_retries: 0,
        }
    }

    /// Resets the consecutive stale-nonce retry budget after any non-401 response so long-lived
    /// sessions survive periodic server nonce expirations.
    pub fn note_auth_succeeded(&mut self) {
        self.consecutive_stale_retries = 0;
    }

    pub fn has_credentials(&self) -> bool {
        !self.username.is_empty() || !self.password.is_empty()
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.active, ActiveProxyAuth::None)
    }

    /// Returns the `Authorization` header to attach for `(method, full_url)`, advancing the Digest
    /// `nc` counter automatically when Digest Auth is active.
    pub fn authorization_header(&mut self, method: &str, full_url: &str) -> Option<String> {
        match &mut self.active {
            ActiveProxyAuth::None => None,
            ActiveProxyAuth::Basic(val) => Some(val.clone()),
            ActiveProxyAuth::Digest { challenge, nc } => {
                *nc = nc.saturating_add(1);
                let uri = extract_request_uri(full_url);
                Some(challenge.authorize(method, &uri, &self.username, &self.password, *nc))
            }
        }
    }

    /// Processes a `401 Unauthorized` response's `WWW-Authenticate` header(s).
    pub fn handle_401(&mut self, headers: &HeaderMap) -> ProxyChallengeOutcome {
        let challenges = parse_www_authenticate_headers(headers);
        if challenges.is_empty() {
            return ProxyChallengeOutcome::NoProxyChallenge;
        }

        // Prefer Digest over Basic when both are offered, unless Digest already failed or hit the
        // stale-nonce retry cap.
        let mut digest_opt: Option<DigestChallenge> = None;
        let mut has_basic = false;
        let mut first_unsupported: Option<String> = None;

        for ch in challenges {
            match ch {
                WwwAuthChallenge::Digest(d) if digest_opt.is_none() => digest_opt = Some(d),
                WwwAuthChallenge::Basic { .. } => has_basic = true,
                WwwAuthChallenge::Unsupported { scheme } if first_unsupported.is_none() => {
                    first_unsupported = Some(scheme);
                }
                _ => {}
            }
        }

        if let Some(digest) = digest_opt {
            if !self.has_credentials() {
                return ProxyChallengeOutcome::MissingCredentials("Digest");
            }
            if !self.tried_digest {
                self.tried_digest = true;
                self.consecutive_stale_retries = 0;
                self.active = ActiveProxyAuth::Digest {
                    challenge: digest,
                    nc: 0,
                };
                return ProxyChallengeOutcome::RetryWithAuth("Digest");
            }
            if digest.stale && self.consecutive_stale_retries < MAX_STALE_DIGEST_RETRIES {
                self.consecutive_stale_retries = self.consecutive_stale_retries.saturating_add(1);
                self.active = ActiveProxyAuth::Digest {
                    challenge: digest,
                    nc: 0,
                };
                return ProxyChallengeOutcome::RetryWithAuth("Digest");
            }
            if !has_basic {
                return ProxyChallengeOutcome::CredentialsRejected("Digest");
            }
        }

        if has_basic {
            if !self.has_credentials() {
                return ProxyChallengeOutcome::MissingCredentials("Basic");
            }
            if !self.tried_basic {
                self.tried_basic = true;
                self.active =
                    ActiveProxyAuth::Basic(basic_auth_header(&self.username, &self.password));
                return ProxyChallengeOutcome::RetryWithAuth("Basic");
            }
            return ProxyChallengeOutcome::CredentialsRejected("Basic");
        }

        if let Some(scheme) = first_unsupported {
            return ProxyChallengeOutcome::UnsupportedScheme(scheme);
        }

        ProxyChallengeOutcome::NoProxyChallenge
    }
}

/// Parses all `WWW-Authenticate` headers in a response into structured [`WwwAuthChallenge`] items.
pub fn parse_www_authenticate_headers(headers: &HeaderMap) -> Vec<WwwAuthChallenge> {
    let mut out = Vec::new();
    for val in headers.get_all(WWW_AUTHENTICATE) {
        if let Ok(raw) = val.to_str() {
            parse_www_authenticate_value(raw, &mut out);
        }
    }
    out
}

fn parse_www_authenticate_value(raw: &str, out: &mut Vec<WwwAuthChallenge>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }

    // Split multiple comma-separated challenges on a single header line (e.g.
    // `Basic realm="Box", Digest realm="Box", nonce="abc", qop="auth"`).
    let segments = split_challenge_segments(trimmed);
    for seg in segments {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let (scheme, rest) = match seg.find(|c: char| c.is_ascii_whitespace()) {
            Some(idx) => (&seg[..idx], seg[idx..].trim()),
            None => (seg, ""),
        };
        if scheme.eq_ignore_ascii_case("basic") {
            let params = parse_auth_params(rest);
            out.push(WwwAuthChallenge::Basic {
                realm: params.get("realm").cloned(),
            });
        } else if scheme.eq_ignore_ascii_case("digest") {
            let params = parse_auth_params(rest);
            let Some(realm) = params.get("realm").cloned() else {
                continue;
            };
            let Some(nonce) = params.get("nonce").cloned() else {
                continue;
            };
            let Some(algorithm) =
                DigestAlgorithm::parse(params.get("algorithm").map(String::as_str))
            else {
                out.push(WwwAuthChallenge::Unsupported {
                    scheme: format!(
                        "Digest ({})",
                        params
                            .get("algorithm")
                            .map(String::as_str)
                            .unwrap_or("unknown")
                    ),
                });
                continue;
            };
            let qop = params.get("qop").and_then(|raw_qop| {
                raw_qop
                    .split(',')
                    .map(str::trim)
                    .find(|tok| tok.eq_ignore_ascii_case("auth"))
                    .map(|_| "auth".to_owned())
            });
            // If server mandated a qop that does NOT include "auth" (e.g. only "auth-int"),
            // mark as unsupported instead of sending a broken digest.
            if params.get("qop").is_some_and(|s| !s.trim().is_empty()) && qop.is_none() {
                out.push(WwwAuthChallenge::Unsupported {
                    scheme: format!(
                        "Digest (qop={})",
                        params.get("qop").map(String::as_str).unwrap_or("")
                    ),
                });
                continue;
            }
            let stale = params
                .get("stale")
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"));
            out.push(WwwAuthChallenge::Digest(DigestChallenge {
                realm,
                nonce,
                opaque: params.get("opaque").cloned(),
                qop,
                algorithm,
                stale,
            }));
        } else if !scheme.is_empty() {
            out.push(WwwAuthChallenge::Unsupported {
                scheme: scheme.to_owned(),
            });
        }
    }
}

/// Splits a comma-separated `WWW-Authenticate` line into individual scheme challenges while
/// respecting quoted strings and distinguishing `key=value` params from a new `Scheme param=...`.
fn split_challenge_segments(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut segments = Vec::new();
    let mut start = 0usize;

    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quotes = true;
            i += 1;
            continue;
        }
        if b == b',' {
            // Look ahead past whitespace: if the next token is followed by whitespace (not `=`),
            // it's the start of a new auth scheme (e.g. `, Digest realm="..."`).
            let after = raw[i + 1..].trim_start();
            if starts_with_new_auth_scheme(after) {
                segments.push(raw[start..i].trim());
                start = i + 1;
            }
        }
        i += 1;
    }
    if start < raw.len() {
        segments.push(raw[start..].trim());
    }
    segments
}

fn starts_with_new_auth_scheme(s: &str) -> bool {
    let mut chars = s.chars().peekable();
    let mut tok_len = 0usize;
    while let Some(&c) = chars.peek() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
            tok_len += 1;
            chars.next();
        } else {
            break;
        }
    }
    if tok_len == 0 {
        return false;
    }
    match chars.peek() {
        None => true,
        Some(&c) if c.is_ascii_whitespace() => {
            // Ensure what follows whitespace isn't `=` (which would be `key = value`).
            let rest: String = chars.collect();
            !rest.trim_start().starts_with('=')
        }
        Some(&',') => true,
        _ => false,
    }
}

fn parse_auth_params(raw: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let bytes = raw.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }
        let key = raw[key_start..i].trim().to_ascii_lowercase();
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1; // skip opening quote
            let mut buf = String::new();
            let mut esc = false;
            while i < bytes.len() {
                let c = bytes[i] as char;
                i += 1;
                if esc {
                    buf.push(c);
                    esc = false;
                } else if c == '\\' {
                    esc = true;
                } else if c == '"' {
                    break;
                } else {
                    buf.push(c);
                }
            }
            buf
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            raw[val_start..i].trim().to_owned()
        };
        if !key.is_empty() {
            map.insert(key, val);
        }
    }
    map
}

/// Checks whether a response body looks like an HTML page (e.g. reverse-proxy landing page or SSO portal)
/// rather than a plain-text/JSON API response.
pub fn looks_like_html(body: &str) -> bool {
    let trimmed = body.trim_start();
    let prefix = trimmed.get(..64).unwrap_or(trimmed).to_ascii_lowercase();
    prefix.starts_with("<!doctype html")
        || prefix.starts_with("<html")
        || prefix.starts_with("<head")
        || prefix.contains("<title>")
}

/// Sanitizes an HTTP error response body into a concise single-line snippet for diagnostics.
pub fn concise_error_snippet(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() || looks_like_html(trimmed) {
        return None;
    }
    let single_line: String = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if single_line.is_empty() {
        return None;
    }
    let clipped: String = single_line.chars().take(120).collect();
    Some(clipped)
}

fn escape_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn random_cnonce() -> String {
    let mut rnd = [0u8; 8];
    if getrandom::fill(&mut rnd).is_err() {
        rnd = [0x72, 0x61, 0x69, 0x76, 0x6f, 0x30, 0x31, 0x36];
    }
    hex::encode(rnd)
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn splits_redacts_and_restores_url_credentials_including_at_in_password() {
        let raw = "https://proxy%20user:p@ss%3A123@qb-1-2-3-4.a.seedbox.vip/qbittorrent/";
        let split = split_url_credentials(raw);
        assert_eq!(
            split.clean_url,
            "https://qb-1-2-3-4.a.seedbox.vip/qbittorrent"
        );
        assert_eq!(
            split.credentials,
            Some(("proxy user".to_owned(), "p@ss:123".to_owned()))
        );
        assert_eq!(
            extract_clean_origin(raw).as_deref(),
            Some("https://qb-1-2-3-4.a.seedbox.vip")
        );

        let redacted = redact_url_credentials(raw);
        assert!(!redacted.contains("p@ss"));
        assert!(redacted.starts_with("https://proxy%20user:***@qb-1-2-3-4.a.seedbox.vip/qbittorrent"));

        let restored = restore_redacted_url_password(&redacted, raw);
        assert_eq!(
            restored,
            "https://proxy%20user:p@ss%3A123@qb-1-2-3-4.a.seedbox.vip/qbittorrent"
        );
    }

    #[test]
    fn rfc2617_digest_md5_test_vector_matches_spec() {
        // Classic RFC 2617 Section 3.5 test vector:
        // username="Mufasa", realm="testrealm@host.com", password="Circle Of Life",
        // nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", uri="/dir/index.html",
        // qop=auth, nc=00000001, cnonce="0a4f113b", opaque="5ccc069c403ebaf9f0171e9517f40e41"
        // Expected response: "6629fae49393a05397450978507c4ef1"
        let mut headers = HeaderMap::new();
        headers.insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static(
                "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
            ),
        );
        let parsed = parse_www_authenticate_headers(&headers);
        assert_eq!(parsed.len(), 1);
        let WwwAuthChallenge::Digest(ch) = &parsed[0] else {
            panic!("expected Digest challenge");
        };
        assert_eq!(ch.qop.as_deref(), Some("auth"));
        let auth = ch.authorize_with_cnonce(
            "GET",
            "/dir/index.html",
            "Mufasa",
            "Circle Of Life",
            1,
            "0a4f113b",
        );
        assert!(
            auth.contains("response=\"6629fae49393a05397450978507c4ef1\""),
            "unexpected Digest header: {auth}"
        );
        assert!(auth.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""));
    }

    #[test]
    fn parses_combined_basic_and_digest_challenges_and_handles_stale_nonce() {
        let mut headers = HeaderMap::new();
        headers.insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static(
                "Basic realm=\"Seedbox\", Digest realm=\"Seedbox\", nonce=\"n1\", algorithm=SHA-256, qop=\"auth\"",
            ),
        );
        let mut sess = HttpProxyAuthSession::new("user", "pass", false);
        assert_eq!(
            sess.handle_401(&headers),
            ProxyChallengeOutcome::RetryWithAuth("Digest")
        );
        let hdr = sess
            .authorization_header("POST", "https://qb.seedbox.vip/api/v2/auth/login")
            .unwrap();
        assert!(hdr.starts_with("Digest "));
        assert!(hdr.contains("algorithm=SHA-256"));
        assert!(hdr.contains("uri=\"/api/v2/auth/login\""));
        assert!(hdr.contains("nc=00000001"));

        // Stale nonce must allow seamless renewal instead of treating credentials as rejected.
        let mut stale_headers = HeaderMap::new();
        stale_headers.insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static(
                "Digest realm=\"Seedbox\", nonce=\"n2\", algorithm=SHA-256, qop=\"auth\", stale=true",
            ),
        );
        assert_eq!(
            sess.handle_401(&stale_headers),
            ProxyChallengeOutcome::RetryWithAuth("Digest")
        );
    }

    #[test]
    fn digest_rotating_nonces_do_not_spin_and_stale_retries_are_capped() {
        let make_hdr = |val: &'static str| {
            let mut h = HeaderMap::new();
            h.insert(WWW_AUTHENTICATE, HeaderValue::from_static(val));
            h
        };

        // 1. Non-stale rotating nonces must stop after the first Digest attempt.
        let mut sess = HttpProxyAuthSession::new("user", "wrong", false);
        assert_eq!(
            sess.handle_401(&make_hdr(
                "Digest realm=\"Box\", nonce=\"n1\", qop=\"auth\""
            )),
            ProxyChallengeOutcome::RetryWithAuth("Digest")
        );
        assert_eq!(
            sess.handle_401(&make_hdr(
                "Digest realm=\"Box\", nonce=\"n2\", qop=\"auth\""
            )),
            ProxyChallengeOutcome::CredentialsRejected("Digest")
        );

        // 2. Falls back to Basic when Digest fails and Basic is also offered.
        let mut sess_fb = HttpProxyAuthSession::new("user", "pass", false);
        assert_eq!(
            sess_fb.handle_401(&make_hdr(
                "Basic realm=\"Box\", Digest realm=\"Box\", nonce=\"n1\", qop=\"auth\""
            )),
            ProxyChallengeOutcome::RetryWithAuth("Digest")
        );
        assert_eq!(
            sess_fb.handle_401(&make_hdr(
                "Basic realm=\"Box\", Digest realm=\"Box\", nonce=\"n2\", qop=\"auth\""
            )),
            ProxyChallengeOutcome::RetryWithAuth("Basic")
        );
        assert_eq!(
            sess_fb.handle_401(&make_hdr(
                "Basic realm=\"Box\", Digest realm=\"Box\", nonce=\"n3\", qop=\"auth\""
            )),
            ProxyChallengeOutcome::CredentialsRejected("Basic")
        );

        // 3. Stale=true retries are capped at MAX_STALE_DIGEST_RETRIES and reset on success.
        let mut sess_stale = HttpProxyAuthSession::new("user", "pass", false);
        assert_eq!(
            sess_stale.handle_401(&make_hdr("Digest realm=\"Box\", nonce=\"s0\", qop=\"auth\"")),
            ProxyChallengeOutcome::RetryWithAuth("Digest")
        );
        for _ in 0..MAX_STALE_DIGEST_RETRIES {
            assert_eq!(
                sess_stale.handle_401(&make_hdr(
                    "Digest realm=\"Box\", nonce=\"s1\", qop=\"auth\", stale=true"
                )),
                ProxyChallengeOutcome::RetryWithAuth("Digest")
            );
        }
        assert_eq!(
            sess_stale.handle_401(&make_hdr(
                "Digest realm=\"Box\", nonce=\"s2\", qop=\"auth\", stale=true"
            )),
            ProxyChallengeOutcome::CredentialsRejected("Digest")
        );
        sess_stale.note_auth_succeeded();
        assert_eq!(
            sess_stale.handle_401(&make_hdr(
                "Digest realm=\"Box\", nonce=\"s3\", qop=\"auth\", stale=true"
            )),
            ProxyChallengeOutcome::RetryWithAuth("Digest")
        );
    }
}
