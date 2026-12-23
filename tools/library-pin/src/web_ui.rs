//! Optional lightweight, read-only HTTP status dashboard (`--web-ui 127.0.0.1:8787`)
//! for `library-pin`.
//!
//! Zero external web dependencies or CDNs: serves a self-contained seedbox-style HTML dashboard
//! at `GET /`, structured JSON telemetry at `GET /api/status`, and a health probe at `GET /healthz`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use pin_daemon::{KillSwitchDecision, LiveShardStatus, PinDaemon, RebalanceCycleReport};
use serde::{Deserialize, Serialize};
use tracing::warn;

const MAX_HTTP_REQUEST_BYTES: usize = 8 * 1024;
const MAX_CONCURRENT_WEB_UI_CONNS: usize = 16;
const HTTP_HEADER_DEADLINE: Duration = Duration::from_secs(2);
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Structured telemetry snapshot served at `GET /api/status` and rendered by `GET /`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    pub version: String,
    pub started_at: u64,
    pub updated_at: u64,
    pub uptime_secs: u64,
    pub healthy: bool,
    pub status_label: String,
    pub status_detail: String,
    pub transport: String,
    pub listen_port: u16,
    pub disk_budget_bytes: u64,
    pub used_bytes: u64,
    pub disk_used_pct: f64,
    pub target_redundancy: u32,
    pub eviction_surplus: u32,
    pub upload_limit_kbps: u32,
    pub download_limit_kbps: u32,
    pub pinned_count: usize,
    pub seeding_count: usize,
    pub downloading_count: usize,
    pub rare_swarm_count: usize,
    pub critical_swarm_count: usize,
    pub total_uploaded_bytes: u64,
    pub total_downloaded_bytes: u64,
    pub overall_upload_ratio: f64,
    pub total_upload_rate_bps: i64,
    pub total_download_rate_bps: i64,
    pub total_connected_peers: i64,
    pub cycles_completed: u64,
    pub last_cycle_at: Option<u64>,
    pub last_scraped_swarms: usize,
    pub last_cycle_pinned: usize,
    pub last_cycle_evicted: usize,
    pub last_error: Option<String>,
    pub shards: Vec<LiveShardStatus>,
}

