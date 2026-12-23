//! End-to-end integration tests verifying:
//! 1. Automatic on-demand Stage A (`ZstdDict`) codec fetching over live BitTorrent v2 P2P
//!    (`bt2_infohash` magnet) mid-slice when downloading a book from a Cold `.rpk` swarm.
//! 2. Automatic on-demand Stage B (`NeuralAns` `.rnlm`) codec fetching over curator HTTP mirrors
//!    (with tampered mirror rejection) during both `.rpk` P2P slicing and local `.rpk` opening.
//! 3. On-demand Tier 2 lazy figure/image fetching with strict SHA-256 verification, tampering
//!    rejection, and permanent `GlobalAssetPool` offline caching.
//! 4. On-demand Tier 3 original scan facsimile page fetching across:
//!    - pinned single-page facsimile images over curator HTTP mirrors + offline cache,
//!    - live BitTorrent v2 `.cbz` scan containers (extracting exact 1-indexed page N), and
//!    - live BitTorrent v2 `.pdf` scan containers (passing exact `page_number` for PDF.js).

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use canonical_ir::{
    encode_rbook, AssetKind, AssetRef, Block, BookMetadata, CanonicalBook, CanonicalChapter,
    FacsimilePageRef, Inline, ProvenanceRecord, StylePreset,
};
use container_index::bencode::OwnedBencode;
use container_index::zip::build_test_zip;
use container_index::{index_torrent, IndexOptions, TorrentMeta};
use corpus_pack::{
    build_rpk_file, train_immutable_domain_dictionary, ExternalCodecDict, ExternalNeuralCodec,
    RpkBuildOptions,
};
use libtorrent_bridge::{create_torrent, loopback_session_config, LibtorrentSession};
use manifest::{
    CodecArtifactPin, CodecKind, CuratorKeypair, GovernancePolicy, RootManifestPayload,
    SignedRootManifest, MANIFEST_SCHEMA_VERSION,
};
use neural_codec::{train_rnlm_from_corpus, TrainRnlmOptions, DEFAULT_NEURAL_CHUNK_BYTES};
use reader_core::{DownloadRequest, DownloadState, ReaderEngine};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use tantivy_p2p_vfs::CatalogDocument;
use tempfile::tempdir;

/// Valid 1x1 red PNG.
const TINY_PNG_A: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
    0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
    0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
    0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
    0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// Distinct valid 1x1 white PNG (different SHA-256 from `TINY_PNG_A`).
const TINY_PNG_B: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
    0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
    0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
    0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
    0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

