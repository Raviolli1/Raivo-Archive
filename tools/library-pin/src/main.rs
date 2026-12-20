//! `library-pin` — Headless `Library@Home` Volunteer Auto-Pinning Daemon CLI.
//!
//! Configured with a single intuitive invocation matching the architecture spec:
//! ```bash
//! library-pin --disk-budget 500GB --transport i2p
//! ```

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use clap::{Parser, ValueEnum};
use pin_daemon::{
    load_candidates_from_path, parse_byte_budget, BalancerConfig, KillSwitchSupervisor, PinDaemon,
    PinDaemonConfig, PrivacyTransport,
};
use tracing::{error, info};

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
    about = "Library@Home headless auto-pinning daemon with BEP 33 rarity balancing and fail-closed privacy transports"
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
    #[arg(long, default_value_t = 0)]
    listen_port: u16,

    /// Persistent storage directory for pinned shards and atomic `pin_state.json`.
    #[arg(long, default_value = "./library_pin_data", env = "LIBRARY_PIN_STORAGE_DIR")]
    storage_dir: PathBuf,

    /// Path to a `.torrent` directory, `PinCatalogFile` JSON, or Phase 4 `SignedRootManifest` JSON.
    #[arg(long, env = "LIBRARY_PIN_CATALOG")]
    catalog: Option<PathBuf>,

    /// Target minimum distinct seeders per shard before volunteers deprioritize it (BEP 33).
    #[arg(long, default_value_t = 10)]
    target_redundancy: u32,

    /// Over-replicated seeder count above which pinned shards may be evicted to rescue endangered shards.
    #[arg(long, default_value_t = 25)]
    eviction_surplus: u32,

    /// Optional upload bandwidth cap in KiB/s (`0` = unlimited).
    #[arg(long, default_value_t = 0)]
    upload_limit_kbps: u32,

    /// Optional download bandwidth cap in KiB/s (`0` = unlimited).
    #[arg(long, default_value_t = 0)]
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
                .ok_or_else(|| anyhow!("--socks5-proxy <host:port> is required for --transport socks5"))?;
            let (host, port) = parse_host_port(spec, "--socks5-proxy")?;
            Ok(PrivacyTransport::Socks5 {
                host,
                port,
                username: cli.socks5_user.clone(),
                password: cli.socks5_pass.clone(),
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
        .ok_or_else(|| anyhow!("--catalog <path> is required unless --probe-only is set"))?;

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

    if cli.once {
        let candidates = load_candidates_from_path(catalog_path)?;
        if candidates.is_empty() {
            bail!("catalog {} contains zero shard candidates", catalog_path.display());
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

    // Continuous headless daemon loop
    loop {
        match load_candidates_from_path(catalog_path) {
            Ok(candidates) => {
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
                    }
                    Err(err) => {
                        error!(%err, "rebalance cycle halted (kill-switch or transport error)");
                    }
                }
            }
            Err(err) => {
                error!(%err, path = %catalog_path.display(), "failed to reload pin catalog");
            }
        }
        std::thread::sleep(Duration::from_secs(cli.interval_secs.max(1)));
    }
}
