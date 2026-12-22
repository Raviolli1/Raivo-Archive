//! End-to-end integration tests for `corpus-pack` (`.rpk` piece-aligned seekable solid packs,
//! locality sorting, intra-frame edition-delta coding, `ZstdDictV1`, `GlobalAssetPool`,
//! and `container-index` torrent indexing).

use std::collections::BTreeMap;
use std::fs;

use archive_schema::{CompressionFlag, ContainerType};
use canonical_ir::{
    decode_rbook, encode_rbook, AssetKind, AssetRef, Block, BookMetadata, CanonicalBook,
    CanonicalChapter, ExtractedAsset, Inline, MathSyntax, ProvenanceRecord, StylePreset, TocEntry,
    RBOOK_SCHEMA_VERSION,
};
use container_index::bencode::OwnedBencode;
use container_index::rpk::{RpfFrameHeader, RpkHeader, RPK_FLAG_EXTERNAL_CODEC_DICT, RPF_HEADER_LEN};
use container_index::{
    index_torrent, parse_rpk_dictionary_from_piece0, IndexOptions, TorrentMeta,
};
use corpus_pack::{
    build_rpk_bytes_with_policy, build_rpk_file, canonical_dict_codec_id,
    reconstruct_rbk_from_rpk_frame, train_domain_dictionary, train_immutable_domain_dictionary,
    CodecRegistry, ExternalCodecDict, ExternalNeuralCodec, GlobalAssetPool, NeuralAnsCodec,
    NeuralFallbackPolicy, RpkBuildOptions, RpkReader, ZstdDictCodec,
};
use sha1::{Digest as _, Sha1};
use tempfile::tempdir;

#[allow(clippy::too_many_arguments)]
fn synthetic_book(
    cluster: &str,
    title: &str,
    author: &str,
    lang: &str,
    domain: &str,
    edition: &str,
    chapters_n: usize,
    paras_per_ch: usize,
    tweak_ch: Option<usize>,
) -> CanonicalBook {
    let mut chapters = Vec::new();
    let mut toc = Vec::new();
    for ch in 1..=chapters_n {
        let mut blocks = vec![Block::Heading {
            level: 1,
            id: Some(format!("ch{ch}")),
            c: vec![Inline::Text {
                v: format!("Chapter {ch}: {title}"),
            }],
        }];
        for p in 1..=paras_per_ch {
            let txt = if tweak_ch == Some(ch) && p == 2 {
                format!(
                    "[{edition} REVISED] In {title} by {author}, chapter {ch} paragraph {p} introduces deterministic CBOR AST compression and piece-aligned BitTorrent v2 seekable solid frames."
                )
            } else {
                format!(
                    "In {title} by {author}, chapter {ch} paragraph {p} explores {domain} methodology, reproducible archival preservation, deduplicated vector plates, and resilient peer-to-peer libraries across consumer hardware."
                )
            };
            blocks.push(Block::Paragraph {
                c: vec![Inline::Text { v: txt }],
                align: None,
            });
        }
        if domain == "physics" && ch == 1 {
            blocks.push(Block::MathBlock {
                syntax: MathSyntax::Latex,
                source: "S = -k_B \\sum_i p_i \\ln p_i".into(),
                label: Some("1.1".into()),
            });
        }
        toc.push(TocEntry {
            title: format!("Chapter {ch}"),
            level: 1,
            chapter_index: (ch - 1) as u32,
            block_index: Some(0),
        });
        chapters.push(CanonicalChapter {
            id: format!("ch-{ch}"),
            title: format!("Chapter {ch}"),
            blocks,
        });
    }

    let mut book = CanonicalBook {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: cluster.into(),
        edition_id: String::new(),
        metadata: BookMetadata {
            title: title.into(),
            authors: vec![author.into()],
            language: Some(lang.into()),
            year: Some(if tweak_ch.is_some() { 2026 } else { 2022 }),
            edition_label: Some(edition.into()),
            domain: Some(domain.into()),
            is_stem: domain == "physics" || domain == "computer_science",
            ..Default::default()
        },
        style_preset: StylePreset::Textbook,
        style_overrides: vec![],
        provenance: ProvenanceRecord {
            source_format: "epub".into(),
            source_byte_len: (chapters_n * paras_per_ch * 420) as u64, // realistic EPUB HTML/CSS overhead
            overall_confidence: 100,
            ..Default::default()
        },
        assets: vec![],
        toc,
        chapters,
        footnotes: BTreeMap::new(),
        facsimile_fallbacks: vec![],
    };
    book.finalize_edition_id().unwrap();
    book
}

