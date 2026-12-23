//! Privacy-preserving seeding transports and strict fail-closed kill-switch supervision:
//! - Native **I2P SAM v3.1** TCP protocol client (`HELLO`, `DEST GENERATE`, `NAMING LOOKUP`)
//!   with `allow_i2p_mixed = false` and clearnet DHT/LSD/UPnP/NAT-PMP hard-disabled.
//! - **SOCKS5** proxy transport (RFC 1928 / RFC 1929) with remote hostname resolution
//!   (`proxy_hostnames = true`) and peer/tracker proxying enforced.
//! - **WireGuard / VPN network interface binding** (`listen_interfaces` + `outgoing_interfaces`)
//!   paired with OS-level interface liveness verification (`/sys/class/net/<iface>` on Linux).
//! - Fail-closed [`KillSwitchSupervisor`]: refuses to start if the anonymous transport is down,
//!   and immediately invokes `LibtorrentSession::pause()` if the tunnel/bridge drops at runtime.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use libtorrent_bridge::{
    default_session_config, loopback_dht_session_config, proxy_type, LibtorrentSession,
    SessionConfig,
};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::error::PinDaemonError;

/// Anonymity and routing transport mode for `library-pin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum PrivacyTransport {
    /// Native I2P SAM v3.1 bridge (`i2pd` or Java I2P, default `127.0.0.1:7656`).
    /// Hard-disables clearnet Mainline DHT, LSD, UPnP, NAT-PMP, and mixed clearnet peers.
    I2pSam {
        sam_host: String,
        sam_port: u16,
        #[serde(default = "default_i2p_tunnels")]
        inbound_quantity: i32,
        #[serde(default = "default_i2p_tunnels")]
        outbound_quantity: i32,
        #[serde(default = "default_i2p_hops")]
        inbound_length: i32,
        #[serde(default = "default_i2p_hops")]
        outbound_length: i32,
    },
    /// Strict SOCKS5 proxy (e.g. Tor or private VPN SOCKS5 endpoint) with remote DNS
    /// (`proxy_hostnames = true`) and clearnet local discovery disabled.
    Socks5 {
        host: String,
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
        /// Keep Mainline UDP DHT disabled by default because many SOCKS5 proxies omit UDP ASSOCIATE.
        #[serde(default)]
        enable_dht: bool,
    },
    /// Bind both incoming and outgoing sockets exclusively to a WireGuard / VPN interface (e.g. `wg0`).
    WireGuardInterface {
        interface: String,
        #[serde(default)]
        listen_port: u16,
        #[serde(default = "default_true")]
        enable_dht: bool,
    },
    /// Explicit clearnet / loopback mode (for institutional mirrors or local test meshes only;
    /// NEVER silently used as a fallback from anonymous transports).
    Clearnet {
        listen_interfaces: String,
        #[serde(default = "default_true")]
        enable_dht: bool,
        #[serde(default)]
        dht_loopback_mode: bool,
    },
}

fn default_i2p_tunnels() -> i32 {
    3
}

fn default_i2p_hops() -> i32 {
    3
}

fn default_true() -> bool {
    true
}

impl PrivacyTransport {
    pub fn i2p_default() -> Self {
        Self::I2pSam {
            sam_host: "127.0.0.1".to_owned(),
            sam_port: 7656,
            inbound_quantity: 3,
            outbound_quantity: 3,
            inbound_length: 3,
            outbound_length: 3,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::I2pSam { .. } => "i2p-sam-v3",
            Self::Socks5 { .. } => "socks5",
            Self::WireGuardInterface { .. } => "wireguard-interface",
            Self::Clearnet { .. } => "clearnet",
        }
    }

    /// Formats a `socks5h://` proxy URL preserving RFC 3986 percent-encoded credentials
    /// and bracketing raw IPv6 literals. Returns `None` for non-SOCKS5 transports.
    pub fn socks5h_proxy_url(&self) -> Option<String> {
        let Self::Socks5 {
            host,
            port,
            username,
            password,
            ..
        } = self
        else {
            return None;
        };
        let raw_host = host.trim();
        if raw_host.is_empty() {
            return None;
        }
        let host_fmt = if raw_host.contains(':') && !raw_host.starts_with('[') {
            format!("[{raw_host}]")
        } else {
            raw_host.to_owned()
        };
        let userinfo = match username.as_deref().filter(|u| !u.is_empty()) {
            Some(user) => {
                let enc_user = percent_encode_userinfo(user);
                match password.as_deref() {
                    Some(pass) if !pass.is_empty() => {
                        format!("{enc_user}:{}@", percent_encode_userinfo(pass))
                    }
                    _ => format!("{enc_user}@"),
                }
            }
            None => String::new(),
        };
        Some(format!("socks5h://{userinfo}{host_fmt}:{port}"))
    }

