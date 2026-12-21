use std::fs;
use std::process::Command;

use reader_core::build_minimal_epub_bytes;
use serde_json::Value;
use tempfile::tempdir;

#[test]
fn publish_shard_cli_from_curator_toml_builds_signs_verifies_and_increments_sequence() {
    let bin = env!("CARGO_BIN_EXE_curator-cli");
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // 1. Prepare sources: a CSV catalog + a local books directory with a real EPUB
    let sources_dir = root.join("catalog-sources");
    let books_dir = root.join("books");
    fs::create_dir_all(&sources_dir).unwrap();
    fs::create_dir_all(&books_dir).unwrap();

    fs::write(
        sources_dir.join("books.csv"),
        "title,author,year,language,format,isbn13,url,filesize\n\
         \"El Aleph\",Jorge Luis Borges,1949,es,epub,9780142437889,https://example.org/aleph.epub,420000\n\
         \"Relativity: The Special and General Theory\",Albert Einstein,1916,en,pdf,,https://example.org/relativity.pdf,1200000\n",
    )
    .unwrap();

    let epub_bytes = build_minimal_epub_bytes(
        "The Art of Decentralized Archiving",
        "Community Librarians",
        &[("Introduction", "<p>Knowledge survives when anyone can publish a shard.</p>")],
    );
    fs::write(books_dir.join("archiving.epub"), epub_bytes).unwrap();

    // 2. Write a `curator.toml` matching the GitHub Pages Starter Kit format
    let config_path = root.join("curator.toml");
    fs::write(
        &config_path,
        r#"
# Turnkey curator shard configuration
[curator]
name = "Open World Classics"
description = "Multilingual public-domain & open-access reading shard"
maintainer = "Community Archive Guild"
mirror_url = "https://example.github.io/open-world-classics/catalog"
key = "curator.key.json"
output_dir = "site"
trust_priority = 75

[sources]
books_dirs = ["books"]
catalog_files = [
  "catalog-sources/books.csv",
]

[publish]
build_torrent = true
build_offline_sqlite = true
nostr_relays = ["wss://relay.ditto.pub"]
"#,
    )
    .unwrap();

    // 3. First publish: auto-generates keypair and builds sequence #1
    let out1 = Command::new(bin)
        .args([
            "publish-shard",
            "--config",
            config_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "publish-shard #1 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );

    let receipt1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(receipt1["sequence"].as_u64(), Some(1));
    assert_eq!(receipt1["total_documents"].as_u64(), Some(3));
    let pkarr_uri = receipt1["pkarr_uri"].as_str().unwrap().to_owned();
    assert!(pkarr_uri.starts_with("pk:"));
    assert!(receipt1["invite_uri"]
        .as_str()
        .unwrap()
        .starts_with("raivo://subscribe?"));
    assert!(root.join("curator.key.json").is_file());
    assert!(root.join("site/.nojekyll").is_file());
    assert!(root.join("site/index.html").is_file());
    assert!(root.join("site/catalog/root_manifest.json").is_file());
    assert!(root.join("site/catalog/index_manifest.json").is_file());
    assert!(root.join("site/catalog/curator-pack.json").is_file());
    assert!(root.join("site/catalog/shard.torrent").is_file());
    assert!(root.join("site/catalog/offline_catalog.sqlite.zst").is_file());

    // 4. Second publish: reuses same keypair & automatically increments sequence #1 -> #2
    let out2 = Command::new(bin)
        .args([
            "publish-shard",
            "--config",
            config_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "publish-shard #2 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );

    let receipt2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(receipt2["sequence"].as_u64(), Some(2));
    assert_eq!(receipt2["pkarr_uri"].as_str(), Some(pkarr_uri.as_str()));

    // 5. Independently verify signed root_manifest.json via `curator-cli verify`
    let verify = Command::new(bin)
        .args([
            "verify",
            "--manifest",
            root.join("site/catalog/root_manifest.json").to_str().unwrap(),
            "--pubkey",
            &pkarr_uri,
            "--min-sequence",
            "2",
        ])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "verify failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn publish_shard_cli_with_rpk_distillation_builds_packs_and_pins_zstd_dict() {
    let bin = env!("CARGO_BIN_EXE_curator-cli");
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let books_dir = root.join("books");
    fs::create_dir_all(&books_dir).unwrap();

    // Generate 4 prose-rich EPUBs (>96 KiB raw text total) so Stage A ZstdDict trains cleanly.
    for idx in 1..=4 {
        let mut body = String::new();
        for p in 1..=85 {
            body.push_str(&format!(
                "<p>Volume {idx} paragraph {p}: Preserving human literature inside canonical ASTs \
                 and piece-aligned seekable solid packs shrinks archival storage by an order of \
                 magnitude while keeping every book readable offline on consumer devices.</p>"
            ));
        }
        let epub_bytes = build_minimal_epub_bytes(
            &format!("Public Domain Monograph {idx}"),
            "Archival Collective",
            &[("Chapter 1", &body)],
        );
        fs::write(books_dir.join(format!("monograph_{idx}.epub")), epub_bytes).unwrap();
    }

    let config_path = root.join("curator.toml");
    fs::write(
        &config_path,
        r#"
[curator]
name = "Canonical RPK Classics"
description = "Distilled .rpk solid packs with pinned Stage A Zstd dictionary"
maintainer = "Open Preservation Collective"
mirror_url = "https://example.github.io/canonical-rpk-classics/catalog"
key = "curator.key.json"
output_dir = "site"
trust_priority = 85

[sources]
books_dirs = ["books"]

[rpk]
distill_rpk = true
rpk_piece_size = 65536
rpk_use_zstd_dict = true
rpk_codec_id = "raivo-dict-en-prose-v1"
rpk_enable_edition_deltas = true
rpk_max_books_per_frame = 4

[publish]
build_torrent = true
build_offline_sqlite = false
"#,
    )
    .unwrap();

    let out = Command::new(bin)
        .args(["publish-shard", "--config", config_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "publish-shard with [rpk] failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["sequence"].as_u64(), Some(1));
    assert_eq!(receipt["total_documents"].as_u64(), Some(4));

    let rpk_summary = receipt["rpk_summary"]
        .as_object()
        .expect("receipt must include rpk_summary when [rpk] distill_rpk = true");
    assert_eq!(rpk_summary["packs_built"].as_u64(), Some(1));
    assert_eq!(rpk_summary["books_packed"].as_u64(), Some(4));
    assert_eq!(rpk_summary["piece_length"].as_u64(), Some(65536));

    let pinned = rpk_summary["pinned_codecs"]
        .as_array()
        .expect("pinned_codecs array");
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0]["codec_id"].as_str(), Some("raivo-dict-en-prose-v1"));

    let pack_rel = rpk_summary["pack_files"][0].as_str().unwrap();
    assert!(root.join("site/catalog").join(pack_rel).is_file());
    assert!(root
        .join("site/catalog")
        .join(format!("{pack_rel}.torrent"))
        .is_file());
    assert!(root
        .join("site/catalog/codecs/raivo-dict-en-prose-v1.zdict")
        .is_file());
    assert!(root
        .join("site/catalog/codecs/raivo-dict-en-prose-v1.pin.json")
        .is_file());

    // Confirm signed root_manifest.json carries the pinned codec artifact and passes CLI verify.
    let manifest_json: Value = serde_json::from_slice(
        &fs::read(root.join("site/catalog/root_manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        manifest_json["payload"]["codec_artifacts"][0]["codec_id"].as_str(),
        Some("raivo-dict-en-prose-v1")
    );

    let pkarr_uri = receipt["pkarr_uri"].as_str().unwrap();
    let verify = Command::new(bin)
        .args([
            "verify",
            "--manifest",
            root.join("site/catalog/root_manifest.json").to_str().unwrap(),
            "--pubkey",
            pkarr_uri,
            "--min-sequence",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "verify of .rpk curator manifest failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr)
    );
}

