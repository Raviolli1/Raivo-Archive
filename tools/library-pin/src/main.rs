//! `library-pin` — Headless `Library@Home` Volunteer Auto-Pinning Daemon CLI.
//!
//! Configured with a single intuitive invocation matching the architecture spec:
//! ```bash
//! library-pin --disk-budget 500GB --transport i2p
//! ```

mod web_ui;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use clap::{Parser, ValueEnum};
use manifest::{parse_human_size_bytes, SwarmTrackerFilter, BEP44_DEFAULT_SALT};
use pin_daemon::{
    load_candidates_from_path, parse_byte_budget, parse_curator_specs, BalancerConfig,
    CuratorCatalogResolver, KillSwitchSupervisor, PinDaemon, PinDaemonConfig, PinDaemonError,
    PrivacyTransport, SwarmCandidate, SwarmTrackerCatalogResolver,
};
use tracing::{error, info, warn};
use web_ui::{DashboardSnapshot, SharedDashboardState, WebUiServer};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TransportMode {
    /// Native I2P SAM v3.1 bridge (fail-closed; clearnet DHT & mixed peers disabled).
    I2p,
    /// Strict SOCKS5 proxy (remote DNS + peer/tracker proxying; fail-closed).
    Socks5,
    /// Exclusive WireGuard / VPN network interface binding with OS-level kill-switch.
    Wireguard,
    /// Explicit clearnet / loopback mode (institutional mirrors or local testing only).
    Clearnet,
}

#[derive(Debug, Parser)]
#[command(
    name = "library-pin",
    version,
    about = "Library@Home headless auto-pinning daemon with BEP 33 rarity balancing, zero-file curator resolution, swarm tracker feeds, and fail-closed privacy transports"
)]
struct Cli {
    /// Maximum disk space budget allocated to auto-pinned shards (e.g. `500GB`, `2TB`, `256MiB`).
    #[arg(long, default_value = "500GB", env = "LIBRARY_PIN_DISK_BUDGET")]
    disk_budget: String,

    /// Privacy seeding transport mode (defaults to fail-closed I2P SAM v3).
    #[arg(long, value_enum, default_value_t = TransportMode::I2p, env = "LIBRARY_PIN_TRANSPORT")]
    transport: TransportMode,

    /// I2P SAM v3.1 bridge address (`host:port`) when `--transport i2p`.
    #[arg(long, default_value = "127.0.0.1:7656", env = "LIBRARY_PIN_I2P_SAM")]
    i2p_sam: String,

    /// I2P tunnel hop length (default 3 hops for strong anonymity).
    #[arg(long, default_value_t = 3)]
    i2p_hops: i32,

    /// SOCKS5 proxy address (`host:port`) when `--transport socks5`.
    #[arg(long, env = "LIBRARY_PIN_SOCKS5_PROXY")]
    socks5_proxy: Option<String>,

    #[arg(long, env = "LIBRARY_PIN_SOCKS5_USER")]
    socks5_user: Option<String>,

    #[arg(long, env = "LIBRARY_PIN_SOCKS5_PASS")]
    socks5_pass: Option<String>,

    /// WireGuard / VPN interface name (e.g. `wg0`) when `--transport wireguard`.
    #[arg(long, default_value = "wg0", env = "LIBRARY_PIN_WG_INTERFACE")]
    wg_interface: String,

    /// Local listen port (`0` = ephemeral; used for `wireguard` and `clearnet` modes).
    #[arg(long, default_value_t = 0, env = "LIBRARY_PIN_LISTEN_PORT")]
    listen_port: u16,

    /// Persistent storage directory for pinned shards and atomic `pin_state.json`.
    #[arg(long, default_value = "./library_pin_data", env = "LIBRARY_PIN_STORAGE_DIR")]
    storage_dir: PathBuf,

    /// Optional path to a `.torrent` directory, `PinCatalogFile` JSON, or `SignedRootManifest` JSON.
    #[arg(long, env = "LIBRARY_PIN_CATALOG")]
    catalog: Option<PathBuf>,

    /// Zero-file curator auto-resolution target(s): `pk:...`, `ed25519:...`, `raivo://subscribe?...`,
    /// `raivo://pack?...`, Curator Pack URL, or path to a `CuratorPack`/`GovernancePolicy` JSON.
    #[arg(long = "curator", env = "LIBRARY_PIN_CURATOR")]
    curators: Vec<String>,

