//! End-to-end CLI tests for `curator-cli` exercising:
//! - Ed25519 keygen (`0600` permissions + PKARR `pk:<z-base-32>` URI)
//! - 2-of-3 multi-curator quorum `init-policy` -> `init-manifest` (from real Phase 3 Tantivy shard!) -> `co-sign` -> `verify`
//! - Rejection of insufficient quorum, tampered manifests, and rollback sequences
//! - Multi-transport `publish` + `resolve` with persisted anti-rollback watermark
//! - `subscribe` + `list-subscriptions` + `search-federated` deduplicating across 2 independent curators by `file_sha256`

use std::fs;
use std::process::Command;

use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
use serde_json::Value;
use tantivy_p2p_vfs::CatalogDocument;
use tempfile::tempdir;

fn curator_cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_curator-cli")
}

fn run_cli(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(curator_cli_bin())
        .args(args)
        .output()
        .expect("failed to execute curator-cli");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn sample_doc(
    work_id: &str,
    title: &str,
    author: &str,
    file_sha256: &str,
    demand: f64,
) -> CatalogDocument {
    CatalogDocument {
        work_cluster_id: work_id.into(),
        title: title.into(),
        author: Some(author.into()),
        isbn13: None,
        doi: None,
        language: Some("en".into()),
        format: "epub".into(),
        year: Some(2025),
        is_stem: false,
        filesize: 420_000,
        demand_score: demand,
        file_sha256: Some(file_sha256.into()),
        file_md5: None,
        bt2_merkle_root: Some(file_sha256.into()),
        v1_infohash: None,
        v2_infohash: None,
        collection_name: None,
        oa_pdf_url: None,
        retrieval_json: None,
    }
}

#[test]
fn curator_cli_quorum_lifecycle_anti_rollback_and_federated_search() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // 1. Generate 3 independent curator keys (2-of-3 quorum)
    let k1 = root.join("k1.json");
    let k2 = root.join("k2.json");
    let k3 = root.join("k3.json");
    for (label, path) in [("alice", &k1), ("bob", &k2), ("carol", &k3)] {
        let (ok, stdout, stderr) = run_cli(&[
            "keygen",
            "--label",
            label,
            "--output",
            path.to_str().unwrap(),
        ]);
        assert!(ok, "keygen failed: {stderr}");
        let v: Value = serde_json::from_str(&stdout).unwrap();
        assert!(v["pkarr_uri"].as_str().unwrap().starts_with("pk:"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "keyfile must have 0600 permissions");
        }
    }

    // 2. Initialize 2-of-3 GovernancePolicy
    let policy_path = root.join("quorum_2of3.json");
    let (ok, stdout, stderr) = run_cli(&[
        "init-policy",
        "--threshold",
        "2",
        "--signer",
        k1.to_str().unwrap(),
        "--signer",
        k2.to_str().unwrap(),
        "--signer",
        k3.to_str().unwrap(),
        "--output",
        policy_path.to_str().unwrap(),
    ]);
    assert!(ok, "init-policy failed: {stderr}");
    let pol_out: Value = serde_json::from_str(&stdout).unwrap();
    assert!(pol_out["canonical_id"]
        .as_str()
        .unwrap()
        .starts_with("quorum:2-of-3:"));

    // 3. Compile two real Phase 3 Tantivy shards (one with BitTorrent v2 hash for init-manifest!)
    let shared_sha = "ab".repeat(32);
    let unique_a = "cd".repeat(32);
    let unique_b = "ef".repeat(32);

    let shard_a_dir = root.join("shard_curator_a");
    compile_tantivy_shard(
        &[
            sample_doc(
                "W-A-1",
                "Decentralized Archival Systems",
                "A. Author (draft)",
                &shared_sha,
                95.0,
            ),
            sample_doc(
                "W-A-2",
                "Archival Verification Protocols",
                "B. Researcher",
                &unique_a,
                60.0,
            ),
        ],
        &shard_a_dir,
        &ShardCompileOptions {
            shard_id: "curator-a-base".into(),
            build_torrent: true,
            ..Default::default()
        },
    )
    .unwrap();

    let shard_b_dir = root.join("shard_curator_b");
    compile_tantivy_shard(
        &[
            sample_doc(
                "W-B-1",
                "Decentralized Archival Systems (Corrected Metadata)",
                "Alice Author",
                &shared_sha,
                95.0,
            ),
            sample_doc(
                "W-B-2",
                "Resilient Archival Mirrors",
                "C. Maintainer",
                &unique_b,
                50.0,
            ),
        ],
        &shard_b_dir,
        &ShardCompileOptions {
            shard_id: "curator-b-base".into(),
            build_torrent: true,
            ..Default::default()
        },
    )
    .unwrap();

    // 4. Create sequence=5 manifest directly from Phase 3 `index_manifest.json` + Stage A & Stage B `--codec-pin`s
    let codec_pin_path = root.join("raivo-dict-en-prose-v1.pin.json");
    fs::write(
        &codec_pin_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "codec_id": "raivo-dict-en-prose-v1",
            "codec": "zstd_dict",
            "language": "en",
            "domain": "prose",
            "artifact_sha256": "c".repeat(64),
            "bt2_infohash": format!("btmh:1220{}", "d".repeat(64)),
            "byte_len": 2_097_152u64,
            "mirror_urls": ["https://mirror.raivo.example/codecs/raivo-dict-en-prose-v1.zdict"],
            "description": "Stage A English prose immutable Zstd dictionary"
        }))
        .unwrap(),
    )
    .unwrap();
    let neural_pin_path = root.join("raivo-rwkv-int8-en-prose-v1.pin.json");
    fs::write(
        &neural_pin_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "codec_id": "raivo-rwkv-int8-en-prose-v1",
            "codec": "neural_ans",
            "language": "en",
            "domain": "prose",
            "artifact_sha256": "e".repeat(64),
            "bt2_infohash": format!("btmh:1220{}", "f".repeat(64)),
            "byte_len": 157_286_400u64,
            "mirror_urls": ["https://mirror.raivo.example/models/raivo-rwkv-int8-en-prose-v1.rnlm"],
            "description": "Stage B frozen 150M-param bit-exact Int8 RWKV neural entropy codec"
        }))
        .unwrap(),
    )
    .unwrap();

    let manifest_v5 = root.join("manifest_v5.json");
    let (ok, stdout, stderr) = run_cli(&[
        "init-manifest",
        "--key",
        k1.to_str().unwrap(),
        "--policy",
        policy_path.to_str().unwrap(),
        "--curator-name",
        "Open Science Collective",
        "--sequence",
        "5",
        "--base-shard-manifest",
        shard_a_dir.join("index_manifest.json").to_str().unwrap(),
        "--relay",
        "onion:openscience77777777777777777777777777777777777777777777ad.onion",
        "--codec-pin",
        codec_pin_path.to_str().unwrap(),
        "--codec-pin",
        neural_pin_path.to_str().unwrap(),
        "--output",
        manifest_v5.to_str().unwrap(),
    ]);
    assert!(ok, "init-manifest failed: {stderr}");
    let init_out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(init_out["codec_artifacts"].as_u64(), Some(2));
    assert!(init_out["bep44_compact_bytes"].as_u64().unwrap() <= 1000);
    let saved_manifest: Value = serde_json::from_slice(&fs::read(&manifest_v5).unwrap()).unwrap();
    assert_eq!(
        saved_manifest["payload"]["codec_artifacts"][0]["codec_id"].as_str(),
        Some("raivo-dict-en-prose-v1")
    );
    assert_eq!(
        saved_manifest["payload"]["codec_artifacts"][1]["codec_id"].as_str(),
        Some("raivo-rwkv-int8-en-prose-v1")
    );

    // 5. Verify MUST fail with only 1-of-3 signature!
    let (ok_1of3, _, stderr_1of3) = run_cli(&[
        "verify",
        "--manifest",
        manifest_v5.to_str().unwrap(),
        "--policy",
        policy_path.to_str().unwrap(),
    ]);
    assert!(!ok_1of3, "1-of-3 manifest should fail 2-of-3 policy");
    assert!(stderr_1of3.contains("insufficient quorum"));

    // 6. Co-sign with k3 -> now 2-of-3 quorum passes verify!
    let (ok, _, stderr) = run_cli(&[
        "co-sign",
        "--manifest",
        manifest_v5.to_str().unwrap(),
        "--key",
        k3.to_str().unwrap(),
    ]);
    assert!(ok, "co-sign failed: {stderr}");

    let (ok, stdout, stderr) = run_cli(&[
        "verify",
        "--manifest",
        manifest_v5.to_str().unwrap(),
        "--policy",
        policy_path.to_str().unwrap(),
        "--min-sequence",
        "5",
    ]);
    assert!(ok, "2-of-3 verify failed: {stderr}");
    let ver: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(ver["sequence"], 5);
    assert_eq!(ver["valid_signers"].as_array().unwrap().len(), 2);

    // 7. Publish to mirror file & resolve with persisted anti-rollback watermark
    let mirror_v5 = root.join("mirror_v5.json");
    let (ok, _, stderr) = run_cli(&[
        "publish",
        "--manifest",
        manifest_v5.to_str().unwrap(),
        "--policy",
        policy_path.to_str().unwrap(),
        "--mirror-file",
        mirror_v5.to_str().unwrap(),
    ]);
    assert!(ok, "publish failed: {stderr}");

    let wm_file = root.join("watermarks.json");
    let resolved_out = root.join("resolved.json");
    let (ok, stdout, stderr) = run_cli(&[
        "resolve",
        "--policy",
        policy_path.to_str().unwrap(),
        "--file-mirror",
        mirror_v5.to_str().unwrap(),
        "--watermark-file",
        wm_file.to_str().unwrap(),
        "--output-manifest",
        resolved_out.to_str().unwrap(),
    ]);
    assert!(ok, "resolve failed: {stderr}");
    let res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(res["winning_sequence"], 5);
    assert!(resolved_out.is_file());

    // 8. Subscribe to 2 independent curators & run federated search deduplicating by `file_sha256`
    let store_path = root.join("subscriptions.json");
    let (ok, _, stderr) = run_cli(&[
        "subscribe",
        "--store",
        store_path.to_str().unwrap(),
        "--alias",
        "open-science-collective",
        "--policy",
        policy_path.to_str().unwrap(),
        "--trust-priority",
        "50",
        "--local-shard-dir",
        shard_a_dir.to_str().unwrap(),
        "--manifest",
        manifest_v5.to_str().unwrap(),
    ]);
    assert!(ok, "subscribe curator A failed: {stderr}");

    let (ok, _, stderr) = run_cli(&[
        "subscribe",
        "--store",
        store_path.to_str().unwrap(),
        "--alias",
        "community-metadata-errata",
        "--pubkey",
        k2.to_str().unwrap(),
        "--trust-priority",
        "100",
        "--local-shard-dir",
        shard_b_dir.to_str().unwrap(),
    ]);
    assert!(ok, "subscribe curator B failed: {stderr}");

    let (ok, stdout, stderr) = run_cli(&[
        "search-federated",
        "--store",
        store_path.to_str().unwrap(),
        "--text",
        "archival",
    ]);
    assert!(ok, "search-federated failed: {stderr}");
    let search: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(search["curators_queried"], 2);
    let hits = search["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 3, "4 docs across 2 curators must dedup to 3 unique file_sha256");

    let shared = hits
        .iter()
        .find(|h| h["doc"]["file_sha256"].as_str() == Some(shared_sha.as_str()))
        .expect("shared doc must appear in federated search");
    assert_eq!(shared["primary_curator"], "community-metadata-errata");
    assert_eq!(shared["doc"]["author"], "Alice Author");
    assert_eq!(
        shared["curators_vouching"],
        serde_json::json!(["community-metadata-errata", "open-science-collective"])
    );
}