impl DashboardSnapshot {
    /// Initializes the snapshot right after `PinDaemon::start` succeeds.
    pub fn from_daemon_startup(
        daemon: &mut PinDaemon,
        upload_limit_kbps: u32,
        download_limit_kbps: u32,
    ) -> Self {
        let now = now_unix_secs();
        let cfg = daemon.balancer_config().clone();
        let startup = daemon.startup_health().clone();
        let shards = daemon.live_shard_statuses();

        let mut snap = Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            started_at: now,
            updated_at: now,
            uptime_secs: 0,
            healthy: startup.healthy,
            status_label: if startup.healthy {
                "Healthy".to_owned()
            } else {
                "Degraded".to_owned()
            },
            status_detail: startup.detail,
            transport: daemon.transport_name().to_owned(),
            listen_port: daemon.listen_port(),
            disk_budget_bytes: cfg.disk_budget_bytes,
            used_bytes: 0,
            disk_used_pct: 0.0,
            target_redundancy: cfg.target_redundancy,
            eviction_surplus: cfg.eviction_surplus_threshold,
            upload_limit_kbps,
            download_limit_kbps,
            pinned_count: 0,
            seeding_count: 0,
            downloading_count: 0,
            rare_swarm_count: 0,
            critical_swarm_count: 0,
            total_uploaded_bytes: 0,
            total_downloaded_bytes: 0,
            overall_upload_ratio: 0.0,
            total_upload_rate_bps: 0,
            total_download_rate_bps: 0,
            total_connected_peers: 0,
            cycles_completed: 0,
            last_cycle_at: None,
            last_scraped_swarms: 0,
            last_cycle_pinned: 0,
            last_cycle_evicted: 0,
            last_error: None,
            shards: Vec::new(),
        };
        snap.apply_live_shards(shards);
        snap
    }

    /// Recomputes aggregate counters from fresh live `libtorrent` per-shard statuses.
    pub fn apply_live_shards(&mut self, mut shards: Vec<LiveShardStatus>) {
        // Show rarest shards first, then highest uploaded, then shard_id for stable rendering.
        shards.sort_by(|a, b| {
            a.last_estimated_seeds
                .total_cmp(&b.last_estimated_seeds)
                .then_with(|| b.bytes_uploaded.cmp(&a.bytes_uploaded))
                .then_with(|| a.shard_id.cmp(&b.shard_id))
        });

        let target = f64::from(self.target_redundancy);
        let mut used_bytes: u64 = 0;
        let mut seeding_count: usize = 0;
        let mut downloading_count: usize = 0;
        let mut rare_swarm_count: usize = 0;
        let mut critical_swarm_count: usize = 0;
        let mut total_uploaded_bytes: u64 = 0;
        let mut total_downloaded_bytes: u64 = 0;
        let mut total_upload_rate_bps: i64 = 0;
        let mut total_download_rate_bps: i64 = 0;
        let mut total_connected_peers: i64 = 0;
        let mut ratio_denom_bytes: u64 = 0;

        for s in &shards {
            used_bytes = used_bytes.saturating_add(s.size_bytes);
            if s.is_seeding {
                seeding_count += 1;
            } else {
                downloading_count += 1;
            }
            if s.last_estimated_seeds < target {
                rare_swarm_count += 1;
            }
            if s.last_estimated_seeds < 3.0 {
                critical_swarm_count += 1;
            }
            total_uploaded_bytes = total_uploaded_bytes.saturating_add(s.bytes_uploaded);
            total_downloaded_bytes = total_downloaded_bytes.saturating_add(s.bytes_downloaded);
            total_upload_rate_bps =
                total_upload_rate_bps.saturating_add(i64::from(s.upload_rate_bps.max(0)));
            total_download_rate_bps =
                total_download_rate_bps.saturating_add(i64::from(s.download_rate_bps.max(0)));
            total_connected_peers =
                total_connected_peers.saturating_add(i64::from(s.num_peers.max(0)));

            let denom = if s.bytes_downloaded > 0 {
                s.bytes_downloaded
            } else if s.is_seeding && s.size_bytes > 0 {
                s.size_bytes
            } else {
                0
            };
            ratio_denom_bytes = ratio_denom_bytes.saturating_add(denom);
        }

        let disk_used_pct = if self.disk_budget_bytes > 0 {
            ((used_bytes as f64 / self.disk_budget_bytes as f64) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let overall_upload_ratio = if ratio_denom_bytes > 0 {
            total_uploaded_bytes as f64 / ratio_denom_bytes as f64
        } else {
            0.0
        };

        self.pinned_count = shards.len();
        self.used_bytes = used_bytes;
        self.disk_used_pct = disk_used_pct;
        self.seeding_count = seeding_count;
        self.downloading_count = downloading_count;
        self.rare_swarm_count = rare_swarm_count;
        self.critical_swarm_count = critical_swarm_count;
        self.total_uploaded_bytes = total_uploaded_bytes;
        self.total_downloaded_bytes = total_downloaded_bytes;
        self.overall_upload_ratio = overall_upload_ratio;
        self.total_upload_rate_bps = total_upload_rate_bps;
        self.total_download_rate_bps = total_download_rate_bps;
        self.total_connected_peers = total_connected_peers;
        self.shards = shards;
        self.updated_at = now_unix_secs();
        self.uptime_secs = self.updated_at.saturating_sub(self.started_at);
    }

    /// Records the outcome of a successful rebalance cycle alongside fresh shard stats.
    pub fn record_cycle_success(
        &mut self,
        report: &RebalanceCycleReport,
        live_shards: Vec<LiveShardStatus>,
    ) {
        let now = now_unix_secs();
        self.cycles_completed = self.cycles_completed.saturating_add(1);
        self.last_cycle_at = Some(now);
        self.last_scraped_swarms = report.scraped_swarms;
        self.last_cycle_pinned = report.plan.pin.len();
        self.last_cycle_evicted = report.plan.evict.len();
        self.listen_port = report.listen_port;
        self.last_error = None;

        match &report.privacy_decision {
            KillSwitchDecision::Healthy { detail } => {
                self.healthy = true;
                self.status_label = "Healthy".to_owned();
                self.status_detail = detail.clone();
            }
            KillSwitchDecision::Recovered { detail } => {
                self.healthy = true;
                self.status_label = "Healthy (Recovered)".to_owned();
                self.status_detail = detail.clone();
            }
            KillSwitchDecision::Tripped { reason } => {
                self.healthy = false;
                self.status_label = "Kill-Switch Tripped".to_owned();
                self.status_detail = reason.clone();
                self.last_error = Some(reason.clone());
            }
        }
        self.apply_live_shards(live_shards);
    }

    /// Records a cycle error (e.g., kill-switch trip or transient candidate resolution failure).
    pub fn record_cycle_error(&mut self, err: &str, kill_switch_tripped: bool) {
        let now = now_unix_secs();
        self.updated_at = now;
        self.uptime_secs = now.saturating_sub(self.started_at);
        self.last_error = Some(err.to_owned());
        if kill_switch_tripped {
            self.healthy = false;
            self.status_label = "Kill-Switch Tripped".to_owned();
            self.status_detail = err.to_owned();
        } else if self.healthy {
            self.status_label = "Healthy (Warning)".to_owned();
        }
    }
}

pub type SharedDashboardState = Arc<RwLock<DashboardSnapshot>>;

/// Running read-only Web UI HTTP server handle. Stops cleanly on drop.
pub struct WebUiServer {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl WebUiServer {
    /// Binds `bind_addr` (e.g. `127.0.0.1:8787` or `0.0.0.0:8787`) and spawns the background
    /// read-only HTTP server serving `/`, `/api/status`, and `/healthz`.
    pub fn start(bind_addr: &str, state: SharedDashboardState) -> Result<Self> {
        let listener = TcpListener::bind(bind_addr)
            .with_context(|| format!("failed to bind --web-ui address '{bind_addr}'"))?;
        let local_addr = listener
            .local_addr()
            .context("failed to read bound --web-ui socket address")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let active_conns = Arc::new(AtomicUsize::new(0));

        let join = thread::Builder::new()
            .name("library-pin-web-ui".to_owned())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    match stream {
                        Ok(mut conn) => {
                            let Some(permit) =
                                ConnPermit::try_acquire(&active_conns, MAX_CONCURRENT_WEB_UI_CONNS)
                            else {
                                let _ = conn.set_write_timeout(Some(HTTP_WRITE_TIMEOUT));
                                let _ = write_http_response(
                                    &mut conn,
                                    "503 Service Unavailable",
                                    "application/json; charset=utf-8",
                                    b"{\"error\":\"status server busy\"}",
                                    false,
                                    None,
                                    false,
                                );
                                continue;
                            };
                            let state_req = Arc::clone(&state);
                            let spawned = thread::Builder::new()
                                .name("library-pin-web-ui-req".to_owned())
                                .spawn(move || {
                                    let _permit = permit;
                                    if let Err(err) = handle_connection(conn, &state_req) {
                                        warn!(%err, "web-ui connection handler error");
                                    }
                                });
                            if let Err(err) = spawned {
                                warn!(%err, "failed to spawn web-ui worker thread");
                            }
                        }
                        Err(err) => {
                            if !stop_bg.load(Ordering::Relaxed) {
                                warn!(%err, "web-ui accept error");
                            }
                        }
                    }
                }
            })
            .context("failed to spawn --web-ui server thread")?;

        Ok(Self {
            local_addr,
            stop,
            join: Some(join),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

struct ConnPermit(Arc<AtomicUsize>);

impl ConnPermit {
    fn try_acquire(counter: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Relaxed);
        loop {
            if cur >= max {
                return None;
            }
            match counter.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(Arc::clone(counter))),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for ConnPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for WebUiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Unblock `listener.incoming()` cleanly by opening a local wake connection.
        let wake_addr = if self.local_addr.ip().is_unspecified() {
            if self.local_addr.is_ipv6() {
                SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], self.local_addr.port()))
            } else {
                SocketAddr::from(([127, 0, 0, 1], self.local_addr.port()))
            }
        } else {
            self.local_addr
        };
        let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(150));
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, state: &SharedDashboardState) -> Result<()> {
    let _ = stream.set_write_timeout(Some(HTTP_WRITE_TIMEOUT));

    let deadline = Instant::now() + HTTP_HEADER_DEADLINE;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let mut headers_complete = false;
    loop {
        let now = Instant::now();
        if now >= deadline {
            let _ = write_http_response(
                &mut stream,
                "408 Request Timeout",
                "application/json; charset=utf-8",
                b"{\"error\":\"request header timeout\"}",
                false,
                None,
                false,
            );
            return Ok(());
        }
        let _ = stream.set_read_timeout(Some(deadline - now));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > MAX_HTTP_REQUEST_BYTES {
                    let _ = write_http_response(
                        &mut stream,
                        "431 Request Header Fields Too Large",
                        "application/json; charset=utf-8",
                        b"{\"error\":\"request headers too large\"}",
                        false,
                        None,
                        false,
                    );
                    return Ok(());
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    headers_complete = true;
                    break;
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                let _ = write_http_response(
                    &mut stream,
                    "408 Request Timeout",
                    "application/json; charset=utf-8",
                    b"{\"error\":\"request header timeout\"}",
                    false,
                    None,
                    false,
                );
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        }
    }

    if buf.is_empty() {
        return Ok(());
    }
    if !headers_complete {
        return write_http_response(
            &mut stream,
            "400 Bad Request",
            "application/json; charset=utf-8",
            b"{\"error\":\"incomplete HTTP request headers\"}",
            false,
            None,
            false,
        );
    }

    let req_head = String::from_utf8_lossy(&buf);
    let first_line = req_head.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or("/");

    if method != "GET" && method != "HEAD" {
        return write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            "application/json; charset=utf-8",
            b"{\"error\":\"read-only status dashboard: only GET and HEAD are allowed\"}",
            false,
            Some("Allow: GET, HEAD\r\n"),
            false,
        );
    }
    let head_only = method == "HEAD";

    match path {
        "/" | "/index.html" => write_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            DASHBOARD_HTML.as_bytes(),
            head_only,
            None,
            true,
        ),
        "/api/status" => {
            let mut snap = state
                .read()
                .map(|g| g.clone())
                .unwrap_or_else(|p| p.into_inner().clone());
            snap.uptime_secs = now_unix_secs().saturating_sub(snap.started_at);
            let body = serde_json::to_vec(&snap)?;
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                &body,
                head_only,
                None,
                false,
            )
        }
        "/healthz" => {
            let snap = state
                .read()
                .map(|g| g.clone())
                .unwrap_or_else(|p| p.into_inner().clone());
            let status_line = if snap.healthy {
                "200 OK"
            } else {
                "503 Service Unavailable"
            };
            let body = serde_json::to_vec(&serde_json::json!({
                "ok": snap.healthy,
                "status": snap.status_label,
                "transport": snap.transport,
                "pinned": snap.pinned_count,
                "seeding": snap.seeding_count,
                "rare_swarms": snap.rare_swarm_count,
                "uptime_secs": now_unix_secs().saturating_sub(snap.started_at),
            }))?;
            write_http_response(
                &mut stream,
                status_line,
                "application/json; charset=utf-8",
                &body,
                head_only,
                None,
                false,
            )
        }
        _ => write_http_response(
            &mut stream,
            "404 Not Found",
            "application/json; charset=utf-8",
            b"{\"error\":\"not found\"}",
            head_only,
            None,
            false,
        ),
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
    extra_headers: Option<&str>,
    include_csp: bool,
) -> Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n",
        body.len()
    );
    if include_csp {
        header.push_str(
            "Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:\r\n",
        );
    }
    if let Some(extra) = extra_headers {
        header.push_str(extra);
    }
    header.push_str("Connection: close\r\n\r\n");

    stream.write_all(header.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

const DASHBOARD_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Raivo Archive — Library@Home Status</title>
<style>
  :root {
    --bg: #0b0f17;
    --panel: #131a26;
    --panel-alt: #182131;
    --border: #243047;
    --text: #e6edf7;
    --muted: #8ea0bc;
    --green: #22c55e;
    --green-bg: rgba(34, 197, 94, 0.14);
    --amber: #f59e0b;
    --amber-bg: rgba(245, 158, 11, 0.16);
    --red: #ef4444;
    --red-bg: rgba(239, 68, 68, 0.16);
    --blue: #38bdf8;
    --blue-bg: rgba(56, 189, 248, 0.14);
    --accent: #e11d48;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Inter, sans-serif;
    background: var(--bg);
    color: var(--text);
    line-height: 1.45;
  }
  .wrap { max-width: 1220px; margin: 0 auto; padding: 20px 18px 42px; }
  header {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 18px;
    padding-bottom: 14px;
    border-bottom: 1px solid var(--border);
  }
  .brand { display: flex; align-items: center; gap: 12px; }
  .logo {
    width: 34px; height: 34px; border-radius: 9px;
    background: linear-gradient(135deg, #be123c, #e11d48);
    display: grid; place-items: center; font-weight: 800; font-size: 17px; color: #fff;
  }
  h1 { margin: 0; font-size: 18px; font-weight: 700; letter-spacing: -0.01em; }
  .sub { font-size: 12px; color: var(--muted); }
  .header-right { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; }
  .pill {
    display: inline-flex; align-items: center; gap: 8px;
    padding: 6px 12px; border-radius: 999px; font-size: 12.5px; font-weight: 600;
    border: 1px solid transparent;
  }
  .pill-ok { background: var(--green-bg); color: var(--green); border-color: rgba(34,197,94,0.35); }
  .pill-warn { background: var(--amber-bg); color: var(--amber); border-color: rgba(245,158,11,0.35); }
  .pill-err { background: var(--red-bg); color: var(--red); border-color: rgba(239,68,68,0.4); }
  .dot { width: 8px; height: 8px; border-radius: 50%; background: currentColor; }
  .meta-chip {
    font-size: 12px; color: var(--muted); background: var(--panel);
    border: 1px solid var(--border); border-radius: 8px; padding: 5px 10px;
    font-variant-numeric: tabular-nums;
  }
  button.btn {
    background: var(--panel-alt); color: var(--text); border: 1px solid var(--border);
    border-radius: 8px; padding: 6px 11px; font-size: 12px; font-weight: 600; cursor: pointer;
  }
  button.btn:hover { border-color: #3b4f73; }
  .alert {
    display: none; margin-bottom: 16px; padding: 12px 14px; border-radius: 10px;
    background: var(--red-bg); border: 1px solid rgba(239,68,68,0.45); color: #fecaca;
    font-size: 13px;
  }
  .alert.show { display: block; }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(210px, 1fr));
    gap: 12px;
    margin-bottom: 18px;
  }
  .card {
    background: var(--panel); border: 1px solid var(--border); border-radius: 12px;
    padding: 14px 16px;
  }
  .card-label { font-size: 11.5px; text-transform: uppercase; letter-spacing: 0.05em; color: var(--muted); }
  .card-value {
    font-size: 24px; font-weight: 700; margin-top: 6px;
    font-variant-numeric: tabular-nums; letter-spacing: -0.02em;
  }
  .card-sub { font-size: 12px; color: var(--muted); margin-top: 5px; font-variant-numeric: tabular-nums; }
  .bar-track {
    width: 100%; height: 7px; border-radius: 999px; background: #0c121e;
    border: 1px solid var(--border); margin-top: 8px; overflow: hidden;
  }
  .bar-fill { height: 100%; background: linear-gradient(90deg, #22c55e, #38bdf8); transition: width 0.3s ease; }
  .bar-fill.high { background: linear-gradient(90deg, #f59e0b, #ef4444); }
  .toolbar {
    display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between;
    gap: 10px; margin-bottom: 10px;
  }
  .tabs { display: flex; flex-wrap: wrap; gap: 6px; }
  .tab {
    background: var(--panel); color: var(--muted); border: 1px solid var(--border);
    border-radius: 8px; padding: 6px 10px; font-size: 12px; font-weight: 600; cursor: pointer;
  }
  .tab.active { background: var(--panel-alt); color: var(--text); border-color: var(--blue); }
  input.search {
    background: var(--panel); color: var(--text); border: 1px solid var(--border);
    border-radius: 8px; padding: 7px 11px; font-size: 12.5px; min-width: 220px; outline: none;
  }
  input.search:focus { border-color: var(--blue); }
  .table-wrap {
    background: var(--panel); border: 1px solid var(--border); border-radius: 12px;
    overflow-x: auto;
  }
  table { width: 100%; border-collapse: collapse; font-size: 13px; }
  th {
    text-align: left; font-size: 11px; text-transform: uppercase; letter-spacing: 0.04em;
    color: var(--muted); padding: 11px 12px; border-bottom: 1px solid var(--border);
    background: var(--panel-alt); white-space: nowrap;
  }
  td {
    padding: 10px 12px; border-bottom: 1px solid rgba(36, 48, 71, 0.55);
    vertical-align: middle; font-variant-numeric: tabular-nums;
  }
  tr:last-child td { border-bottom: none; }
  tr:hover td { background: rgba(255,255,255,0.02); }
  .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 11.5px; color: var(--muted); }
  .hash-btn {
    background: none; border: none; padding: 0; color: var(--muted); cursor: pointer;
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 11.5px;
  }
  .hash-btn:hover { color: var(--blue); text-decoration: underline; }
  .badge {
    display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 11px; font-weight: 600;
    white-space: nowrap;
  }
  .b-seed { background: var(--green-bg); color: var(--green); }
  .b-dl { background: var(--blue-bg); color: var(--blue); }
  .b-warn { background: var(--amber-bg); color: var(--amber); }
  .b-err { background: var(--red-bg); color: var(--red); }
  .b-tier { background: rgba(142,160,188,0.14); color: #cbd5e1; }
  .empty { text-align: center; padding: 34px 16px; color: var(--muted); font-size: 13.5px; }
  footer {
    margin-top: 16px; display: flex; flex-wrap: wrap; justify-content: space-between; gap: 8px;
    font-size: 11.5px; color: var(--muted);
  }
  footer a { color: var(--blue); text-decoration: none; }
  footer a:hover { text-decoration: underline; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <div class="brand">
      <div class="logo">R</div>
      <div>
        <h1>Raivo Archive &middot; Library@Home</h1>
        <div class="sub" id="subline">Connecting to status API&hellip;</div>
      </div>
    </div>
    <div class="header-right">
      <span class="pill pill-warn" id="status-pill"><span class="dot"></span><span id="status-text">Starting</span></span>
      <span class="meta-chip" id="transport-chip">transport: &mdash;</span>
      <span class="meta-chip" id="uptime-chip">uptime: &mdash;</span>
      <button class="btn" id="refresh-btn" type="button">Refresh</button>
    </div>
  </header>

  <div class="alert" id="alert-box"></div>

  <section class="grid">
    <div class="card">
      <div class="card-label">Rare Swarms Rescued</div>
      <div class="card-value" id="kpi-rare">&mdash;</div>
      <div class="card-sub" id="kpi-rare-sub">seeding &mdash; / &mdash; pinned</div>
    </div>
    <div class="card">
      <div class="card-label">Overall Upload Ratio</div>
      <div class="card-value" id="kpi-ratio">&mdash;</div>
      <div class="card-sub" id="kpi-ratio-sub">&uarr; &mdash; &middot; &darr; &mdash;</div>
    </div>
    <div class="card">
      <div class="card-label">Live Transfer Speed</div>
      <div class="card-value" id="kpi-speed">&mdash;</div>
      <div class="card-sub" id="kpi-peers">0 connected peers</div>
    </div>
    <div class="card">
      <div class="card-label">Disk Budget</div>
      <div class="card-value" id="kpi-disk">&mdash;</div>
      <div class="bar-track"><div class="bar-fill" id="disk-bar" style="width:0%"></div></div>
      <div class="card-sub" id="kpi-disk-sub">&mdash;</div>
    </div>
    <div class="card">
      <div class="card-label">Rebalance Cycles</div>
      <div class="card-value" id="kpi-cycles">&mdash;</div>
      <div class="card-sub" id="kpi-cycles-sub">waiting for first cycle</div>
    </div>
  </section>

  <div class="toolbar">
    <div class="tabs" id="filter-tabs">
      <button class="tab active" data-filter="all" type="button">All (<span id="cnt-all">0</span>)</button>
      <button class="tab" data-filter="seeding" type="button">Seeding (<span id="cnt-seeding">0</span>)</button>
      <button class="tab" data-filter="rare" type="button">Rare (<span id="cnt-rare">0</span>)</button>
      <button class="tab" data-filter="downloading" type="button">Downloading (<span id="cnt-dl">0</span>)</button>
    </div>
    <input class="search" id="search-input" type="search" placeholder="Filter shard ID or infohash&hellip;">
  </div>

  <div class="table-wrap">
    <table>
      <thead>
        <tr>
          <th>Shard / Infohash</th>
          <th>Tier</th>
          <th>State</th>
          <th>Est. Seeds</th>
          <th>Peers</th>
          <th>Size</th>
          <th>Up / Down</th>
          <th>Uploaded</th>
          <th>Ratio</th>
        </tr>
      </thead>
      <tbody id="shards-body">
        <tr><td colspan="9" class="empty">Loading pinned shards&hellip;</td></tr>
      </tbody>
    </table>
  </div>

  <footer>
    <div>Read-only local status UI &middot; <a href="/api/status">/api/status</a> &middot; <a href="/healthz">/healthz</a></div>
    <div id="footer-updated">Auto-refresh: every 3s</div>
  </footer>
</div>
<script>
(function() {
  let latest = null;
  let activeFilter = "all";
  let searchQuery = "";

  function esc(s) {
    return String(s == null ? "" : s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function fmtBytes(n) {
    n = Number(n || 0);
    if (n < 1024) return n + " B";
    const units = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let v = n / 1024, i = 0;
    while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
    return (v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2)) + " " + units[i];
  }

  function fmtRate(bps) {
    return fmtBytes(Math.max(0, Number(bps || 0))) + "/s";
  }

  function fmtDuration(secs) {
    secs = Math.max(0, Math.floor(Number(secs || 0)));
    const d = Math.floor(secs / 86400);
    const h = Math.floor((secs % 86400) / 3600);
    const m = Math.floor((secs % 3600) / 60);
    const s = secs % 60;
    if (d > 0) return d + "d " + h + "h " + m + "m";
    if (h > 0) return h + "h " + m + "m";
    if (m > 0) return m + "m " + s + "s";
    return s + "s";
  }

  function fmtAgo(unixSecs) {
    if (!unixSecs) return "never";
    const diff = Math.max(0, Math.floor(Date.now() / 1000) - unixSecs);
    return diff < 5 ? "just now" : fmtDuration(diff) + " ago";
  }

  function render() {
    if (!latest) return;
    const d = latest;
    document.getElementById("subline").textContent =
      "library-pin v" + d.version + " · target redundancy ≥ " + d.target_redundancy + " seeders · " + (d.status_detail || "");

    const pill = document.getElementById("status-pill");
    pill.className = "pill " + (!d.healthy ? "pill-err" : d.last_error ? "pill-warn" : "pill-ok");
    document.getElementById("status-text").textContent = d.status_label;
    document.getElementById("transport-chip").textContent =
      d.transport + (d.listen_port ? " :" + d.listen_port : "");
    document.getElementById("uptime-chip").textContent = "up " + fmtDuration(d.uptime_secs);

    const alertBox = document.getElementById("alert-box");
    if (d.last_error) {
      alertBox.textContent = (!d.healthy ? "Privacy Kill-Switch / Transport Alert: " : "Last cycle warning: ") + d.last_error;
      alertBox.className = "alert show";
    } else {
      alertBox.className = "alert";
    }

    document.getElementById("kpi-rare").textContent = d.rare_swarm_count + " rare";
    document.getElementById("kpi-rare-sub").textContent =
      d.seeding_count + " seeding · " + d.downloading_count + " syncing · " + d.critical_swarm_count + " critical (<3)";

    document.getElementById("kpi-ratio").textContent = Number(d.overall_upload_ratio || 0).toFixed(2) + "×";
    document.getElementById("kpi-ratio-sub").textContent =
      "↑ " + fmtBytes(d.total_uploaded_bytes) + " · ↓ " + fmtBytes(d.total_downloaded_bytes);

    document.getElementById("kpi-speed").textContent = "↑ " + fmtRate(d.total_upload_rate_bps);
    document.getElementById("kpi-peers").textContent =
      "↓ " + fmtRate(d.total_download_rate_bps) + " · " + d.total_connected_peers + " peers";

    document.getElementById("kpi-disk").textContent = fmtBytes(d.used_bytes);
    const pct = Math.min(100, Math.max(0, Number(d.disk_used_pct || 0)));
    const bar = document.getElementById("disk-bar");
    bar.style.width = pct.toFixed(1) + "%";
    bar.className = "bar-fill" + (pct >= 90 ? " high" : "");
    document.getElementById("kpi-disk-sub").textContent =
      pct.toFixed(1) + "% of " + fmtBytes(d.disk_budget_bytes) + " budget (" + d.pinned_count + " shards)";

    document.getElementById("kpi-cycles").textContent = String(d.cycles_completed);
    document.getElementById("kpi-cycles-sub").textContent = d.last_cycle_at
      ? "last " + fmtAgo(d.last_cycle_at) + " · scraped " + d.last_scraped_swarms + " (+" + d.last_cycle_pinned + " / -" + d.last_cycle_evicted + ")"
      : "waiting for first rebalance cycle";

    const shards = Array.isArray(d.shards) ? d.shards : [];
    const target = Number(d.target_redundancy || 10);
    document.getElementById("cnt-all").textContent = String(shards.length);
    document.getElementById("cnt-seeding").textContent = String(d.seeding_count);
    document.getElementById("cnt-rare").textContent = String(d.rare_swarm_count);
    document.getElementById("cnt-dl").textContent = String(d.downloading_count);

    const q = searchQuery.trim().toLowerCase();
    const filtered = shards.filter(function(s) {
      if (activeFilter === "seeding" && !s.is_seeding) return false;
      if (activeFilter === "downloading" && s.is_seeding) return false;
      if (activeFilter === "rare" && Number(s.last_estimated_seeds) >= target) return false;
      if (q && !(s.shard_id.toLowerCase().includes(q) || s.infohash.toLowerCase().includes(q))) return false;
      return true;
    });

    const tbody = document.getElementById("shards-body");
    if (filtered.length === 0) {
      tbody.innerHTML = '<tr><td colspan="9" class="empty">' +
        (shards.length === 0
          ? "No shards pinned yet. Waiting for candidates from --curator, --catalog, or --swarm-tracker."
          : "No shards match the active filter.") +
        "</td></tr>";
    } else {
      tbody.innerHTML = filtered.map(function(s) {
        const seeds = Number(s.last_estimated_seeds || 0);
        const seedBadge = seeds < 3 ? "b-err" : (seeds < target ? "b-warn" : "b-seed");
        let stateHtml;
        if (s.error_message) {
          stateHtml = '<span class="badge b-err" title="' + esc(s.error_message) + '">Error</span>';
        } else if (s.is_paused) {
          stateHtml = '<span class="badge b-warn">Paused</span>';
        } else if (s.is_seeding) {
          stateHtml = '<span class="badge b-seed">Seeding</span>';
        } else {
          stateHtml = '<span class="badge b-dl">' + Number(s.progress_pct || 0).toFixed(1) + '%</span>';
        }
        const shortHash = s.infohash.length > 16 ? s.infohash.slice(0, 16) + "…" : s.infohash;
        return "<tr>" +
          '<td><div><strong>' + esc(s.shard_id) + '</strong></div>' +
          '<button class="hash-btn" data-hash="' + esc(s.infohash) + '" title="Copy full infohash">' + esc(shortHash) + "</button></td>" +
          '<td><span class="badge b-tier">' + esc(s.tier) + "</span></td>" +
          "<td>" + stateHtml + "</td>" +
          '<td><span class="badge ' + seedBadge + '">' + seeds.toFixed(1) + "</span></td>" +
          "<td>" + esc(s.num_peers) + "</td>" +
          "<td>" + esc(fmtBytes(s.size_bytes)) + "</td>" +
          '<td class="mono">↑ ' + esc(fmtRate(s.upload_rate_bps)) + "<br>↓ " + esc(fmtRate(s.download_rate_bps)) + "</td>" +
          "<td>" + esc(fmtBytes(s.bytes_uploaded)) + "</td>" +
          "<td><strong>" + Number(s.upload_ratio || 0).toFixed(2) + "×</strong></td>" +
          "</tr>";
      }).join("");
    }
    document.getElementById("footer-updated").textContent =
      "Updated " + new Date().toLocaleTimeString() + " · auto-refresh every 3s";
  }

  async function poll() {
    try {
      const resp = await fetch("/api/status", { cache: "no-store" });
      if (!resp.ok) throw new Error("HTTP " + resp.status);
      latest = await resp.json();
      render();
    } catch (err) {
      const pill = document.getElementById("status-pill");
      pill.className = "pill pill-err";
      document.getElementById("status-text").textContent = "Disconnected";
      document.getElementById("footer-updated").textContent = "Fetch failed: " + err.message;
    }
  }

  document.getElementById("filter-tabs").addEventListener("click", function(e) {
    const btn = e.target.closest("button[data-filter]");
    if (!btn) return;
    activeFilter = btn.getAttribute("data-filter");
    document.querySelectorAll("#filter-tabs .tab").forEach(function(t) {
      t.classList.toggle("active", t === btn);
    });
    render();
  });

  document.getElementById("search-input").addEventListener("input", function(e) {
    searchQuery = e.target.value || "";
    render();
  });

  document.getElementById("shards-body").addEventListener("click", function(e) {
    const btn = e.target.closest("button[data-hash]");
    if (!btn) return;
    const h = btn.getAttribute("data-hash");
    if (navigator.clipboard && h) {
      navigator.clipboard.writeText(h).then(function() {
        const orig = btn.textContent;
        btn.textContent = "Copied!";
        setTimeout(function() { btn.textContent = orig; }, 1100);
      }).catch(function() {});
    }
  });

  document.getElementById("refresh-btn").addEventListener("click", poll);
  poll();
  setInterval(poll, 3000);
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use pin_daemon::ShardTier;

    fn sample_state(healthy: bool) -> SharedDashboardState {
        let mut snap = DashboardSnapshot {
            version: env!("CARGO_PKG_VERSION").into(),
            started_at: now_unix_secs().saturating_sub(42),
            updated_at: now_unix_secs(),
            uptime_secs: 42,
            healthy,
            status_label: if healthy {
                "Healthy".into()
            } else {
                "Kill-Switch Tripped".into()
            },
            status_detail: "clearnet test".into(),
            transport: "clearnet".into(),
            listen_port: 6881,
            disk_budget_bytes: 100 * 1024 * 1024,
            used_bytes: 0,
            disk_used_pct: 0.0,
            target_redundancy: 10,
            eviction_surplus: 25,
            upload_limit_kbps: 2048,
            download_limit_kbps: 0,
            pinned_count: 0,
            seeding_count: 0,
            downloading_count: 0,
            rare_swarm_count: 0,
            critical_swarm_count: 0,
            total_uploaded_bytes: 0,
            total_downloaded_bytes: 0,
            overall_upload_ratio: 0.0,
            total_upload_rate_bps: 0,
            total_download_rate_bps: 0,
            total_connected_peers: 0,
            cycles_completed: 2,
            last_cycle_at: Some(now_unix_secs()),
            last_scraped_swarms: 5,
            last_cycle_pinned: 1,
            last_cycle_evicted: 0,
            last_error: if healthy {
                None
            } else {
                Some("VPN interface wg0 went down".into())
            },
            shards: Vec::new(),
        };
        snap.apply_live_shards(vec![
            LiveShardStatus {
                shard_id: "rare-lit-<script>".into(),
                infohash: "a".repeat(64),
                tier: ShardTier::CoreLibrary,
                size_bytes: 20 * 1024 * 1024,
                pinned_at: 1_700_000_000,
                last_estimated_seeds: 2.0,
                bytes_downloaded: 20 * 1024 * 1024,
                bytes_uploaded: 60 * 1024 * 1024,
                upload_ratio: 3.0,
                download_rate_bps: 0,
                upload_rate_bps: 512 * 1024,
                progress_pct: 100.0,
                num_peers: 4,
                num_seeds: 2,
                is_seeding: true,
                is_paused: false,
                error_message: String::new(),
            },
            LiveShardStatus {
                shard_id: "healthy-index".into(),
                infohash: "b".repeat(64),
                tier: ShardTier::SearchIndex,
                size_bytes: 10 * 1024 * 1024,
                pinned_at: 1_700_000_010,
                last_estimated_seeds: 18.0,
                bytes_downloaded: 5 * 1024 * 1024,
                bytes_uploaded: 0,
                upload_ratio: 0.0,
                download_rate_bps: 256 * 1024,
                upload_rate_bps: 0,
                progress_pct: 50.0,
                num_peers: 3,
                num_seeds: 3,
                is_seeding: false,
                is_paused: false,
                error_message: String::new(),
            },
        ]);
        Arc::new(RwLock::new(snap))
    }

    fn http_request(addr: SocketAddr, req: &str) -> (String, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        (head.to_owned(), body.to_owned())
    }

    #[test]
    fn web_ui_serves_html_api_status_healthz_and_enforces_read_only() {
        let state = sample_state(true);
        let server = WebUiServer::start("127.0.0.1:0", Arc::clone(&state)).unwrap();
        let addr = server.local_addr();

        // 1. GET / serves self-contained HTML dashboard with CSP and security headers
        let (head, body) = http_request(addr, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200 OK"));
        assert!(head.contains("Content-Type: text/html; charset=utf-8"));
        assert!(head.contains("Content-Security-Policy:"));
        assert!(head.contains("X-Frame-Options: DENY"));
        assert!(body.contains("Raivo Archive"));
        assert!(body.contains("/api/status"));

        // 2. GET /api/status returns exact aggregate metrics
        let (head, body) = http_request(addr, "GET /api/status HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200 OK"));
        let snap: DashboardSnapshot = serde_json::from_str(&body).unwrap();
        assert!(snap.healthy);
        assert_eq!(snap.pinned_count, 2);
        assert_eq!(snap.seeding_count, 1);
        assert_eq!(snap.downloading_count, 1);
        assert_eq!(snap.rare_swarm_count, 1);
        assert_eq!(snap.critical_swarm_count, 1);
        assert_eq!(snap.total_connected_peers, 7);
        assert!((snap.overall_upload_ratio - 2.4).abs() < 0.01);
        assert_eq!(snap.shards[0].shard_id, "rare-lit-<script>");

        // 3. GET /healthz returns 200 when healthy and 503 when kill-switch trips
        let (head, _) = http_request(addr, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200 OK"));

        state
            .write()
            .unwrap()
            .record_cycle_error("VPN tunnel dropped", true);
        let (head, body) = http_request(addr, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 503 Service Unavailable"));
        assert!(body.contains("\"ok\":false"));

        // 4. POST is rejected with 405 Method Not Allowed, unknown paths return 404
        let (head, _) = http_request(addr, "POST /api/status HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 405 Method Not Allowed"));

        let (head, _) = http_request(addr, "GET /nope HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 404 Not Found"));
    }

    #[test]
    fn web_ui_slowloris_does_not_block_healthy_requests() {
        let state = sample_state(true);
        let server = WebUiServer::start("127.0.0.1:0", Arc::clone(&state)).unwrap();
        let addr = server.local_addr();

        // Open a slow partial HTTP client that stalls before \r\n\r\n.
        let mut slow = TcpStream::connect(addr).unwrap();
        slow.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        slow.write_all(b"GET / HTTP/1.1\r\nHost: local").unwrap();
        slow.flush().unwrap();

        // Concurrent healthy request MUST succeed immediately without waiting for slow client.
        let t0 = Instant::now();
        let (head, body) = http_request(addr, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200 OK"));
        assert!(body.contains("\"ok\":true"));
        assert!(t0.elapsed() < Duration::from_secs(1), "slow client blocked /healthz: {:?}", t0.elapsed());

        // Slow client eventually gets 408 Request Timeout.
        let mut slow_resp = String::new();
        let _ = slow.read_to_string(&mut slow_resp);
        assert!(slow_resp.starts_with("HTTP/1.1 408 Request Timeout"), "got: {slow_resp:?}");

        // Oversized headers without \r\n\r\n return 431.
        let mut big = TcpStream::connect(addr).unwrap();
        big.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let req = format!("GET / HTTP/1.1\r\nX-Pad: {}", "A".repeat(MAX_HTTP_REQUEST_BYTES + 64));
        let _ = big.write_all(req.as_bytes());
        let mut big_resp = String::new();
        let _ = big.read_to_string(&mut big_resp);
        assert!(big_resp.starts_with("HTTP/1.1 431 "), "got: {big_resp:?}");
    }
}