    /// Repeatable third-party swarm tracker feed URL (`http(s)://...` or `.onion`) or local file
    /// (JSON, NDJSON, CSV/TSV, or plain-text magnets/infohashes, e.g. ATor exports).
    #[arg(long = "swarm-tracker", env = "LIBRARY_PIN_SWARM_TRACKER")]
    swarm_trackers: Vec<String>,

    /// Optional maximum tracker-reported seeders filter for `--swarm-tracker` (e.g. `3` to rescue endangered swarms).
    #[arg(long, value_name = "COUNT", env = "LIBRARY_PIN_TRACKER_MAX_SEEDERS")]
    tracker_max_seeders: Option<String>,

    /// Optional minimum tracker-reported seeders filter for `--swarm-tracker` (e.g. `1` to skip dead swarms).
    #[arg(long, value_name = "COUNT", env = "LIBRARY_PIN_TRACKER_MIN_SEEDERS")]
    tracker_min_seeders: Option<String>,

    /// Optional maximum individual shard size filter for `--swarm-tracker` (e.g. `50GB`, `500MB`).
    #[arg(long, env = "LIBRARY_PIN_TRACKER_MAX_SHARD_SIZE")]
    tracker_max_shard_size: Option<String>,

    /// Optional case-insensitive keyword filter for `--swarm-tracker` (matches name, group, or infohash).
    #[arg(long, env = "LIBRARY_PIN_TRACKER_MATCH")]
    tracker_match: Option<String>,

    /// Optional collection/group allow-list for `--swarm-tracker` (comma-separated or repeatable).
    #[arg(long = "tracker-group", env = "LIBRARY_PIN_TRACKER_GROUPS", value_delimiter = ',')]
    tracker_groups: Vec<String>,

    /// Optional cap on how many rarest matching entries are imported from `--swarm-tracker` feeds.
    #[arg(long, value_name = "COUNT", env = "LIBRARY_PIN_TRACKER_LIMIT")]
    tracker_limit: Option<String>,

    /// Optional extra Nostr WebSocket relays (`wss://...`) for `--curator` manifest resolution.
    #[arg(long = "nostr-relay", env = "LIBRARY_PIN_NOSTR_RELAYS", value_delimiter = ',')]
    nostr_relays: Vec<String>,

    /// Optional extra HTTP/HTTPS/Tor `.onion` manifest mirrors for `--curator` resolution.
    #[arg(long = "mirror-url", env = "LIBRARY_PIN_MIRROR_URLS", value_delimiter = ',')]
    mirror_urls: Vec<String>,

    /// Default BEP 44 DHT salt for `--curator` resolution.
    #[arg(long, default_value = BEP44_DEFAULT_SALT, env = "LIBRARY_PIN_DHT_SALT")]
    dht_salt: String,

    /// Optional SOCKS5h proxy (`host:port`, e.g. Tor `127.0.0.1:9050`) for anonymous manifest/pack/tracker fetches.
    #[arg(long, env = "LIBRARY_PIN_MANIFEST_PROXY")]
    manifest_proxy: Option<String>,

    /// Target minimum distinct seeders per shard before volunteers deprioritize it (BEP 33).
    #[arg(long, default_value_t = 10)]
    target_redundancy: u32,

    /// Over-replicated seeder count above which pinned shards may be evicted to rescue endangered shards.
    #[arg(long, default_value_t = 25)]
    eviction_surplus: u32,

    /// Optional upload bandwidth cap in KiB/s (`0` = unlimited).
    #[arg(long, default_value_t = 0, env = "LIBRARY_PIN_UPLOAD_LIMIT_KBPS")]
    upload_limit_kbps: u32,

    /// Optional download bandwidth cap in KiB/s (`0` = unlimited).
    #[arg(long, default_value_t = 0, env = "LIBRARY_PIN_DOWNLOAD_LIMIT_KBPS")]
    download_limit_kbps: u32,

    /// Repeatable DHT bootstrap endpoints (`host:port`).
    #[arg(long = "dht-bootstrap")]
    dht_bootstrap: Vec<String>,

    /// Enable isolated loopback DHT mode (for local Kademlia test meshes with `--transport clearnet`).
    #[arg(long)]
    dht_loopback: bool,

    /// Seconds between rebalance & kill-switch verification cycles in daemon mode.
    #[arg(long, default_value_t = 300)]
    interval_secs: u64,

    /// Privacy transport probe timeout in seconds.
    #[arg(long, default_value_t = 5)]
    probe_timeout_secs: u64,

    /// Run strict privacy transport pre-flight check only and exit with JSON report.
    #[arg(long)]
    probe_only: bool,