#[test]
fn rpk_pack_sorts_for_locality_codes_edition_deltas_aligns_pieces_and_indexes_in_torrent() {
    let dir = tempdir().unwrap();

    // Build a realistic 18-book corpus intentionally scrambled in input order:
    // - Multiple editions of the same physics textbook (1st, 2nd, 3rd ed)
    // - Multiple editions of a CS systems monograph (1st, 2nd ed)
    // - Same-author series & multi-language books
    let mut books = vec![
        synthetic_book("w:novel-fr", "Les Voyages", "Jules Verne", "fr", "literature", "1st", 5, 16, None),
        synthetic_book("w:phys-101", "Statistical Mechanics", "L. Boltzmann", "en", "physics", "3rd ed", 6, 18, Some(4)),
        synthetic_book("w:cs-sys", "Distributed Archives", "A. Tanenbaum", "en", "computer_science", "2nd ed", 6, 18, Some(2)),
        synthetic_book("w:phys-101", "Statistical Mechanics", "L. Boltzmann", "en", "physics", "1st ed", 6, 18, None),
        synthetic_book("w:phys-101", "Statistical Mechanics", "L. Boltzmann", "en", "physics", "2nd ed", 6, 18, Some(3)),
        synthetic_book("w:cs-sys", "Distributed Archives", "A. Tanenbaum", "en", "computer_science", "1st ed", 6, 18, None),
    ];
    for i in 0..12 {
        let lang = if i % 3 == 0 { "en" } else if i % 3 == 1 { "de" } else { "fr" };
        let dom = if i % 2 == 0 { "physics" } else { "literature" };
        books.push(synthetic_book(
            &format!("w:extra-{i}"),
            &format!("Volume {i} on Archival Compression"),
            &format!("Author {:02}", i % 4),
            lang,
            dom,
            "1st",
            5,
            15,
            None,
        ));
    }

    let original_by_id: BTreeMap<String, CanonicalBook> = books
        .iter()
        .map(|b| (b.edition_id.clone(), b.clone()))
        .collect();

    let piece_length = 32_768u32; // 32 KiB pieces for crisp multi-frame alignment verification
    let rpk_path = dir.path().join("core-stem-en-0001.rpk");
    let opts = RpkBuildOptions {
        shard_name: "core-stem-en-0001".into(),
        piece_length,
        target_frame_pieces: 1,
        max_books_per_frame: 6,
        zstd_level: 6,
        use_zstd_dict: true,
        max_dict_bytes: 16_384,
        external_dict: None,
        external_neural: None,
        enable_edition_deltas: true,
    };

    let report = build_rpk_file(&rpk_path, books, &opts).unwrap();
    let idx = &report.index;

    assert_eq!(idx.books.len(), 18);
    assert!(idx.frames.len() >= 2, "expected multiple piece-aligned solid frames");
    assert!(
        idx.stats.delta_book_count >= 3,
        "expected >= 3 sibling editions encoded as intra-frame EditionDeltas, got {}",
        idx.stats.delta_book_count
    );
    assert!(
        idx.dict_len > 0 && idx.dict_sha256.is_some(),
        "expected trained ZstdDictV1 dictionary in Piece 0"
    );

    // 1. Verify EVERY solid frame starts at an exact BitTorrent piece boundary (`file_offset % piece_length == 0`)
    for frame in &idx.frames {
        assert_eq!(
            frame.file_offset % (piece_length as u64),
            0,
            "frame {} offset {} not aligned to piece_length {}",
            frame.frame_index,
            frame.file_offset,
            piece_length
        );
        assert!(
            frame.wire_len <= piece_length as u64,
            "frame {} wire_len {} exceeded single piece_length {}",
            frame.frame_index,
            frame.wire_len,
            piece_length
        );
    }

    // 2. Verify locality ordering: languages are monotonically sorted (`de` <= `en` <= `fr`)
    //    and sibling editions of `w:phys-101` sit strictly adjacent!
    let langs: Vec<&str> = idx
        .books
        .iter()
        .map(|b| b.language.as_deref().unwrap_or("und"))
        .collect();
    let mut sorted_langs = langs.clone();
    sorted_langs.sort();
    assert_eq!(langs, sorted_langs, "books must be sorted by language first");

    let phys_positions: Vec<usize> = idx
        .books
        .iter()
        .enumerate()
        .filter(|(_, b)| b.work_cluster_id == "w:phys-101")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(phys_positions.len(), 3);
    assert_eq!(
        phys_positions[2] - phys_positions[0],
        2,
        "all 3 editions of w:phys-101 must sit strictly adjacent"
    );

    // 3. Verify strong compression ratio vs raw .rbk CBOR!
    assert!(
        idx.stats.total_solid_compressed_bytes * 5 < idx.stats.total_raw_rbk_bytes,
        "expected > 5x solid+dict+delta compression vs raw .rbk (raw={}, solid_compressed={})",
        idx.stats.total_raw_rbk_bytes,
        idx.stats.total_solid_compressed_bytes
    );

    // 4. Verify RpkReader random-access reads EVERY base AND delta book bit-identically!
    let mut reader = RpkReader::open(&rpk_path).unwrap();
    for (edition_id, expected_book) in &original_by_id {
        let loaded = reader.read_book_by_edition_id(edition_id).unwrap();
        assert_eq!(&loaded, expected_book);
    }

    // 5. Verify Piece 0 dictionary extraction + BitTorrent indexing via `container-index::index_torrent`!
    let rpk_bytes = fs::read(&rpk_path).unwrap();
    let parsed_dict = parse_rpk_dictionary_from_piece0(&rpk_bytes[..piece_length as usize])
        .unwrap()
        .expect("Piece 0 must contain valid ZstdDictV1");
    assert_eq!(parsed_dict.1, report.dictionary_bytes.unwrap());

    // Build a valid single-file BitTorrent v1 torrent over `core-stem-en-0001.rpk`
    let mut pieces_sha1 = Vec::new();
    for chunk in rpk_bytes.chunks(piece_length as usize) {
        pieces_sha1.extend_from_slice(&Sha1::digest(chunk));
    }
    let info = OwnedBencode::Dict(vec![
        (b"length".to_vec(), OwnedBencode::Int(rpk_bytes.len() as i64)),
        (
            b"name".to_vec(),
            OwnedBencode::bytes("core-stem-en-0001.rpk"),
        ),
        (
            b"piece length".to_vec(),
            OwnedBencode::Int(piece_length as i64),
        ),
        (b"pieces".to_vec(), OwnedBencode::Bytes(pieces_sha1)),
    ]);
    let torrent_bytes = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();

    let (records, summary) = index_torrent(
        &meta,
        Some(dir.path()),
        &IndexOptions {
            inspect_containers: true,
            hash_payloads: false,
            require_containers: true,
            infer_md5_from_filename: false,
        },
    )
    .unwrap();
    assert_eq!(summary.rpk_records, 18);
    assert_eq!(records.len(), 18);

    // Every single ContainerOffsetRecord must be RaivoPack, ZstdDict, intra_piece_offset == 0, AND 1 single piece!
    for rec in &records {
        assert_eq!(rec.container_type, ContainerType::RaivoPack);
        assert_eq!(rec.compression_flag, CompressionFlag::ZstdDict);
        assert_eq!(rec.intra_piece_offset, 0);
        assert_eq!(
            rec.start_piece, rec.end_piece,
            "every book must fit inside a SINGLE BitTorrent piece!"
        );

        // Simulate a 1-piece slice directly from the torrent buffer!
        let p_start = rec.start_piece as usize * piece_length as usize;
        let p_end = (p_start + piece_length as usize).min(rpk_bytes.len());
        let piece_slice = &rpk_bytes[p_start..p_end];
        let frame_wire = &piece_slice[..rec.byte_length as usize];

        let reconstructed_rbk =
            reconstruct_rbk_from_rpk_frame(frame_wire, rec.raw_compression_method, Some(&parsed_dict.1))
                .unwrap();
        let decoded = decode_rbook(&reconstructed_rbk).unwrap();
        let expected = &original_by_id[&decoded.edition_id];
        assert_eq!(&decoded, expected);
        assert_eq!(encode_rbook(expected).unwrap(), reconstructed_rbk);
    }
}

