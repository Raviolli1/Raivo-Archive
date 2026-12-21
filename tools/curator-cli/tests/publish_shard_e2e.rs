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