    /// Run a single rebalance cycle, emit JSON report to stdout, and exit.
    #[arg(long)]
    once: bool,

    /// Optional seconds to wait for newly pinned shards to complete & enter seeding state (with `--once`).
    #[arg(long)]
    wait_for_seed_secs: Option<u64>,

    /// Optional bind address (`host:port`, e.g. `127.0.0.1:8787`) for the built-in read-only
    /// HTML status dashboard (`/`), JSON telemetry (`/api/status`), and health probe (`/healthz`).
    #[arg(long, value_name = "HOST:PORT", env = "LIBRARY_PIN_WEB_UI")]
    web_ui: Option<String>,
}

fn parse_host_port(spec: &str, flag: &str) -> Result<(String, u16)> {
    let (host, port_str) = spec
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("invalid {flag} '{spec}' (expected host:port)"))?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow!("invalid port in {flag} '{spec}'"))?;
    Ok((host.to_owned(), port))
}

fn build_transport(cli: &Cli) -> Result<PrivacyTransport> {
    match cli.transport {
        TransportMode::I2p => {
            let (sam_host, sam_port) = parse_host_port(&cli.i2p_sam, "--i2p-sam")?;
            Ok(PrivacyTransport::I2pSam {
                sam_host,
                sam_port,
                inbound_quantity: 3,
                outbound_quantity: 3,
                inbound_length: cli.i2p_hops,
                outbound_length: cli.i2p_hops,
            })
        }
        TransportMode::Socks5 => {
            let spec = cli
                .socks5_proxy
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("--socks5-proxy <host:port> is required for --transport socks5"))?;
            let (host, port) = parse_host_port(spec, "--socks5-proxy")?;
            let username = cli
                .socks5_user
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let password = cli
                .socks5_pass
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            Ok(PrivacyTransport::Socks5 {
                host,
                port,
                username,
                password,
                enable_dht: false,
            })
        }
        TransportMode::Wireguard => Ok(PrivacyTransport::WireGuardInterface {
            interface: cli.wg_interface.clone(),
            listen_port: cli.listen_port,
            enable_dht: true,
        }),
        TransportMode::Clearnet => {
            let listen = if cli.dht_loopback {
                format!("127.0.0.1:{}", cli.listen_port)
            } else {
                format!("0.0.0.0:{}", cli.listen_port)
            };
            Ok(PrivacyTransport::Clearnet {
                listen_interfaces: listen,
                enable_dht: true,
                dht_loopback_mode: cli.dht_loopback,
            })
        }
    }
}

