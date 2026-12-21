use std::fs;
use std::process::Command;

use container_index::bencode::OwnedBencode;
use container_index::tar::build_test_tar;
use container_index::zip::build_test_zip;
use sha1::{Digest as _, Sha1};
use tempfile::tempdir;

#[test]
fn cli_index_inspect_and_verify_slice_end_to_end() {
    let dir = tempdir().unwrap();
    let torrents_dir = dir.path().join("torrents");
    let data_dir = dir.path().join("data");
    let pack_dir = data_dir.join("cli_pack");
    fs::create_dir_all(&torrents_dir).unwrap();
    fs::create_dir_all(&pack_dir).unwrap();

    let book_bytes = b"Elementary Principles of Statistical Mechanics - Gibbs ".repeat(400);
    let paper_bytes = b"A Mathematical Theory of Communication - Shannon ".repeat(500);

    let tar_bytes = build_test_tar(&[("gibbs_1902.epub", &book_bytes)]);
    let zip_bytes = build_test_zip(&[("shannon_1948.pdf", &paper_bytes, true)]);

    fs::write(pack_dir.join("books.tar"), &tar_bytes).unwrap();
    fs::write(pack_dir.join("papers.zip"), &zip_bytes).unwrap();

    let piece_len = 16_384u32;
    let mut stream = Vec::new();
    stream.extend_from_slice(&tar_bytes);
    stream.extend_from_slice(&zip_bytes);
    let mut pieces = Vec::new();
    for chunk in stream.chunks(piece_len as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }

    let info = OwnedBencode::Dict(vec![
        (b"name".to_vec(), OwnedBencode::bytes("cli_pack")),
        (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
        (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
        (
            b"files".to_vec(),
            OwnedBencode::List(vec![
                OwnedBencode::Dict(vec![
                    (b"length".to_vec(), OwnedBencode::Int(tar_bytes.len() as i64)),
                    (
                        b"path".to_vec(),
                        OwnedBencode::List(vec![OwnedBencode::bytes("books.tar")]),
                    ),
                ]),
                OwnedBencode::Dict(vec![
                    (b"length".to_vec(), OwnedBencode::Int(zip_bytes.len() as i64)),
                    (
                        b"path".to_vec(),
                        OwnedBencode::List(vec![OwnedBencode::bytes("papers.zip")]),
                    ),
                ]),
            ]),
        ),
    ]);
    let torrent_path = torrents_dir.join("cli_pack.torrent");
    fs::write(
        &torrent_path,
        OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_container-indexer");
    let parquet_out = dir.path().join("offsets.parquet");
    let jsonl_out = dir.path().join("offsets.jsonl");

    // 1. Run `inspect-torrent --json`
    let inspect = Command::new(bin)
        .args(["inspect-torrent", "--json"])
        .arg(&torrent_path)
        .output()
        .unwrap();
    assert!(
        inspect.status.success(),
        "inspect-torrent failed: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let inspect_json: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(inspect_json["name"], "cli_pack");
    assert_eq!(inspect_json["real_file_count"], 2);

    // 2. Run `index --hash-payloads --require-containers`
    let index = Command::new(bin)
        .args(["index", "--hash-payloads", "--require-containers"])
        .arg("--torrents")
        .arg(&torrents_dir)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--output")
        .arg(&parquet_out)
        .arg("--jsonl-output")
        .arg(&jsonl_out)
        .output()
        .unwrap();
    assert!(
        index.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&index.stderr)
    );
    assert!(parquet_out.is_file());
    assert!(jsonl_out.is_file());

    // 3. Run `verify-slice` on the DEFLATE ZIP entry and compare extracted bytes!
    let extracted_paper = dir.path().join("extracted_shannon.pdf");
    let verify = Command::new(bin)
        .args(["verify-slice", "--match-path", "shannon_1948.pdf"])
        .arg("--index")
        .arg(&parquet_out)
        .arg("--torrent")
        .arg(&torrent_path)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--extract-to")
        .arg(&extracted_paper)
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "verify-slice failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verify_json: serde_json::Value = serde_json::from_slice(&verify.stdout).unwrap();
    assert_eq!(verify_json["status"], "verified");
    assert_eq!(verify_json["container_type"], "zip");
    assert_eq!(fs::read(&extracted_paper).unwrap(), paper_bytes);
}

#[test]
fn cli_harvest_bep9_zip_tail_and_catalog_export() {
    use libtorrent_bridge::{loopback_session_config, LibtorrentSession};
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let seed_dir = dir.path().join("seed");
    let saved_torrents = dir.path().join("saved_torrents");
    fs::create_dir_all(&seed_dir).unwrap();

    let filler: Vec<u8> = (0..120_000).map(|i| ((i * 7 + 1) % 251) as u8).collect();
    let paper = b"Zero-Full-Download Remote ZIP Tail Harvesting Paper ".repeat(300);
    let zip_bytes = build_test_zip(&[
        ("padding.bin", &filler, false),
        ("articles/paper.pdf", &paper, true),
    ]);
    fs::write(seed_dir.join("remote_archive.zip"), &zip_bytes).unwrap();

    let piece_len = 16_384u32;
    let mut pieces = Vec::new();
    for chunk in zip_bytes.chunks(piece_len as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }
    let info = OwnedBencode::Dict(vec![
        (b"length".to_vec(), OwnedBencode::Int(zip_bytes.len() as i64)),
        (b"name".to_vec(), OwnedBencode::bytes("remote_archive.zip")),
        (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
        (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
    ]);
    let torrent_bytes = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
    let meta = container_index::TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let v1_ih = meta.v1_infohash_hex().unwrap();

    // Seed over loopback
    let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let sh = seeder
        .add_torrent_bytes(&torrent_bytes, &seed_dir, true, false, false)
        .unwrap();
    seeder.wait_for_seeding(sh, Duration::from_secs(10)).unwrap();
    let peer = format!("127.0.0.1:{}", seeder.listen_port());

    // Create a mock swarm tracker feed JSON with 1 endangered swarm (ours) + 1 over-seeded swarm
    let tracker_path = dir.path().join("swarm_tracker.json");
    fs::write(
        &tracker_path,
        serde_json::json!({
            "torrents": [
                {
                    "name": "remote_archive.zip",
                    "infohash": v1_ih,
                    "size_bytes": zip_bytes.len(),
                    "seeders": 2,
                    "group": "scimag"
                },
                {
                    "name": "popular_ignored.zip",
                    "infohash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "size_bytes": 1000000,
                    "seeders": 80,
                    "group": "scimag"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_container-indexer");
    let parquet_out = dir.path().join("harvested.parquet");
    let catalog_out = dir.path().join("pin_catalog.json");

    let harvest = Command::new(bin)
        .args([
            "harvest",
            "--tracker",
            tracker_path.to_str().unwrap(),
            "--max-seeders",
            "5",
            "--peer",
            &peer,
            "--output",
            parquet_out.to_str().unwrap(),
            "--save-torrents-dir",
            saved_torrents.to_str().unwrap(),
            "--pin-catalog-output",
            catalog_out.to_str().unwrap(),
            "--timeout-secs",
            "20",
        ])
        .output()
        .unwrap();
    assert!(
        harvest.status.success(),
        "harvest failed: {}",
        String::from_utf8_lossy(&harvest.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&harvest.stdout).unwrap();
    assert_eq!(summary["torrents_harvested"], 1);
    assert_eq!(summary["records_emitted"], 2);
    assert!(
        summary["zip_tail_bytes_downloaded"].as_u64().unwrap() < zip_bytes.len() as u64,
        "expected tail-only download"
    );

    let records = container_index::read_records_parquet(&parquet_out).unwrap();
    assert_eq!(records.len(), 2);
    assert!(records
        .iter()
        .any(|r| r.inner_path.as_deref() == Some("articles/paper.pdf")));

    let catalog: pin_daemon::PinCatalogFile =
        serde_json::from_slice(&fs::read(&catalog_out).unwrap()).unwrap();
    assert_eq!(catalog.candidates.len(), 1);
    assert_eq!(catalog.candidates[0].infohash, v1_ih);
    assert!(catalog.candidates[0].torrent_path.as_ref().unwrap().is_file());
}