    /// Builds a hardened [`SessionConfig`] enforcing zero clearnet leaks for anonymous modes.
    pub fn to_session_config(
        &self,
        download_rate_limit: i32,
        upload_rate_limit: i32,
        dht_bootstrap_nodes: &str,
    ) -> SessionConfig {
        let mut cfg = match self {
            Self::Clearnet {
                dht_loopback_mode: true,
                ..
            } => loopback_dht_session_config(),
            _ => default_session_config(),
        };
        cfg.download_rate_limit = download_rate_limit;
        cfg.upload_rate_limit = upload_rate_limit;
        cfg.enable_lsd = false;
        cfg.enable_upnp = false;
        cfg.enable_natpmp = false;

        match self {
            Self::I2pSam {
                sam_host,
                sam_port,
                inbound_quantity,
                outbound_quantity,
                inbound_length,
                outbound_length,
            } => {
                // Hardened I2P-only isolation: zero clearnet UDP DHT, zero mixed peers, anonymous mode on.
                cfg.listen_interfaces = "127.0.0.1:0".to_owned();
                cfg.enable_dht = false;
                cfg.anonymous_mode = true;
                cfg.i2p_hostname = sam_host.clone();
                cfg.i2p_port = i32::from(*sam_port);
                cfg.i2p_inbound_quantity = *inbound_quantity;
                cfg.i2p_outbound_quantity = *outbound_quantity;
                cfg.i2p_inbound_length = *inbound_length;
                cfg.i2p_outbound_length = *outbound_length;
                cfg.user_agent = String::new();
            }
            Self::Socks5 {
                host,
                port,
                username,
                password,
                enable_dht,
            } => {
                cfg.listen_interfaces = "127.0.0.1:0".to_owned();
                cfg.enable_dht = *enable_dht;
                cfg.anonymous_mode = true;
                cfg.proxy_hostname = host.clone();
                cfg.proxy_port = *port;
                cfg.proxy_hostnames = true;
                cfg.proxy_peer_connections = true;
                cfg.proxy_tracker_connections = true;
                if let Some(ref user) = username {
                    cfg.proxy_type = proxy_type::SOCKS5_PW;
                    cfg.proxy_username = user.clone();
                    cfg.proxy_password = password.clone().unwrap_or_default();
                } else {
                    cfg.proxy_type = proxy_type::SOCKS5;
                }
                cfg.user_agent = String::new();
            }
            Self::WireGuardInterface {
                interface,
                listen_port,
                enable_dht,
            } => {
                cfg.listen_interfaces = format!("{interface}:{listen_port}");
                cfg.outgoing_interfaces = interface.clone();
                cfg.enable_dht = *enable_dht;
                cfg.anonymous_mode = true;
                if !dht_bootstrap_nodes.is_empty() {
                    cfg.dht_bootstrap_nodes = dht_bootstrap_nodes.to_owned();
                }
                cfg.user_agent = String::new();
            }
            Self::Clearnet {
                listen_interfaces,
                enable_dht,
                dht_loopback_mode,
            } => {
                cfg.listen_interfaces = listen_interfaces.clone();
                cfg.enable_dht = *enable_dht;
                cfg.dht_loopback_mode = *dht_loopback_mode;
                if !dht_bootstrap_nodes.is_empty() {
                    cfg.dht_bootstrap_nodes = dht_bootstrap_nodes.to_owned();
                }
            }
        }
        cfg
    }
}

/// Reply returned by an I2P SAM v3.1 `HELLO VERSION` handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamHelloReply {
    pub negotiated_version: String,
    pub raw_line: String,
}

/// Newly generated I2P Ed25519 (`SIGNATURE_TYPE=7`) destination keypair from SAM `DEST GENERATE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamDestination {
    pub pub_b64: String,
    pub priv_b64: String,
}

/// Native **I2P SAM v3.1** TCP protocol client for pre-flight health checks, destination generation,
/// and `.i2p` / `.b32.i2p` naming lookups.
pub struct I2pSamClient;

