//! End-to-end integration tests verifying native `.rbk` and `.rpk` reading, Tier 2 asset
//! inlining, Stage A (`ZstdDict`) + Stage B (`NeuralAns`) verified codec installation,
//! on-the-fly EPUB 3.3 / HTML5 synthesis, and KOReader / OPDS Wi-Fi Sync streaming.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use canonical_ir::{
    encode_rbook, AssetKind, AssetRef, Block, BookMetadata, CanonicalBook, CanonicalChapter,
    ExtractedAsset, Inline, MathSyntax, ProvenanceRecord, StylePreset,
};
use corpus_pack::{
    build_rpk_file, train_immutable_domain_dictionary, ExternalCodecDict, ExternalNeuralCodec,
    GlobalAssetPool, RpkBuildOptions,
};
use neural_codec::{train_rnlm_from_corpus, TrainRnlmOptions, DEFAULT_NEURAL_CHUNK_BYTES};
use reader_core::{parse_epub_bytes, ReaderEngine};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
    0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
    0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
    0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
    0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

fn make_rich_canonical_book(
    title: &str,
    work_cluster_id: &str,
    edition_tag: &str,
    extra_sentence: &str,
    asset_sha: Option<&str>,
) -> CanonicalBook {
    let mut blocks_ch1 = vec![
        Block::Heading {
            level: 1,
            id: Some("ch1-h1".into()),
            c: vec![Inline::Text {
                v: "Chapter I: Thermodynamic Entropy".into(),
            }],
        },
        Block::PageBreak {
            print_label: "14".into(),
            facsimile_page: Some(14),
            ocr_confidence: Some(72), // below default 85 -> triggers Tier 3 banner
        },
        Block::Paragraph {
            c: vec![
                Inline::Text {
                    v: format!(
                        "Entropy measures information density across canonical archives ({edition_tag}). "
                    ),
                },
                Inline::Emphasis {
                    c: vec![Inline::Text {
                        v: extra_sentence.to_owned(),
                    }],
                },
                Inline::FootnoteRef { id: "1".into() },
            ],
            align: None,
        },
        Block::MathBlock {
            syntax: MathSyntax::Latex,
            source: "H(X) = -\\sum_i p_i \\log_2 p_i".into(),
            label: Some("1.1".into()),
        },
        Block::Table {
            caption: Some(vec![Inline::Text {
                v: "Corpus Storage Tiers".into(),
            }]),
            headers: vec![vec![
                vec![Inline::Text { v: "Tier".into() }],
                vec![Inline::Text { v: "Codec".into() }],
            ]],
            rows: vec![vec![
                vec![Inline::Text { v: "Tier 1".into() }],
                vec![Inline::Text {
                    v: "ZstdDict / NeuralAns".into(),
                }],
            ]],
        },
    ];

    let mut assets = Vec::new();
    let mut cover_asset_sha256 = None;
    if let Some(sha) = asset_sha {
        cover_asset_sha256 = Some(sha.to_owned());
        assets.push(AssetRef {
            sha256: sha.to_owned(),
            kind: AssetKind::CoverImage,
            mime_type: "image/png".into(),
            byte_len: TINY_PNG.len() as u64,
            width: Some(1),
            height: Some(1),
            original_name: Some("cover.png".into()),
            font_family_token: None,
        });
        blocks_ch1.push(Block::Figure {
            asset_sha256: sha.to_owned(),
            alt: "Diagram of entropy curve".into(),
            caption: Some(vec![Inline::Text {
                v: "Figure 1: Deduplicated Tier 2 diagram".into(),
            }]),
            width_pct: Some(80),
        });
    }

    let mut footnotes = BTreeMap::new();
    footnotes.insert(
        "1".to_owned(),
        vec![Block::Paragraph {
            c: vec![Inline::Text {
                v: "Shannon, C. E. (1948), Bell System Technical Journal.".into(),
            }],
            align: None,
        }],
    );

    let mut book = CanonicalBook {
        schema_version: canonical_ir::RBOOK_SCHEMA_VERSION,
        edition_id: String::new(),
        work_cluster_id: work_cluster_id.to_owned(),
        metadata: BookMetadata {
            title: title.to_owned(),
            subtitle: None,
            authors: vec!["Claude E. Shannon".into(), "Ada Lovelace".into()],
            language: Some("en".into()),
            year: Some(1948),
            publisher: Some("Raivo Preservation Press".into()),
            edition_label: Some(edition_tag.to_owned()),
            isbn13: None,
            doi: None,
            subjects: vec!["Information Theory".into()],
            domain: Some("stem".into()),
            is_stem: true,
            cover_asset_sha256,
        },
        style_preset: StylePreset::AcademicSingleCol,
        style_overrides: Vec::new(),
        toc: Vec::new(),
        chapters: vec![
            CanonicalChapter {
                id: "ch1".into(),
                title: "Chapter I: Thermodynamic Entropy".into(),
                blocks: blocks_ch1,
            },
            CanonicalChapter {
                id: "ch2".into(),
                title: "Chapter II: Source Coding Theorem".into(),
                blocks: vec![
                    Block::Heading {
                        level: 1,
                        id: Some("ch2-h1".into()),
                        c: vec![Inline::Text {
                            v: "Chapter II: Source Coding Theorem".into(),
                        }],
                    },
                    Block::Paragraph {
                        c: vec![Inline::Text {
                            v: "A frozen integer predictor paired with rANS achieves lossless bit-exact reconstruction across every CPU architecture.".into(),
                        }],
                        align: None,
                    },
                ],
            },
        ],
        footnotes,
        assets,
        facsimile_fallbacks: Vec::new(),
        provenance: ProvenanceRecord {
            source_format: "epub".into(),
            source_sha256: Some("ab".repeat(32)),
            source_md5: Some("cd".repeat(16)),
            source_byte_len: 120_000,
            ocr_engine: None,
            overall_confidence: 92,
            needs_vlm_ocr: false,
            tier3_facsimile_infohash: None,
        },
    };
    book.finalize_edition_id().unwrap();
    book
}

