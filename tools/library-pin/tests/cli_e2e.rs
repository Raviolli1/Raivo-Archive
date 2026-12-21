//! End-to-end CLI tests for `library-pin`:
//! 1. Fail-closed I2P SAM v3 preflight rejection when SAM bridge is unreachable (zero clearnet fallback!).
//! 2. Successful I2P SAM v3.1 preflight handshake against an embedded loopback SAM bridge.
//! 3. Live loopback `--once --wait-for-seed-secs` auto-pinning cycle downloading and seeding
//!    a BitTorrent v2/hybrid shard strictly within `--disk-budget`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;
use std::time::Duration;

use libtorrent_bridge::{create_torrent, loopback_session_config, LibtorrentSession};
use pin_daemon::{PinCatalogFile, ShardTier, SwarmCandidate};
use serde_json::Value;
use tempfile::tempdir;

fn library_pin_bin() -> &'static str {
    env!("CARGO_BIN_EXE_library-pin")
}

fn run_cli(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(library_pin_bin())
        .args(args)
        .output()
        .expect("failed to execute library-pin");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn library_pin_i2p_preflight_fails_closed_when_down_and_succeeds_when_sam_bridge_is_live() {
    // Allocate and immediately drop an ephemeral port so it's guaranteed closed
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    let (ok_closed, _, stderr_closed) = run_cli(&[
        "--disk-budget",
        "500GB",
        "--transport",
        "i2p",
        "--i2p-sam",
        &format!("127.0.0.1:{closed_port}"),
        "--probe-timeout-secs",
        "1",
        "--probe-only",
    ]);
    assert!(
        !ok_closed,
        "I2P mode MUST fail closed when SAM bridge is unreachable"
    );
    assert!(
        stderr_closed.contains("refusing clearnet fallback"),
        "expected fail-closed refusal message, got: {stderr_closed}"
    );

    // Now start a live loopback I2P SAM v3.1 bridge responder
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let sam_port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && line.starts_with("HELLO VERSION") {
                let _ = reader
                    .get_mut()
                    .write_all(b"HELLO REPLY RESULT=OK VERSION=3.1\n");
                let _ = reader.get_mut().flush();
            }
        }
    });

    let (ok_live, stdout_live, stderr_live) = run_cli(&[
        "--disk-budget",
        "500GB",
        "--transport",
        "i2p",
        "--i2p-sam",
        &format!("127.0.0.1:{sam_port}"),
        "--probe-only",
    ]);
    assert!(ok_live, "I2P preflight failed: {stderr_live}");
    let v: Value = serde_json::from_str(&stdout_live).unwrap();
    assert_eq!(v["disk_budget_bytes"], 500_000_000_000u64);
    assert_eq!(v["privacy_health"]["healthy"], true);
    assert_eq!(v["privacy_health"]["transport"], "i2p-sam-v3");
}