impl I2pSamClient {
    /// Connects to a SAM v3 bridge and performs `HELLO VERSION MIN=3.1 MAX=3.1`.
    pub fn hello(
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<SamHelloReply, PinDaemonError> {
        let reader = Self::connect_and_hello(host, port, timeout)?;
        let version = reader.negotiated_version.clone();
        let raw_line = reader.hello_raw.clone();
        Ok(SamHelloReply {
            negotiated_version: version,
            raw_line,
        })
    }

    /// Generates an I2P `EdDSA_SHA512_Ed25519` (`SIGNATURE_TYPE=7`) destination via SAM v3.1.
    pub fn generate_destination(
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<SamDestination, PinDaemonError> {
        let mut conn = Self::connect_and_hello(host, port, timeout)?;
        conn.send_line("DEST GENERATE SIGNATURE_TYPE=7")?;
        let line = conn.read_line()?;
        let (cmd, kv) = parse_sam_reply(&line)?;
        if cmd != "DEST REPLY" {
            return Err(PinDaemonError::I2pSam(format!(
                "unexpected SAM reply to DEST GENERATE: {line}"
            )));
        }
        let pub_b64 = kv
            .get("PUB")
            .cloned()
            .ok_or_else(|| PinDaemonError::I2pSam("DEST REPLY missing PUB field".into()))?;
        let priv_b64 = kv
            .get("PRIV")
            .cloned()
            .ok_or_else(|| PinDaemonError::I2pSam("DEST REPLY missing PRIV field".into()))?;
        Ok(SamDestination { pub_b64, priv_b64 })
    }

    /// Resolves an I2P hostname (e.g. `ME` or `*.b32.i2p`) via SAM `NAMING LOOKUP`.
    pub fn naming_lookup(
        host: &str,
        port: u16,
        name: &str,
        timeout: Duration,
    ) -> Result<String, PinDaemonError> {
        validate_sam_lookup_name(name)?;
        let mut conn = Self::connect_and_hello(host, port, timeout)?;
        conn.send_line(&format!("NAMING LOOKUP NAME={name}"))?;
        let line = conn.read_line()?;
        let (cmd, kv) = parse_sam_reply(&line)?;
        if cmd != "NAMING REPLY" {
            return Err(PinDaemonError::I2pSam(format!(
                "unexpected SAM reply to NAMING LOOKUP: {line}"
            )));
        }
        let result = kv.get("RESULT").map(String::as_str).unwrap_or("");
        if result != "OK" {
            return Err(PinDaemonError::I2pSam(format!(
                "NAMING LOOKUP failed for '{name}': RESULT={result} ({line})"
            )));
        }
        kv.get("VALUE")
            .cloned()
            .ok_or_else(|| PinDaemonError::I2pSam("NAMING REPLY missing VALUE field".into()))
    }

    fn connect_and_hello(
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<SamConn, PinDaemonError> {
        let stream = connect_tcp_with_timeout(host, port, timeout).map_err(|e| {
            PinDaemonError::I2pSam(format!("failed to connect to SAM bridge {host}:{port}: {e}"))
        })?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let mut conn = SamConn {
            reader: BufReader::new(stream),
            negotiated_version: String::new(),
            hello_raw: String::new(),
        };
        conn.send_line("HELLO VERSION MIN=3.1 MAX=3.1")?;
        let line = conn.read_line()?;
        let (cmd, kv) = parse_sam_reply(&line)?;
        if cmd != "HELLO REPLY" {
            return Err(PinDaemonError::I2pSam(format!(
                "unexpected SAM HELLO reply: {line}"
            )));
        }
        let result = kv.get("RESULT").map(String::as_str).unwrap_or("");
        if result != "OK" {
            return Err(PinDaemonError::I2pSam(format!(
                "SAM bridge rejected HELLO (RESULT={result}): {line}"
            )));
        }
        conn.negotiated_version = kv
            .get("VERSION")
            .cloned()
            .unwrap_or_else(|| "3.1".to_owned());
        conn.hello_raw = line;
        Ok(conn)
    }
}

const MAX_SAM_LINE_BYTES: usize = 64 * 1024;

fn validate_sam_lookup_name(name: &str) -> Result<(), PinDaemonError> {
    if name.is_empty()
        || name.len() > 512
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(PinDaemonError::InvalidConfig(
            "invalid I2P SAM lookup name (allowed: 1..=512 bytes of A-Z, a-z, 0-9, '.', '-', '_')"
                .into(),
        ));
    }
    Ok(())
}

fn percent_encode_userinfo(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            let hex = b"0123456789ABCDEF";
            out.push(hex[(b >> 4) as usize] as char);
            out.push(hex[(b & 0x0f) as usize] as char);
        }
    }
    out
}

struct SamConn {
    reader: BufReader<TcpStream>,
    negotiated_version: String,
    hello_raw: String,
}

impl SamConn {
    fn send_line(&mut self, line: &str) -> Result<(), PinDaemonError> {
        if line.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
            return Err(PinDaemonError::InvalidConfig(
                "SAM protocol line must not contain CR, LF, or NUL".into(),
            ));
        }
        let s = self.reader.get_mut();
        s.write_all(line.as_bytes())?;
        s.write_all(b"\n")?;
        s.flush()?;
        Ok(())
    }

    fn read_line(&mut self) -> Result<String, PinDaemonError> {
        let mut line = String::new();
        let n = (&mut self.reader)
            .take((MAX_SAM_LINE_BYTES + 1) as u64)
            .read_line(&mut line)?;
        if n == 0 {
            return Err(PinDaemonError::I2pSam(
                "SAM bridge closed connection unexpectedly".into(),
            ));
        }
        if line.len() > MAX_SAM_LINE_BYTES {
            return Err(PinDaemonError::I2pSam(format!(
                "SAM bridge reply exceeded {MAX_SAM_LINE_BYTES}-byte limit"
            )));
        }
        Ok(line.trim_end_matches(&['\r', '\n'][..]).to_owned())
    }
}

fn parse_sam_reply(line: &str) -> Result<(String, HashMap<String, String>), PinDaemonError> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 2 {
        return Err(PinDaemonError::I2pSam(format!(
            "malformed SAM reply line: '{line}'"
        )));
    }
    let cmd = format!("{} {}", tokens[0], tokens[1]);
    let mut kv = HashMap::new();
    for tok in &tokens[2..] {
        if let Some((k, v)) = tok.split_once('=') {
            kv.insert(k.to_owned(), v.trim_matches('"').to_owned());
        }
    }
    Ok((cmd, kv))
}