#[test]
fn global_asset_pool_deduplicates_identical_figures_and_verifies_sha256() {
    let dir = tempdir().unwrap();
    let mut pool = GlobalAssetPool::open(dir.path().join("tier2_pool")).unwrap();

    let img_bytes = b"\x89PNG\r\n\x1a\nFAKE_FIGURE_PAYLOAD_1234567890".to_vec();
    let asset = ExtractedAsset {
        meta: AssetRef {
            sha256: String::new(),
            kind: AssetKind::FigureImage,
            mime_type: "image/png".into(),
            byte_len: img_bytes.len() as u64,
            width: Some(640),
            height: Some(480),
            original_name: Some("fig1.png".into()),
            font_family_token: None,
        },
        bytes: img_bytes.clone(),
    };

    assert!(pool.put_asset(&asset).unwrap(), "first insert stores blob");
    assert!(!pool.put_asset(&asset).unwrap(), "second insert deduplicates");
    assert!(!pool.put_asset(&asset).unwrap(), "third insert deduplicates");
    pool.flush().unwrap();

    assert_eq!(pool.stats().unique_assets, 1);
    assert_eq!(pool.stats().duplicate_hits, 2);
    assert_eq!(pool.stats().dedup_bytes_saved, (img_bytes.len() * 2) as u64);

    // Reload from disk and verify SHA-256 read
    let reopened = GlobalAssetPool::open(dir.path().join("tier2_pool")).unwrap();
    let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&img_bytes));
    let blob = reopened.get_asset(&sha).unwrap().expect("asset must exist");
    assert_eq!(blob.mime_type, "image/png");
    assert_eq!(blob.bytes, img_bytes);
}