struct TestHttpServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestHttpServer {
    fn start(root: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let rel = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .split('?')
                                .next()
                                .unwrap_or("/")
                                .trim_start_matches('/');
                            let target = root.join(rel);
                            if target.is_file() {
                                let body = fs::read(&target).unwrap_or_default();
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(&body);
                            } else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn make_canonical_book(
    cluster: &str,
    title: &str,
    author: &str,
    edition: &str,
    body_note: &str,
) -> CanonicalBook {
    let mut blocks = vec![Block::Heading {
        level: 1,
        id: Some("ch1".into()),
        c: vec![Inline::Text {
            v: format!("{title} ({edition})"),
        }],
    }];
    for i in 1..=10 {
        blocks.push(Block::Paragraph {
            c: vec![Inline::Text {
                v: format!(
                    "Section {i}: {body_note}. Decentralized preservation archives compress canonical text into piece-aligned seekable solid packs with cryptographic integrity verification."
                ),
            }],
            align: None,
        });
    }
    let mut book = CanonicalBook {
        schema_version: canonical_ir::RBOOK_SCHEMA_VERSION,
        work_cluster_id: cluster.to_owned(),
        edition_id: String::new(),
        metadata: BookMetadata {
            title: title.to_owned(),
            authors: vec![author.to_owned()],
            language: Some("en".into()),
            year: Some(1955),
            edition_label: Some(edition.to_owned()),
            domain: Some("stem".into()),
            is_stem: true,
            ..Default::default()
        },
        style_preset: StylePreset::Textbook,
        style_overrides: vec![],
        provenance: ProvenanceRecord {
            source_format: "epub".into(),
            source_byte_len: 48_000,
            overall_confidence: 100,
            ..Default::default()
        },
        assets: vec![],
        toc: vec![],
        chapters: vec![CanonicalChapter {
            id: "ch1".into(),
            title: "Chapter 1".into(),
            blocks,
        }],
        footnotes: BTreeMap::new(),
        facsimile_fallbacks: vec![],
    };
    book.finalize_edition_id().unwrap();
    book
}

fn build_v1_torrent_for_single_file(file_path: &std::path::Path, piece_length: u32) -> Vec<u8> {
    let bytes = fs::read(file_path).unwrap();
    let name = file_path.file_name().unwrap().to_str().unwrap();
    let mut pieces = Vec::new();
    for chunk in bytes.chunks(piece_length as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }
    let info = OwnedBencode::Dict(vec![
        (b"length".to_vec(), OwnedBencode::Int(bytes.len() as i64)),
        (b"name".to_vec(), OwnedBencode::bytes(name)),
        (b"piece length".to_vec(), OwnedBencode::Int(piece_length as i64)),
        (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
    ]);
    OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode()
}

/// Proves Stage A (`ZstdDict`) pinned codec artifacts are automatically fetched over live
/// BitTorrent v2 P2P (`bt2_infohash` magnet — zero HTTP mirrors!) mid-slice during a
/// `ReaderEngine::download_book_blocking` `.rpk` Cold Tier wire slice.
#[test]
fn stage_a_pinned_zstd_dict_auto_fetched_over_bt2_p2p_during_rpk_slice() {
    let tmp = tempdir().unwrap();
    let rpk_dir = tmp.path().join("rpk_seeder");
    let codec_dir = tmp.path().join("codec_seeder");
    let shard_dir = tmp.path().join("curator_shard");
    let app_dir = tmp.path().join("reader_app");
    fs::create_dir_all(&rpk_dir).unwrap();
    fs::create_dir_all(&codec_dir).unwrap();
    fs::create_dir_all(&shard_dir).unwrap();

    let b1 = make_canonical_book(
        "w:noether",
        "Invariant Variational Problems",
        "Emmy Noether",
        "1st ed",
        "Conservation laws emerge from differentiable symmetries of physical actions",
    );
    let b2 = make_canonical_book(
        "w:noether",
        "Invariant Variational Problems",
        "Emmy Noether",
        "2nd ed",
        "Revised 2nd edition proof of Noether's theorem with modern notation",
    );
    let mut corpus = vec![b1.clone(), b2.clone()];
    for i in 0..8 {
        corpus.push(make_canonical_book(
            &format!("w:mono-{i}"),
            &format!("Symmetry Monograph {i}"),
            "Mathematical Society",
            "1st ed",
            &format!("Algebraic topology and conservation law survey volume {i}"),
        ));
    }

    // Train external Stage A ZstdDict & save as a standalone file for BT v2 seeding.
    let codec_id = "raivo-dict-en-stem-e2e-v1".to_owned();
    let trained_samples: Vec<Vec<u8>> = corpus
        .iter()
        .map(|b| encode_rbook(b).unwrap())
        .collect();
    let sample_refs: Vec<&[u8]> = trained_samples.iter().map(Vec::as_slice).collect();
    let dict_artifact = train_immutable_domain_dictionary(&sample_refs, 16_384).unwrap();
    let dict_path = codec_dir.join("raivo-dict-en-stem-e2e-v1.zdict");
    fs::write(&dict_path, &dict_artifact.bytes).unwrap();
    let dict_torrent = create_torrent(&dict_path, 16_384, true, vec![], "stage-a-dict").unwrap();

    // Build piece-aligned `.rpk` referencing the EXTERNAL pinned dictionary (zero inline Piece 0 dict).
    let piece_length = 32_768u32;
    let rpk_path = rpk_dir.join("stem-en-0001.rpk");
    build_rpk_file(
        &rpk_path,
        corpus,
        &RpkBuildOptions {
            shard_name: "stem-en-0001".into(),
            piece_length,
            target_frame_pieces: 1,
            max_books_per_frame: 4,
            zstd_level: 6,
            use_zstd_dict: false,
            max_dict_bytes: 0,
            external_dict: Some(ExternalCodecDict {
                codec_id: codec_id.clone(),
                dict_bytes: dict_artifact.bytes.clone(),
            }),
            external_neural: None,
            enable_edition_deltas: true,
        },
    )
    .unwrap();

    let rpk_v1_torrent = build_v1_torrent_for_single_file(&rpk_path, piece_length);
    let rpk_meta = TorrentMeta::from_bytes(&rpk_v1_torrent).unwrap();
    let (records, _) = index_torrent(
        &rpk_meta,
        Some(&rpk_dir),
        &IndexOptions {
            inspect_containers: true,
            hash_payloads: false,
            require_containers: true,
            infer_md5_from_filename: false,
        },
    )
    .unwrap();

    let target_rec = records
        .iter()
        .find(|r| r.inner_path.as_deref() == Some(&format!("{}.rbk", b2.edition_id)))
        .expect("b2 indexed in .rpk")
        .clone();

    // Live BitTorrent v1 seeder for `.rpk` AND separate live BitTorrent v2 seeder for `.zdict`!
    let rpk_seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let rpk_h = rpk_seeder
        .add_torrent_bytes(&rpk_v1_torrent, &rpk_dir, true, false, false)
        .unwrap();
    rpk_seeder
        .wait_for_seeding(rpk_h, Duration::from_secs(10))
        .unwrap();

    let codec_seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let codec_h = codec_seeder
        .add_torrent_bytes(&dict_torrent.torrent_bytes, &codec_dir, true, false, false)
        .unwrap();
    codec_seeder
        .wait_for_seeding(codec_h, Duration::from_secs(10))
        .unwrap();

    // Sign curator RootManifestPayload pinning the Stage A codec with ONLY `bt2_infohash` (no HTTP mirrors!).
    let kp = CuratorKeypair::generate().unwrap();
    let manifest_payload = RootManifestPayload {
        schema_version: MANIFEST_SCHEMA_VERSION,
        curator_pubkey: kp.pkarr_uri(),
        curator_name: "Open STEM Collective".into(),
        sequence: 1,
        timestamp: 1_797_724_800,
        base_index_bt2: format!("btmh:1220{}", "a".repeat(64)),
        base_manifest_sha256: "b".repeat(64),
        delta_segments: vec![],
        offline_sqlite_bt2: None,
        bootstrap_relays: vec![],
        key_rotation: None,
        recommended_curators: vec![],
        codec_artifacts: vec![CodecArtifactPin {
            codec_id: codec_id.clone(),
            codec: CodecKind::ZstdDict,
            language: "en".into(),
            domain: "stem".into(),
            artifact_sha256: dict_artifact.sha256_hex.clone(),
            bt2_infohash: format!("btmh:1220{}", dict_torrent.v2_infohash),
            byte_len: dict_artifact.bytes.len() as u64,
            mirror_urls: vec![], // Strictly BitTorrent v2 P2P only!
            description: Some("Pinned Stage A STEM Zstd dictionary".into()),
        }],
    };
    let signed = SignedRootManifest::sign_new(manifest_payload, &kp).unwrap();
    signed
        .save_json(&shard_dir.join("root_manifest.json"))
        .unwrap();

    // Fresh ReaderEngine with EMPTY `slicer_cas` (zero pre-installed codecs).
    let engine = ReaderEngine::open(&app_dir, true).unwrap();
    assert!(engine.list_installed_codecs().is_empty());
    engine
        .upsert_curator(
            "Open STEM Collective".into(),
            GovernancePolicy::single_key(&kp.public_key_bytes()),
            90,
            Some(shard_dir),
            vec![],
            vec![],
            None,
        )
        .unwrap();

    let doc = CatalogDocument {
        work_cluster_id: b2.work_cluster_id.clone(),
        title: b2.metadata.title.clone(),
        author: Some("Emmy Noether".into()),
        isbn13: None,
        doi: None,
        language: Some("en".into()),
        format: "rbk".into(),
        year: Some(1955),
        is_stem: true,
        filesize: target_rec.uncompressed_length,
        demand_score: 95.0,
        file_sha256: target_rec.file_sha256.clone(),
        file_md5: None,
        bt2_merkle_root: None,
        v1_infohash: target_rec.v1_infohash.clone(),
        v2_infohash: None,
        collection_name: Some("stem-en-0001".into()),
        oa_pdf_url: None,
        retrieval_json: Some(serde_json::to_string(&target_rec).unwrap()),
    };

    let job = engine
        .download_book_blocking(DownloadRequest {
            doc,
            hot_v2_torrent_path: None,
            hot_peers: vec![format!("127.0.0.1:{}", codec_seeder.listen_port())],
            cold_peers: vec![format!("127.0.0.1:{}", rpk_seeder.listen_port())],
            cold_torrent_path: None,
            fallback_sources: vec![],
        })
        .unwrap();

    assert_eq!(job.state, DownloadState::Completed);
    assert_eq!(job.source_tier.as_deref(), Some("cold-v1-promoted"));
    let cached = job.completed_book.unwrap();

    // Pinned Stage A dictionary must now be automatically installed & verified in `slicer_cas`!
    let codecs = engine.list_installed_codecs();
    assert!(
        codecs
            .iter()
            .any(|c| c.artifact_sha256 == dict_artifact.sha256_hex && c.codec == "zstd_dict"),
        "expected Stage A ZstdDict to be auto-fetched and cached in slicer_cas, found: {codecs:?}"
    );

    // Downloaded book opens cleanly in the native reflowable reader with exact 2nd-edition text!
    let parsed = engine.open_readable_book(&cached.file_sha256).unwrap();
    assert!(parsed.chapters[0]
        .body_html
        .contains("Revised 2nd edition proof of Noether"));
}

/// Proves Stage B (`NeuralAns` `.rnlm`) pinned models are automatically fetched over verified
/// HTTP mirrors (rejecting a tampered mirror!) during BOTH Cold `.rpk` P2P slicing AND direct
/// local `.rpk` opening (`open_book_from_rpk`).
#[test]
fn stage_b_pinned_neural_model_auto_fetched_over_http_mirror_and_rejects_tampering() {
    let tmp = tempdir().unwrap();
    let rpk_dir = tmp.path().join("rpk_neural_seeder");
    let mirror_root = tmp.path().join("http_mirror");
    let shard_dir = tmp.path().join("curator_shard");
    let app_dir = tmp.path().join("reader_neural_app");
    fs::create_dir_all(&rpk_dir).unwrap();
    fs::create_dir_all(mirror_root.join("codecs")).unwrap();
    fs::create_dir_all(&shard_dir).unwrap();

    let b1 = make_canonical_book(
        "w:shannon",
        "A Mathematical Theory of Communication",
        "Claude Shannon",
        "1st ed",
        "Arithmetic coding paired with an autoregressive predictor reaches Shannon entropy",
    );
    let b2 = make_canonical_book(
        "w:turing",
        "On Computable Numbers",
        "Alan Turing",
        "1st ed",
        "Deterministic integer arithmetic guarantees bit-exact cross-platform lossless decoding",
    );

    let rbk1 = encode_rbook(&b1).unwrap();
    let rbk2 = encode_rbook(&b2).unwrap();
    let (model, model_bytes) = train_rnlm_from_corpus(
        &[rbk1.as_slice(), rbk2.as_slice()],
        &TrainRnlmOptions {
            d_model: 16,
            n_layers: 1,
            epochs: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let model = Arc::new(model);

    // Host BOTH a tampered `.rnlm` (listed first!) and the genuine `.rnlm` (listed second!).
    let mut tampered_bytes = model_bytes.clone();
    let last = tampered_bytes.len() - 1;
    tampered_bytes[last] ^= 0xFF;
    fs::write(mirror_root.join("codecs/tampered.rnlm"), &tampered_bytes).unwrap();
    fs::write(
        mirror_root.join("codecs/raivo-rwkv-e2e-v1.rnlm"),
        &model_bytes,
    )
    .unwrap();

    let server = TestHttpServer::start(mirror_root);

    let piece_length = 32_768u32;
    let rpk_path = rpk_dir.join("neural-en-0001.rpk");
    build_rpk_file(
        &rpk_path,
        vec![b1.clone(), b2.clone()],
        &RpkBuildOptions {
            shard_name: "neural-en-0001".into(),
            piece_length,
            target_frame_pieces: 1,
            max_books_per_frame: 2,
            zstd_level: 3,
            use_zstd_dict: false,
            max_dict_bytes: 0,
            external_dict: None,
            external_neural: Some(ExternalNeuralCodec {
                codec_id: "raivo-rwkv-e2e-v1".into(),
                model: Arc::clone(&model),
                chunk_size: DEFAULT_NEURAL_CHUNK_BYTES,
            }),
            enable_edition_deltas: true,
        },
    )
    .unwrap();

    let rpk_v1_torrent = build_v1_torrent_for_single_file(&rpk_path, piece_length);
    let rpk_meta = TorrentMeta::from_bytes(&rpk_v1_torrent).unwrap();
    let (records, _) = index_torrent(
        &rpk_meta,
        Some(&rpk_dir),
        &IndexOptions {
            inspect_containers: true,
            hash_payloads: false,
            require_containers: true,
            infer_md5_from_filename: false,
        },
    )
    .unwrap();
    let target_rec = records
        .iter()
        .find(|r| r.inner_path.as_deref() == Some(&format!("{}.rbk", b2.edition_id)))
        .unwrap()
        .clone();

    let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let sh = seeder
        .add_torrent_bytes(&rpk_v1_torrent, &rpk_dir, true, false, false)
        .unwrap();
    seeder.wait_for_seeding(sh, Duration::from_secs(10)).unwrap();

    let kp = CuratorKeypair::generate().unwrap();
    let manifest_payload = RootManifestPayload {
        schema_version: MANIFEST_SCHEMA_VERSION,
        curator_pubkey: kp.pkarr_uri(),
        curator_name: "Neural Frontier Archive".into(),
        sequence: 1,
        timestamp: 1_797_724_800,
        base_index_bt2: format!("btmh:1220{}", "c".repeat(64)),
        base_manifest_sha256: "d".repeat(64),
        delta_segments: vec![],
        offline_sqlite_bt2: None,
        bootstrap_relays: vec![],
        key_rotation: None,
        recommended_curators: vec![],
        codec_artifacts: vec![CodecArtifactPin {
            codec_id: "raivo-rwkv-e2e-v1".into(),
            codec: CodecKind::NeuralAns,
            language: "en".into(),
            domain: "stem".into(),
            artifact_sha256: model.sha256_hex.clone(),
            bt2_infohash: format!("btmh:1220{}", "e".repeat(64)),
            byte_len: model_bytes.len() as u64,
            mirror_urls: vec![
                format!("{}/codecs/tampered.rnlm", server.base_url()),
                format!("{}/codecs/raivo-rwkv-e2e-v1.rnlm", server.base_url()),
            ],
            description: Some("Frozen Stage B Int8 RWKV neural entropy model".into()),
        }],
    };
    let signed = SignedRootManifest::sign_new(manifest_payload, &kp).unwrap();
    signed
        .save_json(&shard_dir.join("root_manifest.json"))
        .unwrap();

    let engine = ReaderEngine::open(&app_dir, true).unwrap();
    engine
        .upsert_curator(
            "Neural Frontier Archive".into(),
            GovernancePolicy::single_key(&kp.public_key_bytes()),
            95,
            Some(shard_dir),
            vec![],
            vec![],
            None,
        )
        .unwrap();

    // 1. P2P `.rpk` wire slice auto-fetches `.rnlm` (rejecting tampered mirror, accepting genuine!).
    let doc = CatalogDocument {
        work_cluster_id: b2.work_cluster_id.clone(),
        title: b2.metadata.title.clone(),
        author: Some("Alan Turing".into()),
        isbn13: None,
        doi: None,
        language: Some("en".into()),
        format: "rbk".into(),
        year: Some(1955),
        is_stem: true,
        filesize: target_rec.uncompressed_length,
        demand_score: 99.0,
        file_sha256: target_rec.file_sha256.clone(),
        file_md5: None,
        bt2_merkle_root: None,
        v1_infohash: target_rec.v1_infohash.clone(),
        v2_infohash: None,
        collection_name: Some("neural-en-0001".into()),
        oa_pdf_url: None,
        retrieval_json: Some(serde_json::to_string(&target_rec).unwrap()),
    };

    let job = engine
        .download_book_blocking(DownloadRequest {
            doc,
            hot_v2_torrent_path: None,
            hot_peers: vec![],
            cold_peers: vec![format!("127.0.0.1:{}", seeder.listen_port())],
            cold_torrent_path: None,
            fallback_sources: vec![],
        })
        .unwrap();
    assert_eq!(job.state, DownloadState::Completed);
    let cached = job.completed_book.unwrap();
    let parsed = engine.open_readable_book(&cached.file_sha256).unwrap();
    assert!(parsed.chapters[0]
        .body_html
        .contains("bit-exact cross-platform lossless decoding"));

    // 2. Wipe `slicer_cas` and verify direct local `.rpk` opening (`open_book_from_rpk`)
    //    also auto-fetches the missing pinned Stage B model seamlessly!
    fs::remove_dir_all(engine.slicer_cas_dir()).unwrap();
    assert!(!engine.inspect_local_rpk(&rpk_path).unwrap().external_codec_installed);
    let direct_parsed = engine.open_book_from_rpk(&rpk_path, &b1.edition_id).unwrap();
    assert!(direct_parsed.chapters[0]
        .body_html
        .contains("reaches Shannon entropy"));
    assert!(engine.inspect_local_rpk(&rpk_path).unwrap().external_codec_installed);
}

/// Proves Tier 2 lazy figures/images fetch on demand over curator HTTP mirrors, strictly reject
/// tampered payloads, persist atomically into `GlobalAssetPool`, and inline offline on reopen.
#[test]
fn tier2_lazy_asset_on_demand_fetch_verifies_sha256_and_persists_offline() {
    let tmp = tempdir().unwrap();
    let app_dir = tmp.path().join("reader_t2_app");
    let bad_mirror_root = tmp.path().join("bad_mirror");
    let good_mirror_root = tmp.path().join("good_mirror");

    let png_sha = hex::encode(Sha256::digest(TINY_PNG_A));
    let shard = &png_sha[0..2];

    // Mirror 1 serves tampered bytes under the expected Tier 2 path!
    let bad_path = bad_mirror_root.join(format!("tier2_assets/assets/{shard}/{png_sha}.png"));
    fs::create_dir_all(bad_path.parent().unwrap()).unwrap();
    let mut tampered = TINY_PNG_A.to_vec();
    let last_idx = tampered.len() - 1;
    tampered[last_idx] ^= 0x5A;
    fs::write(&bad_path, &tampered).unwrap();
    let bad_server = TestHttpServer::start(bad_mirror_root);

    // Mirror 2 serves genuine verified PNG under `<site>/assets/<ab>/<sha>.png`!
    let good_path = good_mirror_root.join(format!("assets/{shard}/{png_sha}.png"));
    fs::create_dir_all(good_path.parent().unwrap()).unwrap();
    fs::write(&good_path, TINY_PNG_A).unwrap();
    let mut good_server = TestHttpServer::start(good_mirror_root);

    let mut book = make_canonical_book(
        "w:fig-book",
        "Illustrated Optics",
        "Isaac Newton",
        "1st ed",
        "Prism dispersion diagram stored in deduplicated Tier 2 media pool",
    );
    book.assets.push(AssetRef {
        sha256: png_sha.clone(),
        kind: AssetKind::FigureImage,
        mime_type: "image/png".into(),
        byte_len: TINY_PNG_A.len() as u64,
        width: Some(1),
        height: Some(1),
        original_name: Some("prism.png".into()),
        font_family_token: None,
    });
    book.chapters[0].blocks.push(Block::Figure {
        asset_sha256: png_sha.clone(),
        alt: "Prism refraction diagram".into(),
        caption: Some(vec![Inline::Text {
            v: "Figure 1: Prism refraction".into(),
        }]),
        width_pct: Some(75),
    });
    book.finalize_edition_id().unwrap();

    let rbk_path = tmp.path().join("optics.rbk");
    fs::write(&rbk_path, encode_rbook(&book).unwrap()).unwrap();

    let engine = ReaderEngine::open(&app_dir, true).unwrap();
    let cached = engine
        .import_local_book(&rbk_path, None, None, None, None)
        .unwrap();

    // Before clicking the lazy figure: renders `.rbook-figure-lazy` placeholder, NO data URI yet.
    let before = engine.open_readable_book(&cached.file_sha256).unwrap();
    assert!(before.chapters[0].body_html.contains("rbook-figure-lazy"));
    assert!(!before.chapters[0].body_html.contains("data:image/png;base64,"));

    // 1. Tampered mirror MUST be strictly rejected and leave `tier2_assets` clean!
    let bad_err = engine
        .fetch_tier2_asset(
            &png_sha,
            Some(&cached.file_sha256),
            None,
            None,
            &[],
            &[bad_server.base_url()],
        )
        .unwrap_err();
    assert!(
        bad_err.to_string().contains("SHA-256 mismatch"),
        "expected SHA-256 mismatch rejection, got: {bad_err}"
    );

    // 2. Subscribe a curator with `/catalog` mirror URL so parent site root `/assets/<ab>/<sha>.png` resolves!
    let kp = CuratorKeypair::generate().unwrap();
    engine
        .upsert_curator(
            "Optics Mirror".into(),
            GovernancePolicy::single_key(&kp.public_key_bytes()),
            80,
            None,
            vec![],
            vec![format!("{}/catalog", good_server.base_url())],
            None,
        )
        .unwrap();

    let fetched = engine
        .fetch_tier2_asset(&png_sha, Some(&cached.file_sha256), None, None, &[], &[])
        .unwrap();
    assert_eq!(fetched.source_tier, "tier2-http-mirror");
    assert_eq!(fetched.mime_type, "image/png");
    assert_eq!(fetched.sha256, png_sha);
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&fetched.data_base64)
            .unwrap(),
        TINY_PNG_A
    );

    // 3. Shut down HTTP mirror — subsequent fetches & book re-opens work 100% OFFLINE!
    good_server.shutdown();
    let offline_hit = engine
        .fetch_tier2_asset(&png_sha, Some(&cached.file_sha256), None, None, &[], &[])
        .unwrap();
    assert_eq!(offline_hit.source_tier, "local-tier2-pool");

    let after = engine.open_readable_book(&cached.file_sha256).unwrap();
    assert!(after.chapters[0].body_html.contains("data:image/png;base64,"));
    assert!(!after.chapters[0].body_html.contains("rbook-figure-lazy"));
}

/// Proves Tier 3 on-demand original scan facsimile fetching works across:
/// - pinned single-page facsimile images over curator HTTP mirrors + offline caching,
/// - live BitTorrent v2 `.cbz` scan archives (extracting exact 1-indexed page N), and
/// - live BitTorrent v2 `.pdf` scan archives (passing exact `page_number` for PDF.js).
#[test]
fn tier3_facsimile_page_fetches_pinned_scan_image_and_p2p_cbz_and_pdf_containers() {
    let tmp = tempdir().unwrap();
    let app_dir = tmp.path().join("reader_t3_app");
    let mirror_root = tmp.path().join("t3_mirror");
    let cbz_seed_dir = tmp.path().join("cbz_seeder");
    let pdf_seed_dir = tmp.path().join("pdf_seeder");
    fs::create_dir_all(&cbz_seed_dir).unwrap();
    fs::create_dir_all(&pdf_seed_dir).unwrap();

    // --- Part A: Pinned single-page facsimile image on curator Tier 3 HTTP mirror ---
    let scan_sha = hex::encode(Sha256::digest(TINY_PNG_B));
    let shard = &scan_sha[0..2];
    let scan_mirror_path = mirror_root.join(format!("tier3_facsimiles/{shard}/{scan_sha}.png"));
    fs::create_dir_all(scan_mirror_path.parent().unwrap()).unwrap();
    fs::write(&scan_mirror_path, TINY_PNG_B).unwrap();
    let mut t3_server = TestHttpServer::start(mirror_root);

    let engine = ReaderEngine::open(&app_dir, true).unwrap();
    let kp = CuratorKeypair::generate().unwrap();
    engine
        .upsert_curator(
            "Archival Scans".into(),
            GovernancePolicy::single_key(&kp.public_key_bytes()),
            85,
            None,
            vec![],
            vec![format!("{}/catalog", t3_server.base_url())],
            None,
        )
        .unwrap();

    let mut book_a = make_canonical_book(
        "w:manuscript-a",
        "Early Printing Specimen",
        "Historical Press",
        "1st ed",
        "Dense blackletter page with low OCR confidence",
    );
    book_a.chapters[0].blocks.insert(
        1,
        Block::PageBreak {
            print_label: "vii".into(),
            facsimile_page: Some(7),
            ocr_confidence: Some(58),
        },
    );
    book_a.facsimile_fallbacks.push(FacsimilePageRef {
        page_number: 7,
        print_label: Some("vii".into()),
        confidence: 58,
        reason: "low_ocr_confidence".into(),
        facsimile_asset_sha256: Some(scan_sha.clone()),
    });
    book_a.finalize_edition_id().unwrap();
    let path_a = tmp.path().join("book_a.rbk");
    fs::write(&path_a, encode_rbook(&book_a).unwrap()).unwrap();
    let cached_a = engine
        .import_local_book(&path_a, None, None, None, None)
        .unwrap();

    let parsed_a = engine.open_readable_book(&cached_a.file_sha256).unwrap();
    assert!(parsed_a.chapters[0]
        .body_html
        .contains("rbook-facsimile-banner"));
    assert!(parsed_a.chapters[0]
        .body_html
        .contains("data-facsimile-page=\"7\""));

    let fac_a = engine
        .fetch_tier3_facsimile_page(Some(&cached_a.file_sha256), None, None, 7, &[], &[])
        .unwrap();
    assert_eq!(fac_a.kind, "image");
    assert_eq!(fac_a.mime_type, "image/png");
    assert_eq!(fac_a.page_number, 7);
    assert_eq!(fac_a.print_label.as_deref(), Some("vii"));
    assert_eq!(fac_a.confidence, Some(58));
    assert_eq!(fac_a.source_tier, "tier3-http-mirror");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&fac_a.data_base64)
            .unwrap(),
        TINY_PNG_B
    );

    // Shut down HTTP mirror -> second click hits local Tier 3 cache offline!
    t3_server.shutdown();
    let fac_a_cached = engine
        .fetch_tier3_facsimile_page(Some(&cached_a.file_sha256), None, None, 7, &[], &[])
        .unwrap();
    assert_eq!(fac_a_cached.source_tier, "local-tier3-cache");

    // --- Part B: Live BitTorrent v2 Tier 3 CBZ Original Scan Container ---
    let cbz_bytes = build_test_zip(&[
        ("scan/page_001.png", TINY_PNG_A, false),
        ("scan/page_002.png", TINY_PNG_B, true),
    ]);
    let cbz_path = cbz_seed_dir.join("original_scans.cbz");
    fs::write(&cbz_path, &cbz_bytes).unwrap();
    let cbz_torrent = create_torrent(&cbz_path, 16_384, true, vec![], "tier3-cbz").unwrap();

    let cbz_seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let cbz_h = cbz_seeder
        .add_torrent_bytes(&cbz_torrent.torrent_bytes, &cbz_seed_dir, true, false, false)
        .unwrap();
    cbz_seeder
        .wait_for_seeding(cbz_h, Duration::from_secs(10))
        .unwrap();

    let mut book_b = make_canonical_book(
        "w:manuscript-b",
        "Scanned Botanical Atlas",
        "Natural History Archive",
        "1st ed",
        "Botanical plate page preserved in Tier 3 CBZ swarm",
    );
    book_b.provenance.source_format = "cbz".into();
    book_b.provenance.tier3_facsimile_infohash = Some(format!("btmh:1220{}", cbz_torrent.v2_infohash));
    book_b.facsimile_fallbacks.push(FacsimilePageRef {
        page_number: 2,
        print_label: Some("Plate II".into()),
        confidence: 61,
        reason: "illustration_plate".into(),
        facsimile_asset_sha256: None,
    });
    book_b.finalize_edition_id().unwrap();
    let path_b = tmp.path().join("book_b.rbk");
    fs::write(&path_b, encode_rbook(&book_b).unwrap()).unwrap();
    let cached_b = engine
        .import_local_book(&path_b, None, None, None, None)
        .unwrap();

    let fac_b_p2 = engine
        .fetch_tier3_facsimile_page(
            Some(&cached_b.file_sha256),
            None,
            None,
            2,
            &[format!("127.0.0.1:{}", cbz_seeder.listen_port())],
            &[],
        )
        .unwrap();
    assert_eq!(fac_b_p2.kind, "image");
    assert_eq!(fac_b_p2.source_tier, "tier3-cbz-p2p");
    assert_eq!(fac_b_p2.print_label.as_deref(), Some("Plate II"));
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&fac_b_p2.data_base64)
            .unwrap(),
        TINY_PNG_B
    );

    // Page 1 now resolves offline straight from cached `source.cbz` (zero peers!)
    let fac_b_p1 = engine
        .fetch_tier3_facsimile_page(Some(&cached_b.file_sha256), None, None, 1, &[], &[])
        .unwrap();
    assert_eq!(fac_b_p1.source_tier, "local-tier3-cache");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&fac_b_p1.data_base64)
            .unwrap(),
        TINY_PNG_A
    );

    // --- Part C: Live BitTorrent v2 Tier 3 PDF Original Scan Container ---
    let minimal_pdf = b"%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\n%%EOF\n";
    let pdf_path = pdf_seed_dir.join("original_scan.pdf");
    fs::write(&pdf_path, minimal_pdf).unwrap();
    let pdf_torrent = create_torrent(&pdf_path, 16_384, true, vec![], "tier3-pdf").unwrap();

    let pdf_seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let pdf_h = pdf_seeder
        .add_torrent_bytes(&pdf_torrent.torrent_bytes, &pdf_seed_dir, true, false, false)
        .unwrap();
    pdf_seeder
        .wait_for_seeding(pdf_h, Duration::from_secs(10))
        .unwrap();

    let mut book_c = make_canonical_book(
        "w:manuscript-c",
        "Dense Tensor Calculus",
        "Riemann & Levi-Civita",
        "1st ed",
        "Dense multi-column math equations backed by Tier 3 PDF facsimile",
    );
    book_c.provenance.source_format = "pdf".into();
    book_c.provenance.tier3_facsimile_infohash = Some(format!("btmh:1220{}", pdf_torrent.v2_infohash));
    book_c.facsimile_fallbacks.push(FacsimilePageRef {
        page_number: 3,
        print_label: Some("3".into()),
        confidence: 52,
        reason: "dense_math_table".into(),
        facsimile_asset_sha256: None,
    });
    book_c.finalize_edition_id().unwrap();
    let path_c = tmp.path().join("book_c.rbk");
    fs::write(&path_c, encode_rbook(&book_c).unwrap()).unwrap();
    let cached_c = engine
        .import_local_book(&path_c, None, None, None, None)
        .unwrap();

    let fac_c = engine
        .fetch_tier3_facsimile_page(
            Some(&cached_c.file_sha256),
            None,
            None,
            3,
            &[format!("127.0.0.1:{}", pdf_seeder.listen_port())],
            &[],
        )
        .unwrap();
    assert_eq!(fac_c.kind, "pdf");
    assert_eq!(fac_c.page_number, 3);
    assert_eq!(fac_c.mime_type, "application/pdf");
    assert_eq!(fac_c.source_tier, "tier3-pdf-p2p");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&fac_c.data_base64)
            .unwrap(),
        minimal_pdf
    );
}