#[test]
fn library_pin_once_pins_and_seeds_real_v2_shard_within_disk_budget() {
    let tmp = tempdir().unwrap();
    let seed_dir = tmp.path().join("origin_seed");
    let storage_dir = tmp.path().join("pin_storage");
    fs::create_dir_all(&seed_dir).unwrap();

    let payload: Vec<u8> = (0..49_152).map(|i| ((i * 19 + 5) % 251) as u8).collect();
    let shard_file = seed_dir.join("core-physics-v2.bin");
    fs::write(&shard_file, &payload).unwrap();

    let created = create_torrent(&shard_file, 16_384, false, vec![], "physics").unwrap();
    let torrent_path = tmp.path().join("core-physics-v2.torrent");
    fs::write(&torrent_path, &created.torrent_bytes).unwrap();

    let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let sh = seeder
        .add_torrent_bytes(&created.torrent_bytes, &seed_dir, true, false, false)
        .unwrap();
    seeder
        .wait_for_seeding(sh, Duration::from_secs(5))
        .unwrap();

    // Catalog includes one fitting 49 KB shard and one oversized 200 MB shard (must be skipped!)
    let catalog = PinCatalogFile {
        schema_version: 1,
        candidates: vec![
            SwarmCandidate {
                shard_id: "core-physics-v2".into(),
                infohash: created.v2_infohash.clone(),
                size_bytes: created.total_size,
                tier: ShardTier::CoreLibrary,
                torrent_path: Some(torrent_path),
                magnet_uri: None,
                web_seeds: vec![],
                direct_peers: vec![format!("127.0.0.1:{}", seeder.listen_port())],
            },
            SwarmCandidate {
                shard_id: "oversized-shard".into(),
                infohash: "ff".repeat(32),
                size_bytes: 200_000_000,
                tier: ShardTier::CommunityShard,
                torrent_path: None,
                magnet_uri: None,
                web_seeds: vec![],
                direct_peers: vec![],
            },
        ],
    };
    let catalog_path = tmp.path().join("catalog.json");
    fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).unwrap()).unwrap();

    let (ok, stdout, stderr) = run_cli(&[
        "--disk-budget",
        "10MB",
        "--transport",
        "clearnet",
        "--dht-loopback",
        "--catalog",
        catalog_path.to_str().unwrap(),
        "--storage-dir",
        storage_dir.to_str().unwrap(),
        "--once",
        "--wait-for-seed-secs",
        "10",
    ]);
    assert!(ok, "library-pin --once failed: {stderr}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rep["plan"]["pin"].as_array().unwrap().len(), 1);
    assert_eq!(rep["plan"]["pin"][0]["shard_id"], "core-physics-v2");
    assert_eq!(rep["active_pins"][0]["is_seeding"], true);
    assert_eq!(rep["total_pinned_bytes"], created.total_size);
    assert!(storage_dir.join("pin_state.json").is_file());
    assert_eq!(
        fs::read(
            storage_dir
                .join("shards")
                .join("core-physics-v2")
                .join("core-physics-v2.bin")
        )
        .unwrap(),
        payload
    );
}

#[test]
fn library_pin_swarm_tracker_filters_and_schedules_endangered_swarms() {
    let tmp = tempdir().unwrap();
    let storage_dir = tmp.path().join("tracker_pin_storage");
    let feed_path = tmp.path().join("ator_feed.json");

    fs::write(
        &feed_path,
        r#"{
            "torrents": [
                {
                    "name": "endangered_scimag_001.zip",
                    "infohash": "1111111111111111111111111111111111111111",
                    "size": "1 MB",
                    "seeders": 1,
                    "group": "scimag"
                },
                {
                    "name": "healthy_popular_002.zip",
                    "infohash": "2222222222222222222222222222222222222222",
                    "size": "1 MB",
                    "seeders": 85,
                    "group": "scimag"
                },
                {
                    "name": "too_big_endangered_003.zip",
                    "infohash": "3333333333333333333333333333333333333333",
                    "size": "500 GB",
                    "seeders": 1,
                    "group": "scimag"
                }
            ]
        }"#,
    )
    .unwrap();

    let (ok, stdout, stderr) = run_cli(&[
        "--disk-budget",
        "10MB",
        "--transport",
        "clearnet",
        "--dht-loopback",
        "--swarm-tracker",
        feed_path.to_str().unwrap(),
        "--tracker-max-seeders",
        "3",
        "--tracker-max-shard-size",
        "5MB",
        "--storage-dir",
        storage_dir.to_str().unwrap(),
        "--once",
    ]);
    assert!(ok, "library-pin --swarm-tracker --once failed: {stderr}");
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    let pinned = rep["plan"]["pin"].as_array().unwrap();
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0]["shard_id"], "endangered_scimag_001.zip");
    assert_eq!(
        pinned[0]["infohash"],
        "1111111111111111111111111111111111111111"
    );
}