#[test]
fn stage_a_external_pinned_zstd_dict_zero_duplication_and_registry_decode() {
    let dir = tempdir().unwrap();

    // 1. Train an immutable Stage A English prose dictionary (`raivo-dict-en-prose-v1`)
    let mut books = Vec::new();
    for i in 0..12 {
        books.push(synthetic_book(
            &format!("w:novel-{i}"),
            &format!("Chronicles of Archival Prose Volume {i}"),
            &format!("Novelist {:02}", i % 3),
            "en",
            "prose",
            "1st ed",
            6,
            18,
            None,
        ));
    }
    let raw_rbks: Vec<Vec<u8>> = books.iter().map(|b| encode_rbook(b).unwrap()).collect();
    let slices: Vec<&[u8]> = raw_rbks.iter().map(Vec::as_slice).collect();
    let trained = train_immutable_domain_dictionary(&slices, 64 * 1024)
        .expect("immutable Stage A dictionary should train over 12 prose books");
    let codec_id = canonical_dict_codec_id("en", "prose", 1);
    assert_eq!(codec_id, "raivo-dict-en-prose-v1");

    let mut registry = CodecRegistry::new();
    let codec = ZstdDictCodec::from_verified_bytes(
        &codec_id,
        "en",
        "prose",
        &trained.sha256_hex,
        trained.bytes.clone(),
        6,
    )
    .unwrap();
    registry.register_zstd_dict(codec);
    assert_eq!(
        registry
            .find_for_bucket("en", "prose")
            .unwrap()
            .codec_id,
        "raivo-dict-en-prose-v1"
    );

    // 2. Pack a .rpk shard referencing the external pinned dictionary (dict_len == 0!)
    let original_by_id: BTreeMap<String, CanonicalBook> = books
        .iter()
        .map(|b| (b.edition_id.clone(), b.clone()))
        .collect();
    let rpk_path = dir.path().join("en-prose-pinned-0001.rpk");
    let opts = RpkBuildOptions {
        shard_name: "en-prose-pinned-0001".into(),
        piece_length: 32_768,
        target_frame_pieces: 1,
        max_books_per_frame: 6,
        zstd_level: 6,
        use_zstd_dict: true,
        max_dict_bytes: 16_384,
        external_dict: Some(ExternalCodecDict {
            codec_id: codec_id.clone(),
            dict_bytes: trained.bytes.clone(),
        }),
        external_neural: None,
        enable_edition_deltas: true,
    };

    let report = build_rpk_file(&rpk_path, books, &opts).unwrap();
    assert!(
        report.dictionary_bytes.is_none(),
        "external pinned dict must NOT be embedded inline in Piece 0"
    );
    assert_eq!(report.index.dict_len, 0);
    assert_eq!(report.index.dict_offset, 0);
    assert_eq!(report.index.stats.dict_bytes, 0);
    assert_eq!(report.index.codec_id.as_deref(), Some("raivo-dict-en-prose-v1"));
    assert_eq!(
        report.index.dict_sha256.as_deref(),
        Some(trained.sha256_hex.as_str())
    );

    let rpk_bytes = fs::read(&rpk_path).unwrap();
    let hdr = RpkHeader::decode(&rpk_bytes).unwrap();
    assert_eq!(hdr.dict_len, 0);
    assert_eq!(hdr.flags, RPK_FLAG_EXTERNAL_CODEC_DICT);
    assert_eq!(hdr.dict_sha256, trained.sha256);
    assert!(
        parse_rpk_dictionary_from_piece0(&rpk_bytes[..32_768])
            .unwrap()
            .is_none(),
        "Piece 0 must carry zero duplicated dictionary payload"
    );

    // 3. Opening without dictionary fails safely; tampered dict is rejected; registry decodes bit-identically!
    let mut reader_no_dict = RpkReader::open(&rpk_path).unwrap();
    assert!(reader_no_dict.read_book_by_index(0).is_err());

    let mut bad_dict = trained.bytes.clone();
    bad_dict[0] ^= 0xff;
    assert!(
        RpkReader::open_with_dict(&rpk_path, Some(bad_dict)).is_err(),
        "tampered external dictionary must fail SHA-256 check"
    );

    let mut reader = RpkReader::open_with_registry(&rpk_path, &registry).unwrap();
    for (edition_id, expected) in &original_by_id {
        let got = reader.read_book_by_edition_id(edition_id).unwrap();
        assert_eq!(&got, expected);
    }
}

#[test]
fn stage_b_neural_ans_rpk_packs_with_metadata_conditioning_and_registry_decode() {
    use std::sync::Arc;
    use container_index::rpk::RPK_FLAG_EXTERNAL_NEURAL_MODEL;
    use corpus_pack::{ExternalNeuralCodec, NeuralAnsCodec};
    use neural_codec::{canonical_neural_codec_id, train_rnlm_from_corpus, TrainRnlmOptions};

    let dir = tempdir().unwrap();
    let books = vec![
        synthetic_book("w:astro", "Celestial Mechanics", "P. Laplace", "en", "physics", "1st ed", 3, 10, None),
        synthetic_book("w:astro", "Celestial Mechanics", "P. Laplace", "en", "physics", "2nd ed", 3, 10, Some(2)),
        synthetic_book("w:thermo", "Statistical Thermodynamics", "L. Boltzmann", "en", "physics", "1st ed", 3, 10, None),
        synthetic_book("w:opt", "Optics Monograph", "C. Huygens", "en", "physics", "1st ed", 3, 10, None),
    ];

    let raw_rbks: Vec<Vec<u8>> = books.iter().map(|b| encode_rbook(b).unwrap()).collect();
    let slices: Vec<&[u8]> = raw_rbks.iter().map(Vec::as_slice).collect();
    let (model, _model_bytes) = train_rnlm_from_corpus(
        &slices,
        &TrainRnlmOptions {
            d_model: 16,
            d_ffn: 32,
            n_layers: 1,
            adaptive_mix_q10: 1_024,
            adaptive_ctx_order: 6,
            max_train_bytes: 32_768,
            epochs: 1,
            seed: 7,
        },
    )
    .unwrap();
    let model = Arc::new(model);
    let codec_id = canonical_neural_codec_id("en", "physics", 1);
    assert_eq!(codec_id, "raivo-rwkv-int8-en-physics-v1");

    let mut registry = CodecRegistry::new();
    registry.register_neural_ans(NeuralAnsCodec::from_model(
        &codec_id,
        "en",
        "physics",
        Arc::clone(&model),
        8 * 1024,
    ));

    let original_by_id: BTreeMap<String, CanonicalBook> = books
        .iter()
        .map(|b| (b.edition_id.clone(), b.clone()))
        .collect();

    let rpk_path = dir.path().join("en-physics-neural-0001.rpk");
    let opts = RpkBuildOptions {
        shard_name: "en-physics-neural-0001".into(),
        piece_length: 32_768,
        target_frame_pieces: 1,
        max_books_per_frame: 4,
        zstd_level: 6,
        use_zstd_dict: false,
        max_dict_bytes: 0,
        external_dict: None,
        external_neural: Some(ExternalNeuralCodec {
            codec_id: codec_id.clone(),
            model: Arc::clone(&model),
            chunk_size: 8 * 1024,
        }),
        enable_edition_deltas: true,
    };

    let report = build_rpk_file(&rpk_path, books, &opts).unwrap();
    assert!(report.dictionary_bytes.is_none());
    assert_eq!(report.index.dict_len, 0);
    assert_eq!(report.index.codec_id.as_deref(), Some("raivo-rwkv-int8-en-physics-v1"));
    assert_eq!(report.index.dict_sha256.as_deref(), Some(model.sha256_hex.as_str()));
    assert!(report.index.stats.delta_book_count >= 1);
    assert!(report
        .index
        .frames
        .iter()
        .all(|f| f.compression_flag == CompressionFlag::NeuralAns.as_u8()));

    let rpk_bytes = fs::read(&rpk_path).unwrap();
    let hdr = RpkHeader::decode(&rpk_bytes).unwrap();
    assert_eq!(hdr.dict_len, 0);
    assert_eq!(hdr.flags, RPK_FLAG_EXTERNAL_NEURAL_MODEL);
    assert_eq!(hdr.dict_sha256, model.sha256);

    // Without installed model -> CodecNotInstalled; with registry -> bit-exact lossless round-trip!
    assert!(RpkReader::open_with_registry(&rpk_path, &CodecRegistry::new()).is_err());

    let mut reader = RpkReader::open_with_registry(&rpk_path, &registry).unwrap();
    for (edition_id, expected) in &original_by_id {
        let got = reader.read_book_by_edition_id(edition_id).unwrap();
        assert_eq!(&got, expected);
    }
}