/// Probes a SOCKS5 proxy (RFC 1928 / RFC 1929) to confirm it is live and accepts authentication
/// before starting torrent traffic.
pub fn probe_socks5(
    host: &str,
    port: u16,
    username: Option<&str>,
    password: Option<&str>,
    timeout: Duration,
) -> Result<String, PinDaemonError> {
    let mut stream = connect_tcp_with_timeout(host, port, timeout).map_err(|e| {
        PinDaemonError::PrivacyPreflightFailed(format!(
            "SOCKS5 proxy {host}:{port} unreachable: {e}"
        ))
    })?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let use_auth = username.is_some();
    if use_auth {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02])?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00])?;
    }
    let mut resp = [0u8; 2];
    stream.read_exact(&mut resp)?;
    if resp[0] != 0x05 {
        return Err(PinDaemonError::PrivacyPreflightFailed(format!(
            "SOCKS5 proxy {host}:{port} returned invalid version 0x{:02x}",
            resp[0]
        )));
    }
    match resp[1] {
        0x00 => Ok(format!("SOCKS5 {host}:{port} ready (no-auth)")),
        0x02 if use_auth => {
            let u = username.unwrap_or_default().as_bytes();
            let p = password.unwrap_or_default().as_bytes();
            if u.len() > 255 || p.len() > 255 {
                return Err(PinDaemonError::InvalidConfig(
                    "SOCKS5 username/password exceeds 255 bytes".into(),
                ));
            }
            let mut auth = Vec::with_capacity(3 + u.len() + p.len());
            auth.push(0x01); // RFC 1929 subnegotiation version
            auth.push(u.len() as u8);
            auth.extend_from_slice(u);
            auth.push(p.len() as u8);
            auth.extend_from_slice(p);
            stream.write_all(&auth)?;
            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp)?;
            if auth_resp[1] != 0x00 {
                return Err(PinDaemonError::PrivacyPreflightFailed(format!(
                    "SOCKS5 proxy {host}:{port} rejected credentials (status 0x{:02x})",
                    auth_resp[1]
                )));
            }
            Ok(format!("SOCKS5 {host}:{port} ready (authenticated)"))
        }
        method => Err(PinDaemonError::PrivacyPreflightFailed(format!(
            "SOCKS5 proxy {host}:{port} returned unacceptable auth method 0x{method:02x}"
        ))),
    }
}

/// Validates a network interface name across all platforms (rejecting empty, >64 bytes,
/// leading `-`, whitespace, `/`, `\`, `..`, and characters outside ASCII alnum + `._:-`).
pub(crate) fn validate_interface_name(interface: &str) -> Result<(), PinDaemonError> {
    if interface.is_empty()
        || interface.len() > 64
        || interface.starts_with('-')
        || interface.contains("..")
        || !interface
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(PinDaemonError::InvalidConfig(format!(
            "invalid network interface name '{interface}'"
        )));
    }
    Ok(())
}

/// Checks OS-level network interface liveness (WireGuard `wg0`, `tun0`, `lo`, etc.) via Linux sysfs.
///
/// Crucially, WireGuard (`wg0`) and loopback (`lo`) report `operstate = "unknown"` when UP,
/// so this probe validates BOTH `operstate == "up"` AND `operstate == "unknown"` with `IFF_UP` (`0x1`)
/// set in `/sys/class/net/<iface>/flags` — while rejecting `"down"`, `"notpresent"`, or missing interfaces.
#[cfg(target_os = "linux")]
pub fn probe_network_interface(interface: &str) -> Result<String, PinDaemonError> {
    probe_network_interface_in_sysfs(Path::new("/sys/class/net"), interface)
}

/// Parses BSD/macOS `ifconfig <iface>` output: requires the `UP` flag token inside `<...>` on
/// the first non-empty line and rejects `status: inactive` / `status: no carrier`.
#[cfg(any(all(unix, not(target_os = "linux")), test))]
pub(crate) fn parse_bsd_ifconfig_interface_up(stdout: &str) -> bool {
    let mut first_line_checked = false;
    let mut has_up_flag = false;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if !first_line_checked {
            first_line_checked = true;
            if let (Some(open), Some(close)) = (line.find('<'), line.find('>')) {
                if close > open {
                    let flags = &line[open + 1..close];
                    has_up_flag = flags
                        .split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("UP"));
                }
            }
            if !has_up_flag {
                return false;
            }
            continue;
        }
        let low = line.to_ascii_lowercase();
        if let Some(status) = low.strip_prefix("status:") {
            let st = status.trim();
            if st == "inactive" || st == "no carrier" {
                return false;
            }
        }
    }

    has_up_flag
}

/// Checks OS-level network interface liveness on macOS and BSD via `ifconfig <iface>`.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn probe_network_interface(interface: &str) -> Result<String, PinDaemonError> {
    validate_interface_name(interface)?;
    let output = std::process::Command::new("ifconfig")
        .arg(interface)
        .output()
        .map_err(|e| {
            PinDaemonError::PrivacyPreflightFailed(format!(
                "failed to query network interface '{interface}' via ifconfig: {e}"
            ))
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && parse_bsd_ifconfig_interface_up(&stdout) {
        Ok(format!("interface '{interface}' active (ifconfig UP)"))
    } else {
        Err(PinDaemonError::PrivacyPreflightFailed(format!(
            "network interface '{interface}' is not up (ifconfig)"
        )))
    }
}

/// Parses `netsh interface show interface` output (both detailed key-value and tabular formats)
/// without matching `"disconnected"` via substring `.contains("connected")`.
#[cfg(any(windows, test))]
pub(crate) fn parse_windows_netsh_interface_connected(stdout: &str) -> bool {
    let mut saw_connect_state = false;
    let mut connect_connected = false;
    let mut admin_disabled = false;

    for raw_line in stdout.lines() {
        let line = raw_line.trim().to_ascii_lowercase();
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if matches!(key, "administrative state" | "admin state") && val == "disabled" {
                admin_disabled = true;
            } else if matches!(key, "connect state" | "state") {
                saw_connect_state = true;
                connect_connected = val == "connected";
            }
        }
    }

    if saw_connect_state {
        return connect_connected && !admin_disabled;
    }

    // Fallback for tabular `netsh interface show interface` output:
    // Admin State    State          Type             Interface Name
    // Enabled        Connected      Dedicated        wg0
    for raw_line in stdout.lines() {
        let tokens: Vec<String> = raw_line
            .split_ascii_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .collect();
        if tokens.len() >= 2 && tokens[0] == "enabled" && tokens[1] == "connected" {
            return true;
        }
    }

    false
}