fn http_get(addr: &str, path: &str) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    (status, head, raw[split + 4..].to_vec())
}

#[test]
fn rbk_import_native_read_tier2_assets_export_and_koreader_wifi_sync_synthesis() {
    let tmp = tempdir().unwrap();
    let engine = ReaderEngine::open(&tmp.path().join("app_data"), true).unwrap();

    // Populate Tier 2 GlobalAssetPool inside engine.tier2_assets_dir()
    let asset_sha = hex::encode(Sha256::digest(TINY_PNG));
    let mut pool = GlobalAssetPool::open(engine.tier2_assets_dir()).unwrap();
    pool.put_asset(&ExtractedAsset {
        meta: AssetRef {
            sha256: asset_sha.clone(),
            kind: AssetKind::CoverImage,
            mime_type: "image/png".into(),
            byte_len: TINY_PNG.len() as u64,
            width: Some(1),
            height: Some(1),
            original_name: Some("cover.png".into()),
            font_family_token: None,
        },
        bytes: TINY_PNG.to_vec(),
    })
    .unwrap();
    pool.flush().unwrap();

    // Write canonical .rbk file and import into native ReaderEngine
    let book = make_rich_canonical_book(
        "Principles of Lossless Archiving",
        "W-ARCH-001",
        "1st Edition",
        "Every canonical AST compiles to clean HTML and EPUB 3.3 on the fly.",
        Some(&asset_sha),
    );
    let rbk_bytes = encode_rbook(&book).unwrap();
    let rbk_path = tmp.path().join("principles.rbk");
    fs::write(&rbk_path, &rbk_bytes).unwrap();

    let imported = engine
        .import_local_book(&rbk_path, None, None, None, None)
        .unwrap();
    assert_eq!(imported.format, "rbk");
    assert_eq!(imported.title, "Principles of Lossless Archiving");
    assert_eq!(
        imported.author.as_deref(),
        Some("Claude E. Shannon, Ada Lovelace")
    );
    assert_eq!(imported.language.as_deref(), Some("en"));
    assert_eq!(imported.year, Some(1948));
    assert_eq!(imported.work_cluster_id.as_deref(), Some("W-ARCH-001"));

    // 1. Open directly in native reflowable reader with Tier 2 figure inlined as data: URI!
    let parsed = engine.open_readable_book(&imported.file_sha256).unwrap();
    assert_eq!(parsed.title, "Principles of Lossless Archiving");
    assert_eq!(parsed.chapters.len(), 2);
    assert!(parsed.total_words > 20);
    let ch1 = &parsed.chapters[0].body_html;
    assert!(ch1.contains("rbook-math-block"));
    assert!(ch1.contains("rbook-table"));
    assert!(ch1.contains("rbook-page-anchor"));
    assert!(ch1.contains("rbook-facsimile-banner"));
    assert!(ch1.contains("rbook-footnotes"));
    assert!(
        ch1.contains("data:image/png;base64,"),
        "Tier 2 asset must be inlined into reader HTML"
    );

    // 2. On-the-fly EPUB 3.3 export -> re-parse with native EPUB parser to prove spec validity!
    let epub_export = engine
        .export_book_as_epub3(&imported.file_sha256, None)
        .unwrap();
    assert_eq!(epub_export.format, "epub");
    let exported_epub_bytes = fs::read(&epub_export.output_path).unwrap();
    assert!(exported_epub_bytes.starts_with(b"PK\x03\x04"));
    assert!(exported_epub_bytes
        .windows(b"application/epub+zip".len())
        .any(|w| w == b"application/epub+zip"));
    let reparsed = parse_epub_bytes(&exported_epub_bytes).unwrap();
    assert_eq!(reparsed.title, "Principles of Lossless Archiving");
    assert_eq!(reparsed.chapters.len(), 2);
    assert!(reparsed.chapters[0]
        .body_html
        .contains("Thermodynamic Entropy"));

    // 3. On-the-fly standalone HTML5 export
    let html_export = engine
        .export_book_as_html(&imported.file_sha256, None)
        .unwrap();
    assert_eq!(html_export.format, "html");
    let html_str = fs::read_to_string(&html_export.output_path).unwrap();
    assert!(html_str.starts_with("<!DOCTYPE html>"));
    assert!(html_str.contains("rbook-cover"));
    assert!(html_str.contains("data:image/png;base64,"));
    assert!(!html_str.to_ascii_lowercase().contains("<script"));

    // 4. KOReader / OPDS Wi-Fi Sync serves .rbk as synthesized EPUB 3.3, HTML5, and raw .rbk!
    let wifi = engine.start_wifi_sync(Some(0), Some(true)).unwrap();
    let pin = wifi.pin.clone().expect("PIN expected");

    let (code_opds, _, opds_raw) = http_get(&wifi.bind_addr, &format!("/opds?pin={pin}"));
    assert_eq!(code_opds, 200);
    let opds = String::from_utf8(opds_raw).unwrap();
    assert!(opds.contains("application/epub+zip"));
    assert!(opds.contains("text/html"));
    assert!(opds.contains("application/vnd.raivo.rbook"));
    assert!(opds.contains("RBK → EPUB 3.3"));

    let (code_portal, _, portal_raw) = http_get(&wifi.bind_addr, &format!("/?pin={pin}"));
    assert_eq!(code_portal, 200);
    let portal = String::from_utf8(portal_raw).unwrap();
    assert!(portal.contains("RBK → EPUB 3.3"));

    let epub_url = format!(
        "/books/{}/Principles_of_Lossless_Archiving.epub?pin={pin}",
        imported.file_sha256
    );
    let (code_epub, head_epub, wifi_epub_bytes) = http_get(&wifi.bind_addr, &epub_url);
    assert_eq!(code_epub, 200);
    assert!(head_epub
        .to_ascii_lowercase()
        .contains("content-type: application/epub+zip"));
    let wifi_reparsed = parse_epub_bytes(&wifi_epub_bytes).unwrap();
    assert_eq!(wifi_reparsed.title, "Principles of Lossless Archiving");
    assert_eq!(wifi_reparsed.chapters.len(), 2);

    let html_url = format!(
        "/books/{}/Principles_of_Lossless_Archiving.html?pin={pin}",
        imported.file_sha256
    );
    let (code_html, head_html, wifi_html_bytes) = http_get(&wifi.bind_addr, &html_url);
    assert_eq!(code_html, 200);
    assert!(head_html
        .to_ascii_lowercase()
        .contains("content-type: text/html"));
    let wifi_html = String::from_utf8(wifi_html_bytes).unwrap();
    assert!(wifi_html.contains("data:image/png;base64,"));

    let raw_url = format!(
        "/books/{}/Principles_of_Lossless_Archiving.rbk?pin={pin}",
        imported.file_sha256
    );
    let (code_raw, _, wifi_rbk_bytes) = http_get(&wifi.bind_addr, &raw_url);
    assert_eq!(code_raw, 200);
    assert_eq!(wifi_rbk_bytes, rbk_bytes);

    engine.stop_wifi_sync();
}

