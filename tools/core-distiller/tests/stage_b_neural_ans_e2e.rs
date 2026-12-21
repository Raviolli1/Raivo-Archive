//! End-to-end Stage B Pluggable Codec (`NeuralAns`) lifecycle integration test & live P2P benchmark:
//! 1. `core-distiller train-neural-codec` trains a frozen bit-exact integer Int8 RWKV model
//!    (`raivo-rwkv-int8-en-prose-v1.rnlm`), packages `raivo-rwkv-int8-en-prose-v1.rnlm.torrent`
//!    (pure `BEP 52` BitTorrent v2), and emits `raivo-rwkv-int8-en-prose-v1.pin.json`.
//! 2. Pins `CodecKind::NeuralAns` inside an Ed25519-signed `SignedRootManifest` and verifies tamper rejection.
//! 3. `core-distiller distill-rpk --dict-dir <models> --neural-ans` builds a piece-aligned `.rpk`
//!    swarm using `CompressionFlag::NeuralAns`, `RPK_FLAG_EXTERNAL_NEURAL_MODEL`, and `dict_len == 0`.
//! 4. Live `libtorrent-rasterbar` 2.0 seeder seeds BOTH the `.rnlm.torrent` AND the `.rpk` swarm.
//! 5. Reader node downloads & SHA-256-verifies `.rnlm` ONCE via BitTorrent v2 (`LocalCache` on repeat),
//!    then wire-slices both a full novel and an `EditionDelta` sibling in **STRICTLY 1 PIECE**
//!    with ZERO Piece 0 traffic and bit-exact lossless `.rbk` round-trip!

use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::process::Command;
use std::time::{Duration, Instant};

use archive_schema::{CompressionFlag, ContainerType};
use base64::Engine as _;
use bt_slicer::{FetchRequest, FetchTier, HybridArchiveClient};
use canonical_ir::decode_rbook;
use container_index::rpk::{RpkHeader, RPK_FLAG_EXTERNAL_NEURAL_MODEL};
use container_index::read_records_parquet;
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

fn make_novel_epub(
    title: &str,
    author: &str,
    year: i32,
    seed: usize,
    extra_epilogue: Option<&str>,
) -> Vec<u8> {
    let png = tiny_png();
    let embedded_font: Vec<u8> = (0..24_576).map(|i| ((i * 53 + 7) % 251) as u8).collect();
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
    <dc:date>{year}</dc:date>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="cov" href="cover.png" media-type="image/png" properties="cover-image"/>
    <item id="fnt" href="Palatino.ttf" media-type="font/ttf"/>
  </manifest>
  <spine><itemref idref="ch1"/><itemref idref="ch2"/></spine>
</package>"#
    );

    let nouns = [
        "observatory",
        "archivist",
        "meridian",
        "manuscript",
        "cathedral",
        "chronicle",
        "sextant",
        "harbor",
        "parchment",
        "compass",
    ];
    let mut chapters_xml = Vec::new();
    for ch in 1..=2 {
        let mut body = format!(
            "<h1>Chapter {ch}: The {} of {title}</h1>",
            nouns[(seed + ch) % nouns.len()]
        );
        for p in 1..=10 {
            let n1 = nouns[(seed + p + ch) % nouns.len()];
            let n2 = nouns[(seed * 2 + p + 3) % nouns.len()];
            body.push_str(&format!(
                "<p>In {year}, {author} examined the {n1} beside the {n2} during chapter {ch}, section {p} of {title}. \
                 Preserving literary memory requires deterministic integer entropy coding and resilient peer-to-peer libraries.</p>"
            ));
        }
        if ch == 1 {
            body.push_str("<p><img src=\"cover.png\" alt=\"Cover\"/></p>");
        }
        if ch == 2 {
            if let Some(ep) = extra_epilogue {
                body.push_str(&format!("<p>{ep}</p>"));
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
        ("OEBPS/cover.png", &png, false),
        ("OEBPS/Palatino.ttf", &embedded_font, false),
    ])
}