#[test]
fn rpk_same_bucket_backfill_cuts_padding_and_keeps_one_piece_slicing() {
    let dir = tempdir().unwrap();

    // Deterministic xorshift64 word-pool generator producing realistic incompressible prose
    // alternating medium (~16-20 KiB compressed) and small (~4-9 KiB compressed) books in one bucket.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next_u64 = || -> u64 {
        let mut x = state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        state = x;
        x
    };
    let vocab: Vec<String> = (0..2_048)
        .map(|i| format!("w{i}_{}", (i * 2_654_435_761usize) % 997))
        .collect();

    let mut books = Vec::new();
    for i in 0..24 {
        let word_target = match i % 4 {
            0 => 2_200, // medium (~16-20 KiB compressed)
            1 => 2_000, // medium
            2 => 650,   // small (~5-7 KiB compressed)
            _ => 850,   // small (~6-8 KiB compressed)
        };
        let mut words_written = 0usize;
        let mut blocks = Vec::new();
        while words_written < word_target {
            let para_len = 50usize;
            let mut para = String::with_capacity(para_len * 8);
            for w in 0..para_len {
                if w > 0 {
                    para.push(' ');
                }
                let pick = (next_u64() as usize) % vocab.len();
                para.push_str(&vocab[pick]);
            }
            blocks.push(Block::Paragraph {
                c: vec![Inline::Text { v: para }],
                align: None,
            });
            words_written += para_len;
        }
        let mut book = CanonicalBook {
            schema_version: RBOOK_SCHEMA_VERSION,
            work_cluster_id: format!("w:mix-{i}"),
            edition_id: String::new(),
            metadata: BookMetadata {
                title: format!("Mixed Volume {i}"),
                authors: vec![format!("Author {i:02}")],
                language: Some("en".into()),
                year: Some(2020 + (i as i64 % 5)),
                domain: Some("prose".into()),
                ..Default::default()
            },
            style_preset: StylePreset::TradeNovel,
            style_overrides: vec![],
            provenance: ProvenanceRecord {
                source_format: "epub".into(),
                source_byte_len: (word_target * 12) as u64,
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
        books.push(book);
    }
    let original_by_id: BTreeMap<String, CanonicalBook> = books
        .iter()
        .map(|b| (b.edition_id.clone(), b.clone()))
        .collect();

    let piece_length = 32_768u32;
    let rpk_path = dir.path().join("en-prose-backfill.rpk");
    let opts = RpkBuildOptions {
        shard_name: "en-prose-backfill".into(),
        piece_length,
        target_frame_pieces: 1,
        max_books_per_frame: 16,
        zstd_level: 6,
        use_zstd_dict: false,
        max_dict_bytes: 0,
        external_dict: None,
        external_neural: None,
        enable_edition_deltas: true,
    };

    let report = build_rpk_file(&rpk_path, books, &opts).unwrap();
    let idx = &report.index;
    let rpk_bytes = fs::read(&rpk_path).unwrap();

    assert_eq!(idx.books.len(), 24);
    assert!(
        idx.frames.len() >= 4,
        "expected >= 4 frames to exercise backfill, got {}",
        idx.frames.len()
    );
    assert_eq!(idx.stats.final_rpk_bytes, rpk_bytes.len() as u64);

    // Confirm scan_rpk derives exact final_rpk_bytes when stored as 0 in footer JSON
    let mut reader = RpkReader::open(&rpk_path).unwrap();
    assert_eq!(reader.index().stats.final_rpk_bytes, rpk_bytes.len() as u64);

    // Every frame aligned to piece boundary and fits in a single piece
    for frame in &idx.frames {
        assert_eq!(frame.file_offset % (piece_length as u64), 0);
        assert!(frame.wire_len <= piece_length as u64);
    }

    // Measure inter-frame alignment padding across all non-final frames
    let non_final = &idx.frames[..idx.frames.len() - 1];
    let inter_pad: u64 = non_final
        .iter()
        .map(|f| (piece_length as u64).saturating_sub(f.wire_len))
        .sum();
    let non_final_cap = (non_final.len() as u64) * (piece_length as u64);
    let pad_pct = (inter_pad as f64 * 100.0) / non_final_cap.max(1) as f64;
    assert!(
        pad_pct < 15.0,
        "expected inter-frame alignment padding < 15%, got {pad_pct:.2}% (inter_pad={inter_pad}, cap={non_final_cap}, frames={})",
        idx.frames.len()
    );

    // Every single book decodes bit-identically
    for (ed, expected) in &original_by_id {
        let got = reader.read_book_by_edition_id(ed).unwrap();
        assert_eq!(&got, expected);
    }
}

#[test]
fn global_asset_pool_uses_two_level_sharding_sqlite_direct_reads_and_legacy_migration() {
    let dir = tempdir().unwrap();
    let pool_dir = dir.path().join("tier2_sqlite");
    let png = b"\x89PNG\r\n\x1a\nTWO_LEVEL_SHARD_PAYLOAD_0123456789".to_vec();
    let png_sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&png));
    let ab = &png_sha[0..2];
    let cd = &png_sha[2..4];

    // 1. Write via SQLite-backed GlobalAssetPool -> 2-level path, no asset_index.json
    {
        let mut pool = GlobalAssetPool::open(&pool_dir).unwrap();
        let asset = ExtractedAsset {
            meta: AssetRef {
                sha256: png_sha.clone(),
                kind: AssetKind::FigureImage,
                mime_type: "image/png".into(),
                byte_len: png.len() as u64,
                width: Some(10),
                height: Some(10),
                original_name: Some("p.png".into()),
                font_family_token: None,
            },
            bytes: png.clone(),
        };
        assert_eq!(pool.put_all(&[asset]).unwrap(), 1);
        pool.flush().unwrap();
    }
    assert!(pool_dir.join("asset_index.sqlite").is_file());
    assert!(!pool_dir.join("asset_index.json").exists());
    assert!(pool_dir
        .join(format!("assets/{ab}/{cd}/{png_sha}.png"))
        .is_file());

    // 2. Direct zero-index read works even after deleting asset_index.sqlite
    fs::remove_file(pool_dir.join("asset_index.sqlite")).unwrap();
    assert!(GlobalAssetPool::has_pool(&pool_dir));
    let direct = GlobalAssetPool::read_asset_direct(&pool_dir, &png_sha, Some("image/png"))
        .unwrap()
        .expect("direct read must find 2-level blob without SQLite index");
    assert_eq!(direct.mime_type, "image/png");
    assert_eq!(direct.bytes, png);

    // 3. Legacy 1-level shard + asset_index.json auto-migrates into SQLite on open
    let legacy_dir = dir.path().join("legacy_pool");
    let legacy_bytes = b"\xff\xd8\xff\xe0LEGACY_JPEG_PAYLOAD".to_vec();
    let legacy_sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&legacy_bytes));
    let lab = &legacy_sha[0..2];
    let legacy_rel = format!("assets/{lab}/{legacy_sha}.jpg");
    fs::create_dir_all(legacy_dir.join(format!("assets/{lab}"))).unwrap();
    fs::write(legacy_dir.join(&legacy_rel), &legacy_bytes).unwrap();
    let legacy_json = serde_json::json!({
        "schema_version": 1,
        "stats": {
            "unique_assets": 1,
            "duplicate_hits": 4,
            "unique_bytes": legacy_bytes.len(),
            "dedup_bytes_saved": legacy_bytes.len() * 4
        },
        "entries": {
            legacy_sha.clone(): {
                "meta": {
                    "sha256": legacy_sha.clone(),
                    "kind": "cover_image",
                    "mime_type": "image/jpeg",
                    "byte_len": legacy_bytes.len(),
                },
                "rel_path": legacy_rel,
                "ref_count": 5
            }
        }
    });
    fs::write(
        legacy_dir.join("asset_index.json"),
        serde_json::to_vec(&legacy_json).unwrap(),
    )
    .unwrap();

    // Direct read hits legacy 1-level fallback too
    let direct_legacy = GlobalAssetPool::read_asset_direct(&legacy_dir, &legacy_sha, None)
        .unwrap()
        .expect("direct read must fall back to legacy 1-level layout");
    assert_eq!(direct_legacy.mime_type, "image/jpeg");
    assert_eq!(direct_legacy.bytes, legacy_bytes);

    // Opening migrates legacy asset_index.json into SQLite
    let migrated = GlobalAssetPool::open(&legacy_dir).unwrap();
    assert_eq!(migrated.stats().unique_assets, 1);
    assert_eq!(migrated.stats().duplicate_hits, 4);
    let loaded = migrated.get_asset(&legacy_sha).unwrap().unwrap();
    assert_eq!(loaded.bytes, legacy_bytes);
}

