//! End-to-end Stage A Pluggable Codec (`ZstdDict`) lifecycle integration test & benchmark:
//! 1. `core-distiller train-dict` trains an immutable English prose dictionary (`raivo-dict-en-prose-v1`),
//!    packages `raivo-dict-en-prose-v1.zdict.torrent` (pure BEP 52 v2), emits `raivo-dict-en-prose-v1.pin.json`,
//!    and benchmarks raw EPUB vs `.rbk` vs plain Zstd vs `ZstdDict` + decompression latency.
//! 2. Pins `raivo-dict-en-prose-v1.pin.json` inside an Ed25519-signed `SignedRootManifest` and verifies tamper rejection.
//! 3. `core-distiller distill-rpk --dict-dir ...` builds a piece-aligned `.rpk` swarm referencing the
//!    pinned external dictionary with `dict_len == 0` (zero per-shard duplication!).
//! 4. Live `libtorrent-rasterbar` seeder seeds BOTH `raivo-dict-en-prose-v1.zdict.torrent` AND the `.rpk` swarm.
//! 5. Reader node fetches & SHA-256-verifies `raivo-dict-en-prose-v1` ONCE via BitTorrent v2 into `CasStore`,
//!    then wire-slices books (including an `EditionDelta` sibling) in **STRICTLY 1 PIECE** (`raw_network_bytes == piece_size`,
//!    ZERO Piece 0 fetch, ZERO `rpk_dict` on `FetchRequest`)!

use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::process::Command;
use std::time::{Duration, Instant};

use archive_schema::{CompressionFlag, ContainerType};
use base64::Engine as _;
use bt_slicer::{FetchRequest, FetchTier, HybridArchiveClient};
use canonical_ir::decode_rbook;
use container_index::rpk::{RpkHeader, RPK_FLAG_EXTERNAL_CODEC_DICT};
use container_index::{parse_rpk_dictionary_from_piece0, read_records_parquet};
use corpus_pack::RpkReader;
use crc32fast::Hasher as Crc32Hasher;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use libtorrent_bridge::{loopback_session_config, LibtorrentSession};
use manifest::{
    CodecArtifactPin, CodecKind, CuratorKeypair, GovernancePolicy, RootManifestPayload,
    SignedRootManifest, MANIFEST_SCHEMA_VERSION,
};
use serde_json::Value;
use tempfile::tempdir;

fn tiny_png() -> Vec<u8> {
    let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    base64::engine::general_purpose::STANDARD.decode(b64).unwrap()
}

fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut cd = Vec::new();
    for &(name, raw, deflate) in entries {
        let mut h = Crc32Hasher::new();
        h.update(raw);
        let crc = h.finalize();
        let (method, payload) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(raw).unwrap();
            (8u16, enc.finish().unwrap())
        } else {
            (0u16, raw.to_vec())
        };
        let local_off = buf.len() as u32;
        let nb = name.as_bytes();
        buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&method.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0x0021u16.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(nb);
        buf.extend_from_slice(&payload);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0x0021u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_off = buf.len() as u32;
    let cd_len = cd.len() as u32;
    let count = entries.len() as u16;
    buf.extend_from_slice(&cd);
    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&cd_len.to_le_bytes());
    buf.extend_from_slice(&cd_off.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf
}

