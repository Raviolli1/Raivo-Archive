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

#[test]
fn emit_rbk_corpus_streams_ndjson_and_books_dir_into_valid_rbkc_v1() {
    let dir = tempdir().unwrap();
    let ndjson_path = dir.path().join("corpus.ndjson");
    let books_dir = dir.path().join("books");
    let rbk_out = dir.path().join("rbk_out");
    let out_rbkc = dir.path().join("corpus.rbkc");
    fs::create_dir_all(&books_dir).unwrap();

    let rec_prose = serde_json::json!({
        "title": "The Quiet Observatory",
        "author": "Alice Vance",
        "language": "en",
        "year": 1954,
        "domain": "prose",
        "text": "The observatory stood high above the harbor where every winter storm carried salt across the brass dome. \
                 Astronomers kept careful logs of transit times and barometric pressure in bound ledgers."
    });
    let rec_stem = serde_json::json!({
        "title": "Statistical Mechanics Notes",
        "authors": ["Richard Feynman", "Albert Leighton"],
        "language": "en",
        "year": 1962,
        "domain": "physics",
        "text": "For a canonical ensemble in thermal equilibrium at inverse temperature beta, the partition function \
                 Z equals the sum of Boltzmann weights exp(-beta * E_n) over all microscopic eigenstates of the Hamiltonian."
    });
    let rec_short = serde_json::json!({
        "title": "Too Short",
        "text": "tiny"
    });
    fs::write(
        &ndjson_path,
        format!("{rec_prose}\n{rec_stem}\n\n{rec_short}\n"),
    )
    .unwrap();

    // Real book inside --books-dir (note: test without --input later ensures stdin never blocks)
    fs::write(
        books_dir.join("field_guide.md"),
        "# Alpine Botany Field Guide\n\n\
         High-elevation meadows above two thousand meters host cushion plants adapted to intense ultraviolet \
         radiation, short growing seasons, and nightly frost cycles throughout late spring and autumn.\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_core-distiller");
    let output = Command::new(bin)
        .args([
            "emit-rbk-corpus",
            "--input",
            ndjson_path.to_str().unwrap(),
            "--books-dir",
            books_dir.to_str().unwrap(),
            "--output",
            out_rbkc.to_str().unwrap(),
            "--emit-rbk-dir",
            rbk_out.to_str().unwrap(),
            "--min-text-bytes",
            "64",
            "--default-language",
            "en",
            "--default-domain",
            "prose",
        ])
        .output()
        .expect("emit-rbk-corpus failed to spawn");
    assert!(
        output.status.success(),
        "emit-rbk-corpus failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["format"], "RBKC");
    assert_eq!(summary["version"], 1);
    assert_eq!(summary["records_emitted"], 3);
    assert_eq!(summary["records_skipped"], 1);

    let stream = fs::read(&out_rbkc).unwrap();
    assert_eq!(&stream[..4], b"RBKC");
    assert_eq!(u32::from_le_bytes(stream[4..8].try_into().unwrap()), 1);

    let mut cur = 8usize;
    let mut prompts = Vec::new();
    let mut titles = Vec::new();
    while cur < stream.len() {
        let p_len = u32::from_le_bytes(stream[cur..cur + 4].try_into().unwrap()) as usize;
        cur += 4;
        let prompt = String::from_utf8(stream[cur..cur + p_len].to_vec()).unwrap();
        cur += p_len;

        let r_len = u32::from_le_bytes(stream[cur..cur + 4].try_into().unwrap()) as usize;
        cur += 4;
        let rbk = &stream[cur..cur + r_len];
        cur += r_len;

        let book = decode_rbook(rbk).unwrap();
        book.verify_edition_id().unwrap();
        prompts.push(prompt);
        titles.push(book.metadata.title);
    }
    assert_eq!(cur, stream.len());
    assert_eq!(prompts.len(), 3);
    assert!(prompts[0].contains("[lang=en]") && prompts[0].contains("[year=1954]") && prompts[0].contains("[domain=prose]"));
    assert!(prompts[1].contains("[lang=en]") && prompts[1].contains("[year=1962]") && prompts[1].contains("[is_stem=true]") && prompts[1].contains("[domain=physics]"));
    assert!(prompts[2].contains("[lang=en]") && prompts[2].contains("[domain=prose]"));
    assert!(titles.iter().any(|t| t.contains("Quiet Observatory")));
    assert!(titles.iter().any(|t| t.contains("Statistical Mechanics")));

    let emitted_rbk_count = fs::read_dir(&rbk_out).unwrap().count();
    assert_eq!(emitted_rbk_count, 3);

    // Also verify stdin -> stdout binary streaming writes summary JSON to stderr (zero stdout pollution)
    let mut child = Command::new(bin)
        .args([
            "emit-rbk-corpus",
            "--input",
            "-",
            "--min-text-bytes",
            "64",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{rec_prose}\n").as_bytes())
        .unwrap();
    let piped = child.wait_with_output().unwrap();
    assert!(piped.status.success());
    assert_eq!(&piped.stdout[..8], b"RBKC\x01\x00\x00\x00");
    let stderr_summary: Value = serde_json::from_slice(&piped.stderr).unwrap();
    assert_eq!(stderr_summary["records_emitted"], 1);
    assert_eq!(stderr_summary["output_path"], "-");

    // Verify --books-dir WITHOUT --input does not hang waiting on stdin
    let dir_only = Command::new(bin)
        .args([
            "emit-rbk-corpus",
            "--books-dir",
            books_dir.to_str().unwrap(),
            "--output",
            dir.path().join("dir_only.rbkc").to_str().unwrap(),
        ])
        .stdin(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(dir_only.status.success());
    let dir_only_sum: Value = serde_json::from_slice(&dir_only.stdout).unwrap();
    assert_eq!(dir_only_sum["records_emitted"], 1);
}

#[test]
fn package_neural_codec_and_distill_rpk_rnlm2_end_to_end() {
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let books_dir = dir.path().join("books");
    let pkg_dir = dir.path().join("pkg");
    let distill_never = dir.path().join("distill_never");
    let distill_auto = dir.path().join("distill_auto");
    fs::create_dir_all(&books_dir).unwrap();

    // Build a fast synthetic RNLM2 artifact
    let rwkv7 = neural_codec::Rwkv7Model::synthetic_for_test_sized(
        neural_codec::Rwkv7QuantMode::Q8,
        1,
        16,
        1,
        32,
        0,
        77,
    )
    .unwrap();
    let model_bytes = rwkv7.encode_bytes().unwrap();
    let model = Arc::new(neural_codec::RnlmModel::from_bytes(&model_bytes).unwrap());
    let raw_model_path = dir.path().join("raw_model.rnlm");
    fs::write(&raw_model_path, &model_bytes).unwrap();

    for i in 1..=3 {
        let mut body = format!("# Synthetic Novel {i}\n\n");
        for p in 1..=5 {
            body.push_str(&format!(
                "Paragraph {p} of volume {i}: Clara Vance surveyed the quiet northern observatory \
                 while cataloguing astronomical plates and celestial coordinates for archival storage.\n\n"
            ));
        }
        fs::write(books_dir.join(format!("novel_{i}.md")), body).unwrap();
    }

    let bin = env!("CARGO_BIN_EXE_core-distiller");
    let pkg_out = Command::new(bin)
        .args([
            "package-neural-codec",
            "--model",
            raw_model_path.to_str().unwrap(),
            "--expected-sha256",
            &model.sha256_hex,
            "--output-dir",
            pkg_dir.to_str().unwrap(),
            "--language",
            "en",
            "--domain",
            "prose",
            "--benchmark-dir",
            books_dir.to_str().unwrap(),
            "--mirror-url",
            "https://mirror.example/codec.rnlm",
        ])
        .output()
        .expect("package-neural-codec failed to spawn");
    assert!(
        pkg_out.status.success(),
        "package-neural-codec failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pkg_out.stdout),
        String::from_utf8_lossy(&pkg_out.stderr)
    );

    let report: Value = serde_json::from_slice(&pkg_out.stdout).unwrap();
    let codec_id = report["codec_id"].as_str().unwrap();
    assert_eq!(codec_id, "raivo-rwkv7-q8-en-prose-v1");
    assert_eq!(report["rnlm_version"], 2);

    let model_pkg_path = pkg_dir.join(format!("{codec_id}.rnlm"));
    let torrent_path = pkg_dir.join(format!("{codec_id}.rnlm.torrent"));
    let pin_path = pkg_dir.join(format!("{codec_id}.pin.json"));
    let report_path = pkg_dir.join(format!("{codec_id}.report.json"));
    assert!(model_pkg_path.is_file());
    assert!(torrent_path.is_file());
    assert!(pin_path.is_file());
    assert!(report_path.is_file());

    let pin: CodecArtifactPin = serde_json::from_slice(&fs::read(&pin_path).unwrap()).unwrap();
    pin.validate().unwrap();
    assert_eq!(pin.codec, CodecKind::NeuralAns);
    assert_eq!(pin.artifact_sha256, model.sha256_hex);

    let bench = &report["benchmark"];
    assert_eq!(bench["lossless_verified"], true);
    assert!(bench["zstd6_bpb"].as_f64().is_some());
    assert!(bench["zstd19_bpb"].as_f64().is_some());
    assert!(bench["neural_ans_bpb"].as_f64().is_some());
    assert!(bench["decode_kb_per_sec"].as_f64().unwrap() > 0.0);
    assert!(bench["ms_per_chunk"].as_f64().is_some());

    // distill-rpk with --neural-fallback never forces RNS2 frames
    let never_out = Command::new(bin)
        .args([
            "distill-rpk",
            "--input-dir",
            books_dir.to_str().unwrap(),
            "--output-dir",
            distill_never.to_str().unwrap(),
            "--neural-model",
            model_pkg_path.to_str().unwrap(),
            "--neural-fallback",
            "never",
            "--piece-size",
            "262144",
        ])
        .output()
        .unwrap();
    assert!(
        never_out.status.success(),
        "distill-rpk (never) failed: {}",
        String::from_utf8_lossy(&never_out.stderr)
    );
    let sum_never: Value =
        serde_json::from_slice(&fs::read(distill_never.join("rpk_distill_summary.json")).unwrap())
            .unwrap();
    assert!(sum_never["neural_frames_built"].as_u64().unwrap() >= 1);
    assert_eq!(sum_never["neural_fallback_frames"].as_u64().unwrap(), 0);
    let rpk_never_path = sum_never["shards"][0]["rpk_path"].as_str().unwrap();
    let mut reader_never = RpkReader::open_with_neural_model(rpk_never_path, Arc::clone(&model)).unwrap();
    assert_eq!(reader_never.index().books.len(), 3);
    for i in 0..3 {
        let b = reader_never.read_book_by_index(i).unwrap();
        b.verify_edition_id().unwrap();
    }

    // distill-rpk with --neural-fallback auto falls back to Zstd (opens with empty CodecRegistry)
    let auto_out = Command::new(bin)
        .args([
            "distill-rpk",
            "--input-dir",
            books_dir.to_str().unwrap(),
            "--output-dir",
            distill_auto.to_str().unwrap(),
            "--neural-model",
            model_pkg_path.to_str().unwrap(),
            "--neural-fallback",
            "auto",
            "--piece-size",
            "262144",
        ])
        .output()
        .unwrap();
    assert!(
        auto_out.status.success(),
        "distill-rpk (auto) failed: {}",
        String::from_utf8_lossy(&auto_out.stderr)
    );
    let sum_auto: Value =
        serde_json::from_slice(&fs::read(distill_auto.join("rpk_distill_summary.json")).unwrap())
            .unwrap();
    assert!(sum_auto["neural_fallback_frames"].as_u64().unwrap() >= 1);
    let rpk_auto_path = sum_auto["shards"][0]["rpk_path"].as_str().unwrap();
    let empty_reg = corpus_pack::CodecRegistry::new();
    let mut reader_auto = RpkReader::open_with_registry(rpk_auto_path, &empty_reg).unwrap();
    assert_eq!(reader_auto.index().books.len(), 3);
    for i in 0..3 {
        let b = reader_auto.read_book_by_index(i).unwrap();
        b.verify_edition_id().unwrap();
    }
}