#[test]
fn stage_b_rnlm2_per_book_prompts_and_per_frame_zstd_fallback_roundtrip() {
    use std::sync::Arc;

    // Fast synthetic RNLM2 model (zero-float RWKV-7 x070, 1 layer, 16-dim, adaptive_mix=0).
    let rwkv7 = neural_codec::Rwkv7Model::synthetic_for_test_sized(
        neural_codec::Rwkv7QuantMode::Q8,
        1,
        16,
        1,
        32,
        0,
        99,
    )
    .unwrap();
    let model_bytes = rwkv7.encode_bytes().unwrap();
    let model = Arc::new(neural_codec::RnlmModel::from_bytes(&model_bytes).unwrap());
    assert_eq!(model.version(), 2);

    let mut book_a = synthetic_book(
        "cluster-obs",
        "The Northern Observatory",
        "Alice Vance",
        "en",
        "prose",
        "1st",
        1,
        4,
        None,
    );
    book_a.metadata.year = Some(1962);
    book_a.finalize_edition_id().unwrap();

    let mut book_a2 = synthetic_book(
        "cluster-obs",
        "The Northern Observatory",
        "Alice Vance",
        "en",
        "prose",
        "2nd",
        1,
        4,
        Some(1),
    );
    book_a2.metadata.year = Some(1968);
    book_a2.finalize_edition_id().unwrap();

    let mut book_b = synthetic_book(
        "cluster-sea",
        "Cartography of the Quiet Sea",
        "Bruno Kepler",
        "en",
        "prose",
        "1st",
        1,
        4,
        None,
    );
    book_b.metadata.year = Some(1984);
    book_b.finalize_edition_id().unwrap();

    // Structured numeric table where Zstd easily beats untrained synthetic RWKV-7.
    let mut table_blocks = Vec::new();
    for row in 0..16 {
        table_blocks.push(Block::Paragraph {
            align: None,
            c: vec![Inline::Text {
                v: format!(
                    "ROW {row:04} | 100.00 | 200.50 | 300.75 | 400.25 | 500.00 | 600.125 | 700.875"
                ),
            }],
        });
    }
    let mut book_c = CanonicalBook {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: "cluster-tbl".into(),
        edition_id: String::new(),
        metadata: BookMetadata {
            title: "Dense Numeric Table".into(),
            authors: vec!["Clara Turing".into()],
            language: Some("en".into()),
            year: Some(2021),
            domain: Some("prose".into()),
            ..Default::default()
        },
        style_preset: StylePreset::TradeNovel,
        style_overrides: vec![],
        provenance: ProvenanceRecord {
            source_format: "epub".into(),
            source_byte_len: 8_192,
            overall_confidence: 100,
            ..Default::default()
        },
        assets: vec![],
        toc: vec![],
        chapters: vec![CanonicalChapter {
            id: "ch1".into(),
            title: "Tables".into(),
            blocks: table_blocks,
        }],
        footnotes: BTreeMap::new(),
        facsimile_fallbacks: vec![],
    };
    book_c.finalize_edition_id().unwrap();

    let books = vec![
        book_a.clone(),
        book_a2.clone(),
        book_b.clone(),
        book_c.clone(),
    ];
    let original_by_id: BTreeMap<String, CanonicalBook> = books
        .iter()
        .map(|b| (b.edition_id.clone(), b.clone()))
        .collect();
    let sample_rbks: Vec<Vec<u8>> = books.iter().map(|b| encode_rbook(b).unwrap()).collect();

    let neural_codec = ExternalNeuralCodec {
        codec_id: "raivo-rwkv7-q8-en-prose-v1".into(),
        model: Arc::clone(&model),
        chunk_size: 4 * 1024,
    };

    // 1. Sub-case 1: NeuralFallbackPolicy::Never forces RNS2 per-book prompts
    let opts_never = RpkBuildOptions {
        shard_name: "rnlm2-never".into(),
        piece_length: 524_288,
        target_frame_pieces: 1,
        max_books_per_frame: 16,
        zstd_level: 6,
        use_zstd_dict: false,
        max_dict_bytes: 0,
        external_dict: None,
        external_neural: Some(neural_codec.clone()),
        enable_edition_deltas: true,
    };
    let (rpk_never, report_never) =
        build_rpk_bytes_with_policy(books.clone(), &opts_never, NeuralFallbackPolicy::Never)
            .unwrap();
    assert!(report_never.index.stats.neural_frame_count >= 1);
    assert_eq!(report_never.index.stats.neural_fallback_frame_count, 0);
    assert!(report_never.index.stats.delta_book_count >= 1);

    let f0 = &report_never.index.frames[0];
    let f0_wire = &rpk_never[f0.file_offset as usize..(f0.file_offset + f0.wire_len) as usize];
    let f0_hdr = RpfFrameHeader::decode(f0_wire).unwrap();
    assert_eq!(f0_hdr.compression_flag, CompressionFlag::NeuralAns);
    let rns2_payload = &f0_wire[RPF_HEADER_LEN..];
    assert_eq!(&rns2_payload[..4], b"RNS2");
    let rns2_hdr = neural_codec::inspect_rns2_header(rns2_payload).unwrap();
    assert_ne!(
        rns2_hdr.flags & neural_codec::RNS2_FLAG_PER_CHUNK_PROMPTS,
        0,
        "multi-book RNLM2 solid frame must emit RNS2_FLAG_PER_CHUNK_PROMPTS"
    );
    assert_eq!(
        rns2_hdr.chunks[0].inline_prompt.as_deref(),
        Some(&[][..]),
        "chunk 0 (RPF1 binary directory header) must carry empty prompt"
    );
    let prompts: std::collections::BTreeSet<String> = rns2_hdr.chunks[1..]
        .iter()
        .filter_map(|c| c.inline_prompt.as_deref())
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    assert!(
        prompts.len() >= 3,
        "expected >= 3 distinct per-book prompts, got {prompts:?}"
    );
    assert!(prompts.iter().any(|p| p.contains("Alice Vance")));
    assert!(prompts.iter().any(|p| p.contains("Bruno Kepler")));
    assert!(prompts.iter().any(|p| p.contains("Clara Turing")));

    let mut reader_never = RpkReader::from_bytes_with_neural_model(rpk_never, Arc::clone(&model))
        .unwrap();
    for (ed, expected) in &original_by_id {
        let got = reader_never.read_book_by_edition_id(ed).unwrap();
        assert_eq!(&got, expected);
    }

    // 2a. Sub-case 2: NeuralFallbackPolicy::Auto falls back to ZipZstd when untrained RNLM2 loses
    let opts_auto = RpkBuildOptions {
        shard_name: "rnlm2-auto-zipzstd".into(),
        piece_length: 524_288,
        target_frame_pieces: 1,
        max_books_per_frame: 16,
        zstd_level: 6,
        use_zstd_dict: false,
        max_dict_bytes: 0,
        external_dict: None,
        external_neural: Some(neural_codec.clone()),
        enable_edition_deltas: true,
    };
    let (rpk_auto, report_auto) =
        build_rpk_bytes_with_policy(books.clone(), &opts_auto, NeuralFallbackPolicy::Auto)
            .unwrap();
    assert!(
        report_auto.index.stats.neural_fallback_frame_count >= 1,
        "expected untrained synthetic RNLM2 to fall back to Zstd"
    );
    assert!(report_auto
        .index
        .frames
        .iter()
        .any(|f| f.compression_flag == CompressionFlag::ZipZstd.as_u8()));

    // Check RpfFrameHeader flags match RpkFrameMeta flags
    for frame in &report_auto.index.frames {
        let f_wire =
            &rpk_auto[frame.file_offset as usize..(frame.file_offset + frame.wire_len) as usize];
        let hdr = RpfFrameHeader::decode(f_wire).unwrap();
        assert_eq!(hdr.compression_flag.as_u8(), frame.compression_flag);
    }

    // 100%-fallback ZipZstd .rpk opens with an EMPTY CodecRegistry (no neural model needed!)
    let empty_registry = CodecRegistry::new();
    let mut reader_auto = RpkReader::from_bytes_with_registry(rpk_auto, &empty_registry).unwrap();
    for (ed, expected) in &original_by_id {
        let got = reader_auto.read_book_by_edition_id(ed).unwrap();
        assert_eq!(&got, expected);
    }

    // 2b. Sub-case 3: NeuralFallbackPolicy::Auto WITH optional external ZstdDict fallback candidate
    let dict_slices: Vec<&[u8]> = sample_rbks.iter().map(Vec::as_slice).collect();
    let trained_dict = train_domain_dictionary(&dict_slices, 16 * 1024);
    let ext_dict = trained_dict.as_ref().map(|d| ExternalCodecDict {
        codec_id: "raivo-dict-en-prose-v1".into(),
        dict_bytes: d.bytes.clone(),
    });
    let opts_both = RpkBuildOptions {
        shard_name: "rnlm2-auto-zdict".into(),
        piece_length: 524_288,
        target_frame_pieces: 1,
        max_books_per_frame: 16,
        zstd_level: 6,
        use_zstd_dict: false,
        max_dict_bytes: 0,
        external_dict: ext_dict.clone(),
        external_neural: Some(neural_codec),
        enable_edition_deltas: true,
    };
    let (rpk_both, report_both) =
        build_rpk_bytes_with_policy(books, &opts_both, NeuralFallbackPolicy::Auto).unwrap();
    assert!(report_both.index.stats.neural_fallback_frame_count >= 1);
    assert_eq!(
        report_both.index.dict_len, 0,
        "Piece 0 must remain empty when external codecs are pinned"
    );

    let mut full_registry = CodecRegistry::new();
    full_registry.register_neural_ans(NeuralAnsCodec::from_model(
        "raivo-rwkv7-q8-en-prose-v1",
        "en",
        "prose",
        Arc::clone(&model),
        4 * 1024,
    ));
    if let Some(d) = ext_dict {
        full_registry.register_zstd_dict(
            ZstdDictCodec::from_bytes(&d.codec_id, "en", "prose", d.dict_bytes, 6).unwrap(),
        );
    }
    let mut reader_both = RpkReader::from_bytes_with_registry(rpk_both, &full_registry).unwrap();
    for (ed, expected) in &original_by_id {
        let got = reader_both.read_book_by_edition_id(ed).unwrap();
        assert_eq!(&got, expected);
    }
}