fn make_prose_epub(
    title: &str,
    author: &str,
    theme_seed: usize,
    extra_epilogue: Option<&str>,
) -> Vec<u8> {
    let png = tiny_png();
    // Simulate typical 32 KiB publisher embedded serif font subset duplicated inside every legacy EPUB
    let embedded_font: Vec<u8> = (0..32_768).map(|i| ((i * 37 + 19) % 251) as u8).collect();
    let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{title}</dc:title>
    <dc:creator>{author}</dc:creator>
    <dc:language>en</dc:language>
    <dc:date>2026</dc:date>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch3" href="ch3.xhtml" media-type="application/xhtml+xml"/>
    <item id="cov" href="cover.png" media-type="image/png" properties="cover-image"/>
    <item id="fnt" href="Garamond-Book.ttf" media-type="font/ttf"/>
  </manifest>
  <spine><itemref idref="ch1"/><itemref idref="ch2"/><itemref idref="ch3"/></spine>
</package>"#
    );

    let vocab = [
        "library",
        "manuscript",
        "archivist",
        "cathedral",
        "horizon",
        "meridian",
        "chronicle",
        "observatory",
        "mariner",
        "lantern",
        "corridor",
        "parchment",
    ];
    let mut chapters_xml = Vec::new();
    for ch in 1..=3 {
        let mut body = format!("<h1>Chapter {ch}: The {} of {title}</h1>", vocab[(theme_seed + ch) % vocab.len()]);
        for p in 1..=14 {
            let w1 = vocab[(theme_seed + p + ch) % vocab.len()];
            let w2 = vocab[(theme_seed * 3 + p + 2) % vocab.len()];
            let w3 = vocab[(theme_seed + p * 2 + ch) % vocab.len()];
            body.push_str(&format!(
                "<p>In the quiet {w1} beyond the {w2}, {author} recorded paragraph {p} of chapter {ch}: \
                 the enduring preservation of world literature depends upon deterministic semantic structure, \
                 cryptographic verification, and peer-to-peer resilience across every {w3} on Earth.</p>"
            ));
        }
        if ch == 1 {
            body.push_str("<p><img src=\"cover.png\" alt=\"Edition Frontispiece\"/></p>");
        }
        if ch == 3 {
            if let Some(epilogue) = extra_epilogue {
                body.push_str(&format!("<p>{epilogue}</p>"));
            }
        }
        chapters_xml.push(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body>{body}</body></html>"
        ));
    }

    build_zip(&[
        ("mimetype", b"application/epub+zip", false),
        ("META-INF/container.xml", container, true),
        ("OEBPS/content.opf", opf.as_bytes(), true),
        ("OEBPS/ch1.xhtml", chapters_xml[0].as_bytes(), true),
        ("OEBPS/ch2.xhtml", chapters_xml[1].as_bytes(), true),
        ("OEBPS/ch3.xhtml", chapters_xml[2].as_bytes(), true),
        ("OEBPS/cover.png", &png, false),
        ("OEBPS/Garamond-Book.ttf", &embedded_font, false),
    ])
}