fn collect_cycle_candidates(
    catalog_path: Option<&PathBuf>,
    curator_resolver: Option<&CuratorCatalogResolver>,
    tracker_resolver: Option<&SwarmTrackerCatalogResolver>,
    daemon: &PinDaemon,
) -> Result<Vec<SwarmCandidate>> {
    let mut combined = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if let Some(path) = catalog_path {
        for cand in load_candidates_from_path(path)? {
            if seen.insert(cand.infohash.to_ascii_lowercase()) {
                combined.push(cand);
            }
        }
    }

    if let Some(resolver) = curator_resolver {
        let summary = resolver.resolve_candidates(daemon.session())?;
        for fail in &summary.failures {
            warn!(detail = %fail, "curator resolution warning");
        }
        for cand in summary.candidates {
            if seen.insert(cand.infohash.to_ascii_lowercase()) {
                combined.push(cand);
            }
        }
    }

    if let Some(resolver) = tracker_resolver {
        let summary = resolver.resolve_candidates();
        for fail in &summary.failures {
            warn!(detail = %fail, "swarm tracker feed warning");
        }
        for cand in summary.candidates {
            if seen.insert(cand.infohash.to_ascii_lowercase()) {
                combined.push(cand);
            }
        }
    }

    Ok(combined)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let budget_bytes = parse_byte_budget(&cli.disk_budget)?;
    let transport = build_transport(&cli)?;
    let probe_timeout = Duration::from_secs(cli.probe_timeout_secs);

    if cli.probe_only {
        let supervisor = KillSwitchSupervisor::new(transport, probe_timeout, true);
        let status = supervisor.preflight_check()?;
        let out = serde_json::json!({
            "disk_budget_bytes": budget_bytes,
            "privacy_health": status,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let catalog_path = cli
        .catalog
        .as_ref()
        .filter(|p| !p.as_os_str().is_empty())
        .cloned();
    let raw_curators: Vec<String> = cli
        .curators
        .iter()
        .flat_map(|item| item.lines())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let raw_trackers: Vec<String> = cli
        .swarm_trackers
        .iter()
        .flat_map(|item| item.lines())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let extra_relays: Vec<String> = cli
        .nostr_relays
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let extra_mirrors: Vec<String> = cli
        .mirror_urls
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let manifest_proxy = cli
        .manifest_proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    if catalog_path.is_none() && raw_curators.is_empty() && raw_trackers.is_empty() {
        bail!(
            "provide --curator <pk:...|raivo://...|pack.json>, --swarm-tracker <url_or_path>, and/or --catalog <path> (unless --probe-only is set)"
        );
    }

    let effective_pack_proxy = match &transport {
        PrivacyTransport::Socks5 { host, port, .. } => Some(format!("{host}:{port}")),
        _ => manifest_proxy.clone(),
    };

    let curator_resolver = if !raw_curators.is_empty() {
        let mut specs = Vec::new();
        for raw in &raw_curators {
            specs.extend(parse_curator_specs(
                raw,
                &cli.dht_salt,
                &extra_relays,
                &extra_mirrors,
                effective_pack_proxy.as_deref(),
                Duration::from_secs(15),
            )?);
        }
        info!(curators = specs.len(), "configured zero-file curator auto-resolution");
        Some(CuratorCatalogResolver::new(
            &cli.storage_dir,
            specs,
            transport.clone(),
            manifest_proxy.clone(),
            Duration::from_secs(15),
        ))
    } else {
        None
    };

    let tracker_resolver = if !raw_trackers.is_empty() {
        let parse_opt_u32 = |opt: Option<&str>, flag: &str| -> Result<Option<u32>> {
            match opt.map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => Ok(Some(
                    raw.parse::<u32>()
                        .map_err(|_| anyhow!("invalid {flag} '{raw}' (expected non-negative integer)"))?,
                )),
                None => Ok(None),
            }
        };
        let parse_opt_usize = |opt: Option<&str>, flag: &str| -> Result<Option<usize>> {
            match opt.map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => Ok(Some(
                    raw.parse::<usize>()
                        .map_err(|_| anyhow!("invalid {flag} '{raw}' (expected non-negative integer)"))?,
                )),
                None => Ok(None),
            }
        };
        let min_seeders = parse_opt_u32(cli.tracker_min_seeders.as_deref(), "--tracker-min-seeders")?;
        let max_seeders = parse_opt_u32(cli.tracker_max_seeders.as_deref(), "--tracker-max-seeders")?;
        let tracker_limit = parse_opt_usize(cli.tracker_limit.as_deref(), "--tracker-limit")?;
        let max_size_bytes = match cli
            .tracker_max_shard_size
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(
                parse_human_size_bytes(raw)
                    .ok_or_else(|| anyhow!("invalid --tracker-max-shard-size '{raw}'"))?,
            ),
            None => None,
        };
        let tracker_match = cli
            .tracker_match
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let tracker_filter = SwarmTrackerFilter {
            min_seeders,
            max_seeders,
            min_size_bytes: None,
            max_size_bytes,
            match_query: tracker_match,
            groups: cli
                .tracker_groups
                .iter()
                .map(|g| g.trim().to_owned())
                .filter(|g| !g.is_empty())
                .collect(),
            limit: tracker_limit,
            sort_rarest_first: true,
        };
        info!(
            sources = raw_trackers.len(),
            max_seeders = ?tracker_filter.max_seeders,
            min_seeders = ?tracker_filter.min_seeders,
            "configured swarm tracker feed importer"
        );
        Some(SwarmTrackerCatalogResolver::new(
            raw_trackers,
            tracker_filter,
            transport.clone(),
            manifest_proxy,
            Duration::from_secs(20),
        ))
    } else {
        None
    };

    let mut balancer_cfg = BalancerConfig::with_budget(budget_bytes);
    balancer_cfg.target_redundancy = cli.target_redundancy;
    balancer_cfg.eviction_surplus_threshold = cli.eviction_surplus;

    let download_limit = i32::try_from(cli.download_limit_kbps.saturating_mul(1024))
        .unwrap_or(i32::MAX);
    let upload_limit = i32::try_from(cli.upload_limit_kbps.saturating_mul(1024))
        .unwrap_or(i32::MAX);

    let mut daemon = PinDaemon::start(PinDaemonConfig {
        storage_dir: cli.storage_dir.clone(),
        transport,
        balancer: balancer_cfg,
        download_rate_limit: download_limit,
        upload_rate_limit: upload_limit,
        dht_bootstrap_nodes: cli.dht_bootstrap.clone(),
        probe_timeout,
        scrape_timeout: Duration::from_secs(5),
        auto_resume_on_recovery: true,
    })?;

    info!(
        transport = %daemon.startup_health().transport,
        detail = %daemon.startup_health().detail,
        budget_bytes,
        listen_port = daemon.listen_port(),
        "Library@Home pin-daemon started"
    );

    let web_ui_bind = cli
        .web_ui
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    if cli.once {
        let candidates = collect_cycle_candidates(
            catalog_path.as_ref(),
            curator_resolver.as_ref(),
            tracker_resolver.as_ref(),
            &daemon,
        )?;
        if candidates.is_empty() {
            bail!("configured --curator / --swarm-tracker / --catalog sources yielded zero shard candidates");
        }
        let scraper = daemon.live_bep33_scraper();
        let mut report = daemon.run_rebalance_cycle(&candidates, &scraper)?;
        if let Some(wait_secs) = cli.wait_for_seed_secs {
            let _ = daemon.wait_for_active_pins_seeding(Duration::from_secs(wait_secs))?;
            report.active_pins = daemon.state().pinned.clone();
            report.total_pinned_bytes = daemon.state().total_pinned_bytes();
        }
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let (dashboard_state, _web_ui_server): (Option<SharedDashboardState>, Option<WebUiServer>) =
        if let Some(bind_addr) = web_ui_bind {
            let initial = DashboardSnapshot::from_daemon_startup(
                &mut daemon,
                cli.upload_limit_kbps,
                cli.download_limit_kbps,
            );
            let shared = Arc::new(RwLock::new(initial));
            let server = WebUiServer::start(&bind_addr, Arc::clone(&shared))?;
            info!(
                web_ui_url = %format!("http://{}/", server.local_addr()),
                "read-only Web UI status dashboard listening"
            );
            (Some(shared), Some(server))
        } else {
            (None, None)
        };

    // Continuous daemon loop (with 3s live telemetry refresh when `--web-ui` is enabled)
    let cycle_interval = Duration::from_secs(cli.interval_secs.max(1));
    loop {
        match collect_cycle_candidates(
            catalog_path.as_ref(),
            curator_resolver.as_ref(),
            tracker_resolver.as_ref(),
            &daemon,
        ) {
            Ok(candidates) if !candidates.is_empty() => {
                let scraper = daemon.live_bep33_scraper();
                match daemon.run_rebalance_cycle(&candidates, &scraper) {
                    Ok(rep) => {
                        info!(
                            pinned = rep.active_pins.len(),
                            new_pins = rep.plan.pin.len(),
                            evicted = rep.plan.evict.len(),
                            used_bytes = rep.total_pinned_bytes,
                            "completed rebalance cycle"
                        );
                        if let Some(ref state) = dashboard_state {
                            let live = daemon.live_shard_statuses();
                            if let Ok(mut guard) = state.write() {
                                guard.record_cycle_success(&rep, live);
                            }
                        }
                    }
                    Err(err) => {
                        let kill_tripped = matches!(err, PinDaemonError::KillSwitchTripped(_));
                        error!(%err, "rebalance cycle halted (kill-switch or transport error)");
                        if let Some(ref state) = dashboard_state {
                            if let Ok(mut guard) = state.write() {
                                guard.record_cycle_error(&err.to_string(), kill_tripped);
                            }
                        }
                    }
                }
            }
            Ok(_) => {
                warn!("no shard candidates resolved in this cycle; retrying after interval");
                if let Some(ref state) = dashboard_state {
                    let live = daemon.live_shard_statuses();
                    if let Ok(mut guard) = state.write() {
                        guard.apply_live_shards(live);
                        guard.record_cycle_error(
                            "no shard candidates resolved in latest cycle",
                            false,
                        );
                    }
                }
            }
            Err(err) => {
                error!(%err, "failed to resolve pin candidates");
                if let Some(ref state) = dashboard_state {
                    if let Ok(mut guard) = state.write() {
                        guard.record_cycle_error(&err.to_string(), false);
                    }
                }
            }
        }

        if let Some(ref state) = dashboard_state {
            let next_cycle = Instant::now() + cycle_interval;
            let tick = Duration::from_secs(3);
            loop {
                let now = Instant::now();
                if now >= next_cycle {
                    break;
                }
                std::thread::sleep(tick.min(next_cycle - now));
                let live = daemon.live_shard_statuses();
                if let Ok(mut guard) = state.write() {
                    guard.apply_live_shards(live);
                }
            }
        } else {
            std::thread::sleep(cycle_interval);
        }
    }
}