#[cfg(windows)]
pub fn probe_network_interface(interface: &str) -> Result<String, PinDaemonError> {
    validate_interface_name(interface)?;
    let output = std::process::Command::new("netsh")
        .args(["interface", "show", "interface", &format!("name={interface}")])
        .output()
        .map_err(|e| {
            PinDaemonError::PrivacyPreflightFailed(format!(
                "failed to query Windows interface '{interface}' via netsh: {e}"
            ))
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && parse_windows_netsh_interface_connected(&stdout) {
        Ok(format!("Windows interface '{interface}' connected"))
    } else {
        Err(PinDaemonError::PrivacyPreflightFailed(format!(
            "Windows network interface '{interface}' is not connected"
        )))
    }
}

pub(crate) fn probe_network_interface_in_sysfs(
    sysfs_net_root: &Path,
    interface: &str,
) -> Result<String, PinDaemonError> {
    validate_interface_name(interface)?;
    let iface_dir = sysfs_net_root.join(interface);
    if !iface_dir.exists() {
        return Err(PinDaemonError::PrivacyPreflightFailed(format!(
            "network interface '{interface}' does not exist in {}",
            sysfs_net_root.display()
        )));
    }
    let operstate = fs::read_to_string(iface_dir.join("operstate"))
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|_| "unknown".to_owned());

    let flags_raw = fs::read_to_string(iface_dir.join("flags"))
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "0x0".to_owned());
    let flags_val = u32::from_str_radix(flags_raw.trim_start_matches("0x"), 16).unwrap_or(0);
    let iff_up = (flags_val & 0x1) != 0;

    if operstate == "up" || (operstate == "unknown" && iff_up) {
        Ok(format!(
            "interface '{interface}' active (operstate={operstate}, flags={flags_raw})"
        ))
    } else {
        Err(PinDaemonError::PrivacyPreflightFailed(format!(
            "network interface '{interface}' is NOT up (operstate={operstate}, flags={flags_raw})"
        )))
    }
}

fn connect_tcp_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream, std::io::Error> {
    let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("no socket addresses resolved for {host}:{port}"),
        ));
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("TCP connect failed")))
}

/// Result of a transport pre-flight or live health probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivacyHealthStatus {
    pub transport: String,
    pub healthy: bool,
    pub detail: String,
}

/// Runtime action taken by [`KillSwitchSupervisor::enforce_live_health`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum KillSwitchDecision {
    Healthy { detail: String },
    Tripped { reason: String },
    Recovered { detail: String },
}

/// Fail-closed privacy & kill-switch supervisor guarding a [`LibtorrentSession`].
///
/// Guarantees:
/// 1. Refuses to initialize a session if the selected anonymous transport (I2P SAM v3 / SOCKS5 /
///    WireGuard interface) fails pre-flight verification — NEVER silently degrades to clearnet.
/// 2. Continuously checks transport liveness and `lt::i2p_alert` errors; if the tunnel drops,
///    immediately invokes `session.pause()` to halt all peer/DHT sockets.
pub struct KillSwitchSupervisor {
    transport: PrivacyTransport,
    probe_timeout: Duration,
    auto_resume: bool,
    tripped: AtomicBool,
    sysfs_net_root: std::path::PathBuf,
}