#[test]
fn stage_a_pinned_zstd_dict_end_to_end_train_pin_distill_and_single_piece_live_p2p_slice() {
    let dir = tempdir().unwrap();
    let books_dir = dir.path().join("en_prose_epubs");
    let dicts_dir = dir.path().join("stage_a_dicts");
    let distilled_dir = dir.path().join("distilled_rpk");
    fs::create_dir_all(&books_dir).unwrap();

    // Create 14 English prose EPUBs: 2 sibling editions + 12 distinct novels
    fs::write(
        books_dir.join("northern_atlas_ed1.epub"),
        make_prose_epub("The Northern Atlas", "Clara Vance", 1, None),
    )
    .unwrap();
    fs::write(
        books_dir.join("northern_atlas_ed2.epub"),
        make_prose_epub(
            "The Northern Atlas",
            "Clara Vance",
            1,
            Some("Revised Second Edition Epilogue: verified under raivo-dict-en-prose-v1."),
        ),
    )
    .unwrap();
    for i in 2..=13 {
        fs::write(
            books_dir.join(format!("novel_{i:02}.epub")),
            make_prose_epub(
                &format!("Letters from Meridian {i}"),
                &format!("Author {:02}", i % 4),
                i,
                None,
            ),
        )
        .unwrap();
    }

    let bin = env!("CARGO_BIN_EXE_core-distiller");

    // 1. Train immutable Stage A dictionary (`raivo-dict-en-prose-v1`) via `core-distiller train-dict`
    let train_out = Command::new(bin)
        .args([
            "train-dict",
            "--input-dir",
            books_dir.to_str().unwrap(),
            "--output-dir",
            dicts_dir.to_str().unwrap(),
            "--language",
            "en",
            "--domain",
            "prose",
            "--dict-version",
            "1",
            "--max-dict-bytes",
            "65536",
            "--mirror-url",
            "https://mirror.raivo.example/codecs/raivo-dict-en-prose-v1.zdict",
        ])
        .output()
        .expect("failed running core-distiller train-dict");
    assert!(
        train_out.status.success(),
        "train-dict failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&train_out.stdout),
        String::from_utf8_lossy(&train_out.stderr)
    );

    let report: Value = serde_json::from_slice(&train_out.stdout).unwrap();
    assert_eq!(report["codec_id"].as_str(), Some("raivo-dict-en-prose-v1"));
    assert_eq!(report["books_trained"].as_u64(), Some(14));
    let gain_pct = report["benchmark"]["gain_over_plain_zstd_pct"]
        .as_f64()
        .unwrap();
    assert!(
        gain_pct > 5.0,
        "expected Stage A ZstdDict to substantially beat plain Zstd (got {gain_pct:.2}%): {report}"
    );

    let pin_path = dicts_dir.join("raivo-dict-en-prose-v1.pin.json");
    let dict_torrent_path = dicts_dir.join("raivo-dict-en-prose-v1.zdict.torrent");
    assert!(pin_path.is_file());
    assert!(dict_torrent_path.is_file());

    // 2. Pin `raivo-dict-en-prose-v1.pin.json` inside an Ed25519-signed RootManifestPayload!
    let pin: CodecArtifactPin = serde_json::from_slice(&fs::read(&pin_path).unwrap()).unwrap();
    pin.validate().unwrap();
    assert_eq!(pin.codec, CodecKind::ZstdDict);
    assert_eq!(pin.codec_id, "raivo-dict-en-prose-v1");

    let kp = CuratorKeypair::generate().unwrap();
    let policy = GovernancePolicy::single_key(&kp.public_key_bytes());
    let payload = RootManifestPayload {
        schema_version: MANIFEST_SCHEMA_VERSION,
        curator_pubkey: kp.ed25519_uri(),
        curator_name: "Raivo Stage A Test Curator".into(),
        sequence: 1,
        timestamp: 1_766_300_000,
        base_index_bt2: format!("btmh:1220{}", "a".repeat(64)),
        base_manifest_sha256: "b".repeat(64),
        delta_segments: vec![],
        offline_sqlite_bt2: None,
        bootstrap_relays: vec![],
        key_rotation: None,
        recommended_curators: vec![],
        codec_artifacts: vec![pin.clone()],
    };
    let signed_manifest = SignedRootManifest::sign_new(payload, &kp).unwrap();
    signed_manifest.verify(&policy, Some(1)).unwrap();

    // Verify tamper rejection if a malicious mirror alters the pinned dict SHA-256
    let mut tampered = signed_manifest.clone();
    tampered.payload.codec_artifacts[0].artifact_sha256 = "0".repeat(64);
    assert!(tampered.verify(&policy, Some(1)).is_err());

    // 3. Run `core-distiller distill-rpk --dict-dir <dicts_dir>` -> ZERO Piece 0 duplication!
    let piece_size = 32_768u32;
    let distill_out = Command::new(bin)
        .args([
            "distill-rpk",
            "--input-dir",
            books_dir.to_str().unwrap(),
            "--output-dir",
            distilled_dir.to_str().unwrap(),
            "--dict-dir",
            dicts_dir.to_str().unwrap(),
            "--piece-size",
            &piece_size.to_string(),
            "--max-books-per-frame",
            "4",
        ])
        .output()
        .expect("failed running core-distiller distill-rpk");
    assert!(
        distill_out.status.success(),
        "distill-rpk failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&distill_out.stdout),
        String::from_utf8_lossy(&distill_out.stderr)
    );

    let distill_summary: Value = serde_json::from_slice(&distill_out.stdout).unwrap();
    assert_eq!(distill_summary["books_distilled"].as_u64(), Some(14));
    assert!(
        distill_summary["edition_deltas_coded"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 EditionDelta between Northern Atlas ed1 & ed2"
    );

    let shard = distill_summary["shards"]
        .as_array()
        .unwrap()
        .first()
        .expect("expected rpk-prose-en-0001 shard");
    assert_eq!(shard["codec_id"].as_str(), Some("raivo-dict-en-prose-v1"));
    assert_eq!(shard["external_dict"].as_bool(), Some(true));
    assert!(
        shard["dict_path"].is_null(),
        "external pinned dictionary must NOT write a duplicated per-shard .zdict"
    );
    assert_eq!(
        shard["dict_sha256"].as_str(),
        Some(pin.artifact_sha256.as_str())
    );

    // Inspect raw `.rpk` header on disk: strictly dict_len == 0 & RPK_FLAG_EXTERNAL_CODEC_DICT!
    let rpk_path = shard["rpk_path"].as_str().unwrap();
    let rpk_bytes = fs::read(rpk_path).unwrap();
    let hdr = RpkHeader::decode(&rpk_bytes).unwrap();
    assert_eq!(hdr.dict_len, 0);
    assert_eq!(hdr.flags, RPK_FLAG_EXTERNAL_CODEC_DICT);
    assert_eq!(hex::encode(hdr.dict_sha256), pin.artifact_sha256);
    assert!(
        parse_rpk_dictionary_from_piece0(&rpk_bytes[..piece_size as usize])
            .unwrap()
            .is_none()
    );

    // Identify one full book AND one EditionDelta book from the .rpk footer index
    let rpk_meta = RpkReader::open(rpk_path).unwrap();
    let delta_entry = rpk_meta
        .index()
        .books
        .iter()
        .find(|b| b.is_delta)
        .expect("expected an EditionDelta book in .rpk index")
        .clone();
    let full_entry = rpk_meta
        .index()
        .books
        .iter()
        .find(|b| !b.is_delta && b.frame_index != delta_entry.frame_index)
        .expect("expected a full book in a different solid frame")
        .clone();

    let records = read_records_parquet(&distilled_dir.join("rpk_container_offsets.parquet")).unwrap();
    assert_eq!(records.len(), 14);
    for r in &records {
        assert_eq!(r.container_type, ContainerType::RaivoPack);
        assert_eq!(r.compression_flag, CompressionFlag::ZstdDict);
        assert_eq!(r.intra_piece_offset, 0);
        assert_eq!(r.start_piece, r.end_piece);
    }

    // 4. Spin up live `libtorrent-rasterbar` Seeder seeding BOTH:
    //    (a) `raivo-dict-en-prose-v1.zdict.torrent` (BEP 52 v2)
    //    (b) `rpk-prose-en-0001.torrent` (`.rpk` shard)
    let dict_torrent_bytes = fs::read(&dict_torrent_path).unwrap();
    let rpk_torrent_bytes = fs::read(shard["torrent_path"].as_str().unwrap()).unwrap();

    let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let dh = seeder
        .add_torrent_bytes(&dict_torrent_bytes, &dicts_dir, true, false, false)
        .unwrap();
    let rh = seeder
        .add_torrent_bytes(
            &rpk_torrent_bytes,
            &distilled_dir.join("packs"),
            true,
            false,
            false,
        )
        .unwrap();
    seeder.wait_for_seeding(dh, Duration::from_secs(10)).unwrap();
    seeder.wait_for_seeding(rh, Duration::from_secs(10)).unwrap();
    let seeder_addr: SocketAddr = format!("127.0.0.1:{}", seeder.listen_port())
        .parse()
        .unwrap();

    // 5. Reader node verifies manifest, downloads & caches `raivo-dict-en-prose-v1` ONCE via BEP 52,
    //    then slices BOTH books in STRICTLY 1 PIECE with ZERO Piece 0 network traffic!
    let reader = HybridArchiveClient::new(
        dir.path().join("reader_cas"),
        &loopback_session_config(),
    )
    .unwrap();

    let resolved_pin = signed_manifest
        .payload
        .find_codec_artifact_for_bucket(CodecKind::ZstdDict, "en", "prose")
        .expect("manifest must resolve en/prose Stage A dictionary pin");

    let (_, tier1, bytes1) = reader
        .fetch_and_cache_codec_artifact(
            &resolved_pin.artifact_sha256,
            resolved_pin.byte_len,
            Some(&dict_torrent_bytes),
            &[seeder_addr],
            &[],
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(tier1, FetchTier::HotSwarmV2);
    assert!(bytes1 >= resolved_pin.byte_len);

    // Repeat call hits local CAS immediately with 0 network bytes!
    let (_, tier2, bytes2) = reader
        .fetch_and_cache_codec_artifact(
            &resolved_pin.artifact_sha256,
            resolved_pin.byte_len,
            None,
            &[],
            &[],
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(tier2, FetchTier::LocalCache);
    assert_eq!(bytes2, 0);

    // Slice BOTH the base novel AND the EditionDelta sibling with rpk_dict=None & rpk_piece0_sha1=None!
    for target in [&full_entry, &delta_entry] {
        let rec = records
            .iter()
            .find(|r| r.inner_path.as_deref() == Some(&format!("{}.rbk", target.edition_id)))
            .expect("target record must exist in rpk_container_offsets.parquet")
            .clone();
        let mut req = FetchRequest::from_record(rec);
        req.cold_peers = vec![seeder_addr];
        // Explicitly prove ZERO manual dictionary or Piece 0 hint is needed!
        assert!(req.rpk_dict.is_none());
        assert!(req.rpk_piece0_sha1.is_none());

        let t0 = Instant::now();
        let outcome = reader.fetch_or_promote(&req).unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(outcome.tier, FetchTier::ColdSlicedAndPromoted);
        assert!(
            outcome.raw_network_bytes_fetched > 0
                && outcome.raw_network_bytes_fetched <= piece_size as u64,
            "pinned external ZstdDict must slice strictly <= 1 SINGLE PIECE ({piece_size} B, got {}) with ZERO Piece 0 traffic!",
            outcome.raw_network_bytes_fetched
        );

        let book = decode_rbook(&fs::read(&outcome.saved_path).unwrap()).unwrap();
        assert_eq!(book.edition_id, target.edition_id);
        assert_eq!(book.metadata.title, target.title);
        eprintln!(
            "[Stage A E2E] sliced '{}' (delta={}) in 1 piece ({} B wire -> {} B .rbk, {:.2} ms end-to-end)",
            book.metadata.title,
            target.is_delta,
            outcome.raw_network_bytes_fetched,
            outcome.byte_len,
            elapsed_ms
        );
    }

    eprintln!(
        "[Stage A Benchmark] dict={} ({} B) | ratio_vs_source={}x | ratio_vs_rbk={}x | gain_over_plain_zstd={:.2}% | avg_decompress={} us",
        report["codec_id"],
        report["dict_byte_len"],
        report["benchmark"]["ratio_vs_source"],
        report["benchmark"]["ratio_vs_rbk"],
        gain_pct,
        report["benchmark"]["avg_decompress_us"],
    );
}