#[test]
fn rpk_stage_a_zstd_dict_and_stage_b_neural_ans_inspect_read_export_and_import() {
    let tmp = tempdir().unwrap();
    let engine = ReaderEngine::open(&tmp.path().join("app_data"), true).unwrap();

    // Two sibling editions sharing work_cluster_id -> 2nd becomes an intra-frame EditionDelta!
    let ed1 = make_rich_canonical_book(
        "Foundations of Information Coding",
        "W-INFO-2026",
        "First Edition",
        "Baseline canonical text stored once per solid frame.",
        None,
    );
    let ed2 = make_rich_canonical_book(
        "Foundations of Information Coding (2nd Revised Ed.)",
        "W-INFO-2026",
        "Second Revised Edition",
        "Revised paragraph stored as a tiny structural EditionDelta against Edition 1.",
        None,
    );

    // -------------------------------------------------------------------------
    // Stage A: External Pinned ZstdDict `.rpk`
    // -------------------------------------------------------------------------
    let samples: Vec<Vec<u8>> = (0..12)
        .map(|i| {
            let b = make_rich_canonical_book(
                &format!("Training Volume {i}"),
                &format!("W-TRAIN-{i}"),
                "Train",
                "Repeated domain vocabulary for Zstandard dictionary training across books.",
                None,
            );
            encode_rbook(&b).unwrap()
        })
        .collect();
    let sample_slices: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
    let dict = train_immutable_domain_dictionary(&sample_slices, 32 * 1024).unwrap();
    let codec_stage_dir = tmp.path().join("external_codecs");
    fs::create_dir_all(&codec_stage_dir).unwrap();
    let dict_path = codec_stage_dir.join("raivo-dict-en-stem-v1.zdict");
    fs::write(&dict_path, &dict.bytes).unwrap();

    // Put the `.rpk` in an isolated folder with NO nearby codec file so CAS install is proven
    let rpk_a_dir = tmp.path().join("isolated_stage_a");
    fs::create_dir_all(&rpk_a_dir).unwrap();
    let rpk_a_path = rpk_a_dir.join("stem_en_stage_a.rpk");
    build_rpk_file(
        &rpk_a_path,
        vec![ed1.clone(), ed2.clone()],
        &RpkBuildOptions {
            shard_name: "en-stem-stage-a".into(),
            piece_length: 64 * 1024,
            max_books_per_frame: 8,
            enable_edition_deltas: true,
            external_dict: Some(ExternalCodecDict {
                codec_id: "raivo-dict-en-stem-v1".into(),
                dict_bytes: dict.bytes.clone(),
            }),
            ..Default::default()
        },
    )
    .unwrap();

    // O(1) tail inspection succeeds BEFORE installing the codec and flags external codec missing
    let ov_before = engine.inspect_local_rpk(&rpk_a_path).unwrap();
    assert_eq!(ov_before.compression_stage, "zstd_dict_external");
    assert_eq!(ov_before.book_count, 2);
    assert_eq!(ov_before.delta_book_count, 1);
    assert!(ov_before.external_codec_required);
    assert!(!ov_before.external_codec_installed);

    // Install verified Stage A dictionary into engine CAS
    let installed_a = engine
        .install_codec_artifact(&dict_path, Some(&dict.sha256_hex))
        .unwrap();
    assert_eq!(installed_a.codec, "zstd_dict");
    assert_eq!(installed_a.artifact_sha256, dict.sha256_hex);

    let ov_after = engine.inspect_local_rpk(&rpk_a_path).unwrap();
    assert!(ov_after.external_codec_installed);

    // Read the EditionDelta book directly from Stage A .rpk into native reader!
    // (Locality sorting by simhash determines which sibling edition is Base vs Delta.)
    let delta_entry = ov_after.books.iter().find(|b| b.is_delta).unwrap();
    let expected_delta_phrase = if delta_entry.edition_id == ed2.edition_id {
        "Second Revised Edition"
    } else {
        "First Edition"
    };
    let parsed_delta = engine
        .open_book_from_rpk(&rpk_a_path, &delta_entry.edition_id)
        .unwrap();
    assert_eq!(parsed_delta.title, delta_entry.title);
    assert!(parsed_delta.chapters[0]
        .body_html
        .contains(expected_delta_phrase));

    // Also verify reading ed2 explicitly by edition_id!
    let parsed_ed2 = engine.open_book_from_rpk(&rpk_a_path, &ed2.edition_id).unwrap();
    assert_eq!(parsed_ed2.title, ed2.metadata.title);
    assert!(parsed_ed2.chapters[0]
        .body_html
        .contains("Second Revised Edition"));

    // Export EPUB 3.3 directly from Stage A .rpk & verify round-trip
    let epub_from_rpk = engine
        .export_book_from_rpk(&rpk_a_path, &delta_entry.edition_id, "epub", None)
        .unwrap();
    let reparsed_rpk_epub = parse_epub_bytes(&fs::read(&epub_from_rpk.output_path).unwrap()).unwrap();
    assert_eq!(reparsed_rpk_epub.title, delta_entry.title);

    // Import into local rolling library shelf
    let imported_from_rpk = engine
        .import_book_from_rpk(&rpk_a_path, &delta_entry.edition_id)
        .unwrap();
    assert_eq!(imported_from_rpk.format, "rbk");
    assert_eq!(imported_from_rpk.source_tier, "rpk-extracted");
    let opened_from_shelf = engine
        .open_readable_book(&imported_from_rpk.file_sha256)
        .unwrap();
    assert_eq!(opened_from_shelf.title, delta_entry.title);

    // -------------------------------------------------------------------------
    // Stage B: Frozen Integer Int8 RWKV `NeuralAns` (`.rnlm`) `.rpk`
    // -------------------------------------------------------------------------
    let train_blob: Vec<u8> = samples.iter().take(4).flatten().copied().collect();
    let (model, rnlm_bytes) = train_rnlm_from_corpus(
        &[train_blob.as_slice()],
        &TrainRnlmOptions {
            d_model: 16,
            d_ffn: 32,
            n_layers: 1,
            adaptive_mix_q10: 1_024,
            adaptive_ctx_order: 6,
            max_train_bytes: 32_768,
            epochs: 1,
            seed: 42,
        },
    )
    .unwrap();
    let rnlm_path = codec_stage_dir.join("raivo-rwkv-int8-en-stem-v1.rnlm");
    fs::write(&rnlm_path, &rnlm_bytes).unwrap();

    let rpk_b_dir = tmp.path().join("isolated_stage_b");
    fs::create_dir_all(&rpk_b_dir).unwrap();
    let rpk_b_path = rpk_b_dir.join("stem_en_stage_b.rpk");
    build_rpk_file(
        &rpk_b_path,
        vec![ed1.clone(), ed2.clone()],
        &RpkBuildOptions {
            shard_name: "en-stem-stage-b".into(),
            piece_length: 64 * 1024,
            max_books_per_frame: 8,
            enable_edition_deltas: true,
            external_neural: Some(ExternalNeuralCodec {
                codec_id: "raivo-rwkv-int8-en-stem-v1".into(),
                model: Arc::new(model.clone()),
                chunk_size: DEFAULT_NEURAL_CHUNK_BYTES,
            }),
            ..Default::default()
        },
    )
    .unwrap();

    let ov_b_before = engine.inspect_local_rpk(&rpk_b_path).unwrap();
    assert_eq!(ov_b_before.compression_stage, "neural_ans");
    assert!(ov_b_before.external_codec_required);
    assert!(!ov_b_before.external_codec_installed);

    // Install verified Stage B `.rnlm` model into CAS
    let installed_b = engine
        .install_codec_artifact(&rnlm_path, Some(&model.sha256_hex))
        .unwrap();
    assert_eq!(installed_b.codec, "neural_ans");
    assert_eq!(installed_b.artifact_sha256, model.sha256_hex);

    let codecs = engine.list_installed_codecs();
    assert!(codecs.iter().any(|c| c.codec == "zstd_dict"));
    assert!(codecs.iter().any(|c| c.codec == "neural_ans"));

    let ov_b_after = engine.inspect_local_rpk(&rpk_b_path).unwrap();
    assert!(ov_b_after.external_codec_installed);

    // Open BOTH Base & EditionDelta books from Stage B NeuralAns `.rpk` & export standalone HTML5!
    let parsed_b1 = engine.open_book_from_rpk(&rpk_b_path, "0").unwrap();
    let parsed_b2 = engine.open_book_from_rpk(&rpk_b_path, "1").unwrap();
    let titles = [parsed_b1.title.as_str(), parsed_b2.title.as_str()];
    assert!(titles.contains(&ed1.metadata.title.as_str()));
    assert!(titles.contains(&ed2.metadata.title.as_str()));

    let html_from_neural = engine
        .export_book_from_rpk(&rpk_b_path, &ed2.edition_id, "html", None)
        .unwrap();
    let neural_html = fs::read_to_string(&html_from_neural.output_path).unwrap();
    assert!(neural_html.contains("Second Revised Edition"));
    assert!(neural_html.contains("rbook-math-block"));
}