impl KillSwitchSupervisor {
    pub fn new(transport: PrivacyTransport, probe_timeout: Duration, auto_resume: bool) -> Self {
        Self {
            transport,
            probe_timeout,
            auto_resume,
            tripped: AtomicBool::new(false),
            sysfs_net_root: std::path::PathBuf::from("/sys/class/net"),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_sysfs_root(mut self, root: std::path::PathBuf) -> Self {
        self.sysfs_net_root = root;
        self
    }

    pub fn transport(&self) -> &PrivacyTransport {
        &self.transport
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::SeqCst)
    }

    /// Runs a strict fail-closed pre-flight check for the configured transport.
    pub fn preflight_check(&self) -> Result<PrivacyHealthStatus, PinDaemonError> {
        let detail = match &self.transport {
            PrivacyTransport::I2pSam {
                sam_host, sam_port, ..
            } => {
                let rep = I2pSamClient::hello(sam_host, *sam_port, self.probe_timeout)
                    .map_err(|e| PinDaemonError::PrivacyPreflightFailed(e.to_string()))?;
                format!(
                    "I2P SAM v{} bridge ready at {}:{}",
                    rep.negotiated_version, sam_host, sam_port
                )
            }
            PrivacyTransport::Socks5 {
                host,
                port,
                username,
                password,
                ..
            } => probe_socks5(
                host,
                *port,
                username.as_deref(),
                password.as_deref(),
                self.probe_timeout,
            )?,
            PrivacyTransport::WireGuardInterface { interface, .. } => {
                if self.sysfs_net_root == Path::new("/sys/class/net") {
                    probe_network_interface(interface)?
                } else {
                    probe_network_interface_in_sysfs(&self.sysfs_net_root, interface)?
                }
            }
            PrivacyTransport::Clearnet {
                listen_interfaces, ..
            } => format!("explicit clearnet/loopback mode on {listen_interfaces}"),
        };

        Ok(PrivacyHealthStatus {
            transport: self.transport.name().to_owned(),
            healthy: true,
            detail,
        })
    }

    /// Validates privacy pre-flight first (fail-closed!), then constructs a hardened [`SessionConfig`].
    pub fn build_verified_session_config(
        &self,
        download_rate_limit: i32,
        upload_rate_limit: i32,
        dht_bootstrap_nodes: &str,
    ) -> Result<(PrivacyHealthStatus, SessionConfig), PinDaemonError> {
        let status = self.preflight_check()?;
        let cfg = self.transport.to_session_config(
            download_rate_limit,
            upload_rate_limit,
            dht_bootstrap_nodes,
        );
        Ok((status, cfg))
    }

    /// Evaluates live transport health + `lt::i2p_alert` errors and pauses/resumes `session`
    /// atomically when the privacy tunnel drops or recovers.
    pub fn enforce_live_health(&self, session: &LibtorrentSession) -> KillSwitchDecision {
        let i2p_errs = session.pop_i2p_errors();
        if !i2p_errs.is_empty() && matches!(self.transport, PrivacyTransport::I2pSam { .. }) {
            let reason = format!("libtorrent I2P SAM alert(s): {}", i2p_errs.join("; "));
            error!(%reason, "tripping privacy kill-switch and pausing session");
            session.pause();
            self.tripped.store(true, Ordering::SeqCst);
            return KillSwitchDecision::Tripped { reason };
        }

        match self.preflight_check() {
            Ok(status) => {
                let was_tripped = self.tripped.swap(false, Ordering::SeqCst);
                if was_tripped && self.auto_resume {
                    info!(detail = %status.detail, "privacy transport recovered; resuming session");
                    session.resume();
                    KillSwitchDecision::Recovered {
                        detail: status.detail,
                    }
                } else if was_tripped {
                    // Auto-resume disabled: keep tripped & paused!
                    self.tripped.store(true, Ordering::SeqCst);
                    session.pause();
                    KillSwitchDecision::Tripped {
                        reason: "transport recovered but auto_resume is disabled".into(),
                    }
                } else {
                    KillSwitchDecision::Healthy {
                        detail: status.detail,
                    }
                }
            }
            Err(err) => {
                let reason = err.to_string();
                warn!(%reason, "privacy transport probe failed; tripping kill-switch");
                session.pause();
                self.tripped.store(true, Ordering::SeqCst);
                KillSwitchDecision::Tripped { reason }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libtorrent_bridge::loopback_session_config;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;
    use tempfile::tempdir;

    /// Spawns a real loopback I2P SAM v3.1 TCP bridge responder handling HELLO, DEST GENERATE,
    /// and NAMING LOOKUP, and returns `(port, shutdown_flag)`.
    fn spawn_local_sam_v3_server() -> (u16, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream);
                            loop {
                                let mut line = String::new();
                                match reader.read_line(&mut line) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        let trimmed = line.trim();
                                        let reply = if trimmed.starts_with("HELLO VERSION") {
                                            "HELLO REPLY RESULT=OK VERSION=3.1\n"
                                        } else if trimmed.starts_with("DEST GENERATE") {
                                            "DEST REPLY PUB=TESTPUBKEYB64== PRIV=TESTPRIVKEYB64==\n"
                                        } else if trimmed.starts_with("NAMING LOOKUP") {
                                            "NAMING REPLY RESULT=OK NAME=library.b32.i2p VALUE=TESTDESTB64==\n"
                                        } else {
                                            "HELLO REPLY RESULT=I2P_ERROR MESSAGE=unknown\n"
                                        };
                                        if reader.get_mut().write_all(reply.as_bytes()).is_err() {
                                            break;
                                        }
                                        let _ = reader.get_mut().flush();
                                    }
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        (port, stop)
    }

    #[test]
    fn i2p_sam_v3_client_handshake_dest_generate_and_fail_closed_kill_switch() {
        let (port, stop) = spawn_local_sam_v3_server();

        // 1. Live SAM v3.1 HELLO, DEST GENERATE, and NAMING LOOKUP
        let hello = I2pSamClient::hello("127.0.0.1", port, Duration::from_secs(2)).unwrap();
        assert_eq!(hello.negotiated_version, "3.1");

        let dest =
            I2pSamClient::generate_destination("127.0.0.1", port, Duration::from_secs(2)).unwrap();
        assert_eq!(dest.pub_b64, "TESTPUBKEYB64==");
        assert_eq!(dest.priv_b64, "TESTPRIVKEYB64==");

        let val = I2pSamClient::naming_lookup(
            "127.0.0.1",
            port,
            "library.b32.i2p",
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(val, "TESTDESTB64==");

        // 2. KillSwitchSupervisor builds hardened I2P-only SessionConfig (clearnet DHT disabled!)
        let transport = PrivacyTransport::I2pSam {
            sam_host: "127.0.0.1".into(),
            sam_port: port,
            inbound_quantity: 3,
            outbound_quantity: 3,
            inbound_length: 3,
            outbound_length: 3,
        };
        let sup = KillSwitchSupervisor::new(transport, Duration::from_secs(1), true);
        let (status, cfg) = sup.build_verified_session_config(0, 0, "").unwrap();
        assert!(status.healthy);
        assert!(!cfg.enable_dht, "I2P mode MUST disable clearnet DHT");
        assert!(cfg.anonymous_mode);
        assert_eq!(cfg.i2p_hostname, "127.0.0.1");
        assert_eq!(cfg.i2p_port, i32::from(port));

        // 3. Runtime drop of SAM bridge trips kill-switch and immediately pauses LibtorrentSession!
        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();
        assert!(matches!(
            sup.enforce_live_health(&session),
            KillSwitchDecision::Healthy { .. }
        ));
        assert!(!session.is_paused());

        // Shut down the SAM bridge -> kill-switch MUST pause the live libtorrent session!
        stop.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(60));
        let decision = sup.enforce_live_health(&session);
        assert!(matches!(decision, KillSwitchDecision::Tripped { .. }));
        assert!(session.is_paused());
        assert!(sup.is_tripped());

        // 4. Fail-closed preflight refuses to start when SAM is unreachable!
        let dead_sup = KillSwitchSupervisor::new(
            PrivacyTransport::I2pSam {
                sam_host: "127.0.0.1".into(),
                sam_port: port,
                inbound_quantity: 3,
                outbound_quantity: 3,
                inbound_length: 3,
                outbound_length: 3,
            },
            Duration::from_millis(400),
            true,
        );
        assert!(matches!(
            dead_sup.preflight_check(),
            Err(PinDaemonError::PrivacyPreflightFailed(_))
        ));
    }

    #[test]
    fn wireguard_sysfs_probe_handles_wg_unknown_up_and_trips_on_interface_drop() {
        let tmp = tempdir().unwrap();
        let wg0 = tmp.path().join("wg0");
        fs::create_dir_all(&wg0).unwrap();
        // Real Linux WireGuard interfaces report operstate="unknown" with IFF_UP (0x1) set in flags!
        fs::write(wg0.join("operstate"), "unknown\n").unwrap();
        fs::write(wg0.join("flags"), "0x100d1\n").unwrap();

        let transport = PrivacyTransport::WireGuardInterface {
            interface: "wg0".into(),
            listen_port: 51820,
            enable_dht: true,
        };
        let sup = KillSwitchSupervisor::new(transport, Duration::from_secs(1), true)
            .with_sysfs_root(tmp.path().to_path_buf());

        let (health, cfg) = sup.build_verified_session_config(0, 0, "").unwrap();
        assert!(health.healthy);
        assert_eq!(cfg.outgoing_interfaces, "wg0");
        assert_eq!(cfg.listen_interfaces, "wg0:51820");
        assert!(cfg.anonymous_mode);

        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();
        assert!(matches!(
            sup.enforce_live_health(&session),
            KillSwitchDecision::Healthy { .. }
        ));

        // Simulate WireGuard tunnel teardown (`wg-quick down wg0` -> operstate=down, IFF_UP cleared)
        fs::write(wg0.join("operstate"), "down\n").unwrap();
        fs::write(wg0.join("flags"), "0x100d0\n").unwrap();

        assert!(matches!(
            sup.enforce_live_health(&session),
            KillSwitchDecision::Tripped { .. }
        ));
        assert!(session.is_paused());

        // Bring wg0 back up -> supervisor automatically resumes session!
        fs::write(wg0.join("operstate"), "unknown\n").unwrap();
        fs::write(wg0.join("flags"), "0x100d1\n").unwrap();
        assert!(matches!(
            sup.enforce_live_health(&session),
            KillSwitchDecision::Recovered { .. }
        ));
        assert!(!session.is_paused());
    }

    #[test]
    fn socks5_authenticated_probe_and_hardened_config() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut greet = [0u8; 4];
                s.read_exact(&mut greet).unwrap();
                assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
                // Require username/password auth (0x02)
                s.write_all(&[0x05, 0x02]).unwrap();
                let mut auth_buf = [0u8; 64];
                let n = s.read(&mut auth_buf).unwrap();
                assert!(n >= 5 && auth_buf[0] == 0x01);
                s.write_all(&[0x01, 0x00]).unwrap(); // Auth OK
            }
        });