#[test]
fn canonicalize_on_promote_transcodes_reflowable_epub_when_enabled_and_preserves_raw_by_default() {
    let tmp = tempdir().unwrap();
    let mirror_root = tmp.path().join("oa_mirror");
    fs::create_dir_all(&mirror_root).unwrap();

    // Build a valid minimal stored EPUB containing a PNG image asset
    let png = TINY_PNG_A.to_vec();
    let png_sha = hex::encode(Sha256::digest(&png));
    let ab = &png_sha[0..2];
    let cd = &png_sha[2..4];
    let container = br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
    let opf = br#"<?xml version="1.0" encoding="utf-8"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Promote Test</dc:title><dc:creator>Ada</dc:creator><dc:language>en</dc:language></metadata><manifest><item id="img1" href="fig.png" media-type="image/png"/><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="ch1"/></spine></package>"#;
    let ch1 = br#"<html><body><h1>Chapter One</h1><p>Organic P2P canonicalization shrinks reflowable EPUB containers cleanly.</p><p><img src="fig.png" alt="Diagram"/></p></body></html>"#;

    let crc32_ieee = |data: &[u8]| -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
            }
        }
        !crc
    };

    let build_zip = |entries: &[(&str, &[u8])]| -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let nb = name.as_bytes();
            let offset = out.len() as u32;
            let crc = crc32_ieee(data);
            let len = data.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&[0u8; 8]);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(nb);
            out.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&[0u8; 8]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0u8; 12]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(nb);
        }
        let cd_off = out.len() as u32;
        let cd_len = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_len.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    };

    let epub_bytes = build_zip(&[
        ("META-INF/container.xml", container),
        ("OEBPS/content.opf", opf),
        ("OEBPS/fig.png", &png),
        ("OEBPS/ch1.xhtml", ch1),
    ]);
    let epub_sha = hex::encode(Sha256::digest(&epub_bytes));
    fs::write(mirror_root.join("sample.epub"), &epub_bytes).unwrap();
    let server = TestHttpServer::start(mirror_root);

    let make_req = |cluster: &str| DownloadRequest {
        doc: CatalogDocument {
            work_cluster_id: cluster.into(),
            title: "Promote Test".into(),
            author: Some("Ada".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(2026),
            is_stem: false,
            filesize: epub_bytes.len() as u64,
            demand_score: 10.0,
            file_sha256: Some(epub_sha.clone()),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: None,
            oa_pdf_url: Some(format!("{}/sample.epub", server.base_url())),
            retrieval_json: None,
        },
        hot_v2_torrent_path: None,
        hot_peers: vec![],
        cold_peers: vec![],
        cold_torrent_path: None,
        fallback_sources: vec![],
    };

    // 1. Default (`canonicalize_on_promote = false`): retains exact original EPUB bytes & BEP 19 WebSeed
    let app_raw = tmp.path().join("app_raw");
    let engine_raw = ReaderEngine::open(&app_raw, true).unwrap();
    let job_raw = engine_raw
        .download_book_blocking(make_req("w:promote-raw"))
        .unwrap();
    let raw_book = job_raw.completed_book.as_ref().unwrap();
    assert_eq!(raw_book.format, "epub");
    assert_eq!(fs::read(&raw_book.file_path).unwrap(), epub_bytes);
    let raw_torrent = fs::read(raw_book.v2_torrent_path.as_ref().unwrap()).unwrap();
    let raw_torrent_str = String::from_utf8_lossy(&raw_torrent);
    assert!(
        raw_torrent_str.contains("/sample.epub"),
        "raw EPUB Hot v2 torrent should keep its matching BEP 19 WebSeed"
    );

    // 2. Opt-in (`canonicalize_on_promote = true`): promotes deterministic RBK1 + 2-level Tier 2 pool
    //    and strips the stale `.epub` WebSeed so peers never fetch mismatched bytes.
    let app_rbk = tmp.path().join("app_rbk");
    let engine_rbk = ReaderEngine::open(&app_rbk, true).unwrap();
    let mut s = engine_rbk.status_snapshot().settings;
    s.canonicalize_on_promote = true;
    engine_rbk.update_settings(s).unwrap();

    let job_rbk = engine_rbk
        .download_book_blocking(make_req("w:promote-rbk"))
        .unwrap();
    let promoted = job_rbk.completed_book.as_ref().unwrap();
    assert_eq!(promoted.format, "rbk");
    assert!(job_rbk.source_tier.as_deref().unwrap_or("").ends_with("-rbk"));
    let promoted_bytes = fs::read(&promoted.file_path).unwrap();
    assert_eq!(&promoted_bytes[..4], b"RBK1");
    let promoted_torrent = fs::read(promoted.v2_torrent_path.as_ref().unwrap()).unwrap();
    let promoted_torrent_str = String::from_utf8_lossy(&promoted_torrent);
    assert!(
        !promoted_torrent_str.contains("/sample.epub") && !promoted_torrent_str.contains("url-list"),
        "transcoded .rbk Hot v2 torrent must NOT carry stale .epub BEP 19 WebSeed"
    );
    assert!(app_rbk
        .join(format!("tier2_assets/assets/{ab}/{cd}/{png_sha}.png"))
        .is_file());

    let readable = engine_rbk.open_readable_book(&promoted.file_sha256).unwrap();
    assert!(readable.chapters[0]
        .body_html
        .contains("Organic P2P canonicalization shrinks"));
}