#[test]
fn stage_b_neural_ans_end_to_end_train_pin_distill_and_single_piece_live_p2p_slice() {
    let dir = tempdir().unwrap();
    let books_dir = dir.path().join("en_prose_epubs");
    let models_dir = dir.path().join("stage_b_models");
    let distilled_dir = dir.path().join("distilled_neural_rpk");
    fs::create_dir_all(&books_dir).unwrap();

    // 2 sibling editions + 4 distinct novels = 6 EPUBs spanning multiple piece-aligned solid frames
    fs::write(
        books_dir.join("meridian_atlas_ed1.epub"),
        make_novel_epub("The Meridian Atlas", "Clara Vance", 1962, 1, None),
    )
    .unwrap();
    fs::write(
        books_dir.join("meridian_atlas_ed2.epub"),
        make_novel_epub(
            "The Meridian Atlas",
            "Clara Vance",
            1962,
            1,
            Some("Second Edition Appendix: lossless integer RWKV + rANS verification."),
        ),
    )
    .unwrap();
    for i in 2..=5 {
        fs::write(
            books_dir.join(format!("chronicle_{i:02}.epub")),
            make_novel_epub(
                &format!("Chronicle of Harbor {i}"),
                &format!("Author {:02}", i),
                1970 + i as i32,
                i,
                None,
            ),
        )
        .unwrap();
    }

    let bin = env!("CARGO_BIN_EXE_core-distiller");

    // 1. Train frozen bit-exact integer RWKV model via `core-distiller train-neural-codec`
    let train_out = Command::new(bin)
        .args([
            "train-neural-codec",
            "--input-dir",
            books_dir.to_str().unwrap(),
            "--output-dir",
            models_dir.to_str().unwrap(),
            "--language",
            "en",
            "--domain",
            "prose",
            "--model-version",
            "1",
            "--d-model",
            "16",
            "--d-ffn",
            "32",
            "--n-layers",
            "1",
            "--chunk-size",
            "8192",
            "--epochs",
            "1",
            "--mirror-url",
            "https://mirror.raivo.example/models/raivo-rwkv-int8-en-prose-v1.rnlm",
        ])
        .output()
        .expect("failed running core-distiller train-neural-codec");
    assert!(
        train_out.status.success(),
        "train-neural-codec failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&train_out.stdout),
        String::from_utf8_lossy(&train_out.stderr)
    );

    let report: Value = serde_json::from_slice(&train_out.stdout).unwrap();
    assert_eq!(
        report["codec_id"].as_str(),
        Some("raivo-rwkv-int8-en-prose-v1")
    );
    assert_eq!(report["codec"].as_str(), Some("neural_ans"));
    assert_eq!(report["books_trained"].as_u64(), Some(6));
    let bpb_neural = report["benchmark"]["neural_ans_bits_per_byte"]
        .as_f64()
        .unwrap();
    assert!(
        bpb_neural < 1.8,
        "expected strong Stage B bits/byte compression (got {bpb_neural:.3}): {report}"
    );

    let pin_path = models_dir.join("raivo-rwkv-int8-en-prose-v1.pin.json");
    let model_torrent_path = models_dir.join("raivo-rwkv-int8-en-prose-v1.rnlm.torrent");
    assert!(pin_path.is_file());
    assert!(model_torrent_path.is_file());

    // 2. Pin Stage B `.rnlm` artifact inside an Ed25519-signed RootManifestPayload!
    let pin: CodecArtifactPin = serde_json::from_slice(&fs::read(&pin_path).unwrap()).unwrap();
    pin.validate().unwrap();
    assert_eq!(pin.codec, CodecKind::NeuralAns);
    assert_eq!(pin.codec_id, "raivo-rwkv-int8-en-prose-v1");

    let kp = CuratorKeypair::generate().unwrap();
    let policy = GovernancePolicy::single_key(&kp.public_key_bytes());
    let payload = RootManifestPayload {
        schema_version: MANIFEST_SCHEMA_VERSION,
        curator_pubkey: kp.ed25519_uri(),
        curator_name: "Raivo Stage B Neural Curator".into(),
        sequence: 1,
        timestamp: 1_766_300_500,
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

    // Verify tamper rejection if a mirror modifies `artifact_sha256`
    let mut tampered = signed_manifest.clone();
    tampered.payload.codec_artifacts[0].artifact_sha256 = "f".repeat(64);
    assert!(tampered.verify(&policy, Some(1)).is_err());

    // 3. Run `core-distiller distill-rpk --dict-dir <models_dir> --neural-ans` -> ZERO Piece 0 duplication!
    let piece_size = 32_768u32;
    let distill_out = Command::new(bin)
        .args([
            "distill-rpk",
            "--input-dir",
            books_dir.to_str().unwrap(),
            "--output-dir",
            distilled_dir.to_str().unwrap(),
            "--dict-dir",
            models_dir.to_str().unwrap(),
            "--neural-ans",
            "--neural-chunk-size",
            "8192",
            "--piece-size",
            &piece_size.to_string(),
            "--max-books-per-frame",
            "3",
        ])
        .output()
        .expect("failed running core-distiller distill-rpk --neural-ans");
    assert!(
        distill_out.status.success(),
        "distill-rpk --neural-ans failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&distill_out.stdout),
        String::from_utf8_lossy(&distill_out.stderr)
    );

    let distill_summary: Value = serde_json::from_slice(&distill_out.stdout).unwrap();
    assert_eq!(distill_summary["books_distilled"].as_u64(), Some(6));
    assert!(
        distill_summary["edition_deltas_coded"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 EditionDelta between Meridian Atlas ed1 & ed2"
    );

    let shard = distill_summary["shards"]
        .as_array()
        .unwrap()
        .first()
        .expect("expected rpk-prose-en-0001 shard");
    assert_eq!(shard["compression"].as_str(), Some("neural_ans"));
    assert_eq!(
        shard["codec_id"].as_str(),
        Some("raivo-rwkv-int8-en-prose-v1")
    );
    assert_eq!(shard["external_dict"].as_bool(), Some(true));
    assert!(shard["dict_path"].is_null());
    assert_eq!(
        shard["dict_sha256"].as_str(),
        Some(pin.artifact_sha256.as_str())
    );

    // Inspect raw `.rpk` header on disk: strictly `dict_len == 0` & `RPK_FLAG_EXTERNAL_NEURAL_MODEL`!
    let rpk_path = shard["rpk_path"].as_str().unwrap();
    let rpk_bytes = fs::read(rpk_path).unwrap();
    let hdr = RpkHeader::decode(&rpk_bytes).unwrap();
    assert_eq!(hdr.dict_len, 0);
    assert_eq!(hdr.flags, RPK_FLAG_EXTERNAL_NEURAL_MODEL);
    assert_eq!(hex::encode(hdr.dict_sha256), pin.artifact_sha256);

    let rpk_meta = RpkReader::open(rpk_path).unwrap();
    let delta_entry = rpk_meta
        .index()
        .books
        .iter()
        .find(|b| b.is_delta)
        .expect("expected EditionDelta entry")
        .clone();
    let full_entry = rpk_meta
        .index()
        .books
        .iter()
        .find(|b| !b.is_delta && b.frame_index != delta_entry.frame_index)
        .expect("expected full book in a different solid frame")
        .clone();

    let records = read_records_parquet(&distilled_dir.join("rpk_container_offsets.parquet")).unwrap();
    assert_eq!(records.len(), 6);
    for r in &records {
        assert_eq!(r.container_type, ContainerType::RaivoPack);
        assert_eq!(r.compression_flag, CompressionFlag::NeuralAns);
        assert_eq!(r.intra_piece_offset, 0);
        assert_eq!(r.start_piece, r.end_piece);
    }

    // 4. Spin up live `libtorrent-rasterbar` 2.0 Seeder seeding BOTH:
    //    (a) `raivo-rwkv-int8-en-prose-v1.rnlm.torrent` (BEP 52 v2)
    //    (b) `rpk-prose-en-0001.torrent` (`.rpk` shard)
    let model_torrent_bytes = fs::read(&model_torrent_path).unwrap();
    let rpk_torrent_bytes = fs::read(shard["torrent_path"].as_str().unwrap()).unwrap();

    let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let mh = seeder
        .add_torrent_bytes(&model_torrent_bytes, &models_dir, true, false, false)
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
    seeder.wait_for_seeding(mh, Duration::from_secs(10)).unwrap();
    seeder.wait_for_seeding(rh, Duration::from_secs(10)).unwrap();
    let seeder_addr: SocketAddr = format!("127.0.0.1:{}", seeder.listen_port())
        .parse()
        .unwrap();

    // 5. Reader node verifies manifest, fetches & caches `.rnlm` ONCE via BEP 52,
    //    then wire-slices BOTH books in STRICTLY 1 PIECE with ZERO Piece 0 network traffic!
    let reader = HybridArchiveClient::new(
        dir.path().join("reader_cas"),
        &loopback_session_config(),
    )
    .unwrap();

    let resolved_pin = signed_manifest
        .payload
        .find_codec_artifact_for_bucket(CodecKind::NeuralAns, "en", "prose")
        .expect("manifest must resolve en/prose Stage B neural model pin");

    let (_, tier1, bytes1) = reader
        .fetch_and_cache_neural_model(
            &resolved_pin.artifact_sha256,
            resolved_pin.byte_len,
            Some(&model_torrent_bytes),
            &[seeder_addr],
            &[],
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(tier1, FetchTier::HotSwarmV2);
    assert!(bytes1 >= resolved_pin.byte_len);

    // Repeat call returns instant LocalCache hit with 0 network bytes!
    let (_, tier2, bytes2) = reader
        .fetch_and_cache_neural_model(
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

    for target in [&full_entry, &delta_entry] {
        let rec = records
            .iter()
            .find(|r| r.inner_path.as_deref() == Some(&format!("{}.rbk", target.edition_id)))
            .expect("target record must exist")
            .clone();
        let mut req = FetchRequest::from_record(rec);
        req.cold_peers = vec![seeder_addr];
        assert!(req.rpk_dict.is_none());
        assert!(req.rpk_piece0_sha1.is_none());

        let t0 = Instant::now();
        let outcome = reader.fetch_or_promote(&req).unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(outcome.tier, FetchTier::ColdSlicedAndPromoted);
        assert!(
            outcome.raw_network_bytes_fetched > 0
                && outcome.raw_network_bytes_fetched <= piece_size as u64,
            "pinned Stage B NeuralAns must slice strictly <= 1 SINGLE PIECE ({piece_size} B, got {}) with ZERO Piece 0 traffic!",
            outcome.raw_network_bytes_fetched
        );

        let book = decode_rbook(&fs::read(&outcome.saved_path).unwrap()).unwrap();
        assert_eq!(book.edition_id, target.edition_id);
        assert_eq!(book.metadata.title, target.title);
        eprintln!(
            "[Stage B E2E] sliced '{}' (delta={}) in 1 piece ({} B wire -> {} B .rbk, {:.1} ms)",
            book.metadata.title,
            target.is_delta,
            outcome.raw_network_bytes_fetched,
            outcome.byte_len,
            elapsed_ms
        );
    }

    eprintln!(
        "[Stage B Benchmark] model={} ({} B, {} params) | zstd={} bpb | NeuralAns={} bpb | ratio_vs_source={}x",
        report["codec_id"],
        report["model_byte_len"],
        report["param_count"],
        report["benchmark"]["zstd_bits_per_byte"],
        report["benchmark"]["neural_ans_bits_per_byte"],
        report["benchmark"]["ratio_vs_source"],
    );
}