        let transport = PrivacyTransport::Socks5 {
            host: "127.0.0.1".into(),
            port,
            username: Some("volunteer".into()),
            password: Some("secret".into()),
            enable_dht: false,
        };
        let sup = KillSwitchSupervisor::new(transport, Duration::from_secs(2), true);
        let (health, cfg) = sup.build_verified_session_config(0, 0, "").unwrap();
        assert!(health.healthy);
        assert_eq!(cfg.proxy_type, proxy_type::SOCKS5_PW);
        assert!(cfg.proxy_hostnames);
        assert!(cfg.proxy_peer_connections);
        assert!(cfg.proxy_tracker_connections);
        assert!(!cfg.enable_dht);
    }

    #[test]
    fn windows_netsh_parser_distinguishes_connected_from_disconnected_and_disabled() {
        let detailed_connected = "\
wg0
   Type:                 Dedicated
   Administrative state: Enabled
   Connect state:        Connected
";
        assert!(parse_windows_netsh_interface_connected(detailed_connected));

        let detailed_disconnected = "\
wg0
   Type:                 Dedicated
   Administrative state: Enabled
   Connect state:        Disconnected
";
        assert!(!parse_windows_netsh_interface_connected(
            detailed_disconnected
        ));

        let detailed_disabled = "\
wg0
   Type:                 Dedicated
   Administrative state: Disabled
   Connect state:        Connected
";
        assert!(!parse_windows_netsh_interface_connected(detailed_disabled));

        let tabular_connected = "\
Admin State    State          Type             Interface Name
-------------------------------------------------------------------------
Enabled        Connected      Dedicated        wg0
";
        assert!(parse_windows_netsh_interface_connected(tabular_connected));

        let tabular_disconnected = "\
Admin State    State          Type             Interface Name
-------------------------------------------------------------------------
Enabled        Disconnected   Dedicated        wg0
";
        assert!(!parse_windows_netsh_interface_connected(
            tabular_disconnected
        ));

        let tabular_disabled = "\
Admin State    State          Type             Interface Name
-------------------------------------------------------------------------
Disabled       Disconnected   Dedicated        wg0
";
        assert!(!parse_windows_netsh_interface_connected(tabular_disabled));

        assert!(!parse_windows_netsh_interface_connected(""));
        assert!(!parse_windows_netsh_interface_connected(
            "Interface wg0 was disconnected."
        ));
    }

    #[test]
    fn socks5h_proxy_url_encodes_creds_and_brackets_ipv6() {
        let t = PrivacyTransport::Socks5 {
            host: "::1".into(),
            port: 1080,
            username: Some("u:1@x".into()),
            password: Some("p+w/d?%".into()),
            enable_dht: false,
        };
        assert_eq!(
            t.socks5h_proxy_url().as_deref(),
            Some("socks5h://u%3A1%40x:p%2Bw%2Fd%3F%25@[::1]:1080")
        );
        let no_auth = PrivacyTransport::Socks5 {
            host: "127.0.0.1".into(),
            port: 9050,
            username: None,
            password: Some("ignored".into()),
            enable_dht: false,
        };
        assert_eq!(
            no_auth.socks5h_proxy_url().as_deref(),
            Some("socks5h://127.0.0.1:9050")
        );
        assert_eq!(PrivacyTransport::i2p_default().socks5h_proxy_url(), None);
    }

    #[test]
    fn sam_lookup_name_and_line_limits_block_injection_and_oversize() {
        assert!(validate_sam_lookup_name("library.b32.i2p").is_ok());
        assert!(validate_sam_lookup_name("ME").is_ok());
        for bad in [
            "",
            "a.i2p\r\nSESSION CREATE STYLE=RAW",
            "a.i2p\nDEST GENERATE",
            "a.i2p\0evil",
            "a.i2p OPTION=1",
            &"a".repeat(513),
        ] {
            assert!(validate_sam_lookup_name(bad).is_err(), "expected err for {bad:?}");
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let big = format!("HELLO REPLY RESULT=OK MESSAGE={}\n", "X".repeat(MAX_SAM_LINE_BYTES + 128));
            let _ = s.write_all(big.as_bytes());
        });
        let client_stream = TcpStream::connect(addr).unwrap();
        let mut conn = SamConn {
            reader: BufReader::new(client_stream),
            negotiated_version: String::new(),
            hello_raw: String::new(),
        };
        assert!(conn.send_line("HELLO\r\nINJECT").is_err());
        assert!(conn.read_line().is_err());
        let _ = srv.join();
    }

    #[test]
    fn bsd_ifconfig_parser_and_interface_name_validation() {
        assert!(validate_interface_name("wg0").is_ok());
        assert!(validate_interface_name("utun3").is_ok());
        for bad in ["", "-a", "wg0 --help", "../wg0", "wg\\0", "eth 0", &"a".repeat(65)] {
            assert!(validate_interface_name(bad).is_err(), "expected err for {bad:?}");
        }

        let up_utun = "\
utun3: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1420
\tinet 10.0.0.2 --> 10.0.0.1 netmask 0xffffffff
";
        assert!(parse_bsd_ifconfig_interface_up(up_utun));

        let down_utun = "\
utun3: flags=8050<POINTOPOINT,RUNNING,MULTICAST> mtu 1420
";
        assert!(!parse_bsd_ifconfig_interface_up(down_utun));

        let inactive = "\
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
\tstatus: inactive
";
        assert!(!parse_bsd_ifconfig_interface_up(inactive));

        let no_carrier = "\
em0: flags=8843<UP,BROADCAST,RUNNING,SIMPLEX,MULTICAST> mtu 1500
\tstatus: no carrier
";
        assert!(!parse_bsd_ifconfig_interface_up(no_carrier));
    }
}
