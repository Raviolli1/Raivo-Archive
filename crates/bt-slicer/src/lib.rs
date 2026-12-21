//! Phase 2 transport layer: Content-Addressed Store, zero-metadata `BEP 3`
//! surgical v1 piece-range slicer, and Cold-to-Hot BitTorrent v2 swarm promoter.

pub mod cas;
pub mod client;
pub mod harvester;
pub mod wire_slicer;

pub use cas::{CasError, CasStore, HotSwarmEntry, StoredFile};
pub use client::{
    ClientError, CodecHttpFetcher, FetchOutcome, FetchRequest, FetchTier, HybridArchiveClient,
    PinnedCodecHint,
};
pub use harvester::{
    harvest_magnet_or_torrent, HarvestError, HarvestOptions, HarvestedTorrentReport,
    DEFAULT_MAX_ZIP_CD_BYTES,
};
pub use wire_slicer::{
    extract_and_verify_payload, extract_and_verify_payload_with_codec_resolvers,
    extract_and_verify_payload_with_dict, extract_and_verify_payload_with_dict_resolver,
    fetch_rpk_dictionary_from_peers, slice_record_from_peers,
    slice_record_from_peers_with_codec_resolvers, slice_record_from_peers_with_dict,
    slice_record_from_peers_with_dict_resolver, WireSliceError, WireSliceOutcome,
};

#[cfg(test)]
mod integration_tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::net::SocketAddr;
    use std::time::Duration;

    use archive_schema::{CompressionFlag, ContainerType};
    use canonical_ir::{
        decode_rbook, encode_rbook, Block, BookMetadata, CanonicalBook, CanonicalChapter, Inline,
        ProvenanceRecord, StylePreset, TocEntry, RBOOK_SCHEMA_VERSION,
    };
    use container_index::bencode::OwnedBencode;
    use container_index::tar::build_test_tar;
    use container_index::zip::build_test_zip;
    use container_index::{index_torrent, IndexOptions, TorrentMeta};
    use corpus_pack::{build_rpk_file, RpkBuildOptions};
    use libtorrent_bridge::{loopback_session_config, LibtorrentSession};
    use sha1::{Digest as _, Sha1};
    use tempfile::tempdir;

    use super::*;

    /// Helper creating a realistic multi-piece legacy v1 torrent containing
    /// an uncompressed `.tar` (with a book) and a DEFLATE `.zip` (with a paper)
    /// padded with filler files so the target items represent <20% of the swarm.
    fn build_cold_archive_fixture(
        root: &std::path::Path,
    ) -> (
        Vec<u8>,
        TorrentMeta,
        Vec<archive_schema::ContainerOffsetRecord>,
        Vec<u8>,
        Vec<u8>,
    ) {
        let pack_dir = root.join("legacy_v1_archive");
        fs::create_dir_all(&pack_dir).unwrap();

        let filler1: Vec<u8> = (0..90_000).map(|i| ((i * 11 + 5) % 251) as u8).collect();
        let target_book: Vec<u8> =
            b"Principles of Quantum Mechanics - Born-digital vector textbook bytes. ".repeat(350);
        let filler2: Vec<u8> = (0..95_000).map(|i| ((i * 19 + 3) % 251) as u8).collect();
        let target_paper: Vec<u8> =
            b"A Mathematical Theory of Communication - Claude Shannon 1948. ".repeat(450);

        let tar_bytes = build_test_tar(&[
            ("filler_1.bin", &filler1),
            ("core/quantum_textbook.pdf", &target_book),
            ("filler_2.bin", &filler2),
        ]);
        let zip_bytes = build_test_zip(&[("scimag/shannon_1948.pdf", &target_paper, true)]);

        fs::write(pack_dir.join("books_vol01.tar"), &tar_bytes).unwrap();
        fs::write(pack_dir.join("scimag_vol01.zip"), &zip_bytes).unwrap();

        let piece_len = 16_384u32;
        let mut full_stream = Vec::new();
        full_stream.extend_from_slice(&tar_bytes);
        full_stream.extend_from_slice(&zip_bytes);

        let mut pieces = Vec::new();
        for chunk in full_stream.chunks(piece_len as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        let info = OwnedBencode::Dict(vec![
            (b"name".to_vec(), OwnedBencode::bytes("legacy_v1_archive")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
            (
                b"files".to_vec(),
                OwnedBencode::List(vec![
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(tar_bytes.len() as i64)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![OwnedBencode::bytes("books_vol01.tar")]),
                        ),
                    ]),
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(zip_bytes.len() as i64)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![OwnedBencode::bytes("scimag_vol01.zip")]),
                        ),
                    ]),
                ]),
            ),
        ]);

        let torrent_bytes = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
        let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
        let opts = IndexOptions {
            inspect_containers: true,
            hash_payloads: true,
            require_containers: true,
            infer_md5_from_filename: true,
        };
        let (records, _) = index_torrent(&meta, Some(root), &opts).unwrap();
        (torrent_bytes, meta, records, target_book, target_paper)
    }

    #[test]
    fn three_node_cold_wire_slice_to_hot_v2_promotion_and_peer_handoff() {
        let dir = tempdir().unwrap();
        let cold_data = dir.path().join("cold_seeder_data");
        fs::create_dir_all(&cold_data).unwrap();

        let (cold_torrent_bytes, meta, records, target_book, target_paper) =
            build_cold_archive_fixture(&cold_data);
        let total_cold_len = meta.total_v1_stream_length;
        assert!(meta.v1_pieces.len() >= 12);

        let book_rec = records
            .iter()
            .find(|r| r.inner_path.as_deref() == Some("core/quantum_textbook.pdf"))
            .unwrap()
            .clone();
        let paper_rec = records
            .iter()
            .find(|r| r.inner_path.as_deref() == Some("scimag/shannon_1948.pdf"))
            .unwrap()
            .clone();

        // --- Node 1: Live libtorrent-rasterbar Cold Seeder ---
        let cold_seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let cold_h = cold_seeder
            .add_torrent_bytes(&cold_torrent_bytes, &cold_data, true, false, false)
            .unwrap();
        cold_seeder
            .wait_for_seeding(cold_h, Duration::from_secs(10))
            .unwrap();
        let cold_addr: SocketAddr = format!("127.0.0.1:{}", cold_seeder.listen_port())
            .parse()
            .unwrap();

        // --- Node 2: Reader A slices from Cold Seeder with NO .torrent file & promotes to Hot v2 ---
        let node2 = HybridArchiveClient::new(
            dir.path().join("node2_cas"),
            &loopback_session_config(),
        )
        .unwrap();

        // 2a. Slice TAR book strictly from pieces [start_piece..=end_piece]
        let mut req_book = FetchRequest::from_record(book_rec.clone());
        req_book.cold_peers = vec![cold_addr];
        req_book.cold_total_stream_len = Some(total_cold_len);
        req_book.web_seeds = vec!["https://example.org/oa/quantum_textbook.pdf".into()];

        let out_book_n2 = node2.fetch_or_promote(&req_book).unwrap();
        assert_eq!(out_book_n2.tier, FetchTier::ColdSlicedAndPromoted);
        assert!(
            out_book_n2.raw_network_bytes_fetched < total_cold_len / 2,
            "expected surgical slice (<50% of torrent), fetched {} / {} bytes",
            out_book_n2.raw_network_bytes_fetched,
            total_cold_len
        );
        assert_eq!(fs::read(&out_book_n2.saved_path).unwrap(), target_book);
        let promoted_book_v2 = out_book_n2.promoted_v2_torrent.clone().unwrap();
        assert_eq!(out_book_n2.promoted_v2_infohash.as_deref().unwrap().len(), 64);

        // 2b. Slice DEFLATE ZIP paper (located near tail of torrent!) with unknown total length
        let mut req_paper = FetchRequest::from_record(paper_rec.clone());
        req_paper.cold_peers = vec![cold_addr];
        req_paper.cold_total_stream_len = None;

        let out_paper_n2 = node2.fetch_or_promote(&req_paper).unwrap();
        assert_eq!(out_paper_n2.tier, FetchTier::ColdSlicedAndPromoted);
        assert_eq!(fs::read(&out_paper_n2.saved_path).unwrap(), target_paper);
        let promoted_paper_v2 = out_paper_n2.promoted_v2_torrent.clone().unwrap();
        assert_eq!(node2.active_hot_swarm_count(), 2);

        // --- Node 3: Reader B fetches purely from Node 2's Hot Tier BitTorrent v2 swarm (NO Cold Seeder!) ---
        let node3 = HybridArchiveClient::new(
            dir.path().join("node3_cas"),
            &loopback_session_config(),
        )
        .unwrap();
        let node2_addr: SocketAddr = format!("127.0.0.1:{}", node2.listen_port())
            .parse()
            .unwrap();

        let mut req_hot = FetchRequest::from_record(paper_rec.clone());
        req_hot.hot_v2_torrent = Some(promoted_paper_v2);
        req_hot.hot_peers = vec![node2_addr];
        let out_paper_n3 = node3.fetch_or_promote(&req_hot).unwrap();
        assert_eq!(out_paper_n3.tier, FetchTier::HotSwarmV2);
        assert_eq!(fs::read(&out_paper_n3.saved_path).unwrap(), target_paper);
        assert_eq!(out_paper_n3.file_sha256, out_paper_n2.file_sha256);
        assert_eq!(out_paper_n3.bt2_merkle_root, out_paper_n2.bt2_merkle_root);

        let mut req_book_hot = FetchRequest::from_record(book_rec.clone());
        req_book_hot.hot_v2_torrent = Some(promoted_book_v2);
        req_book_hot.hot_peers = vec![node2_addr];
        let out_book_n3 = node3.fetch_or_promote(&req_book_hot).unwrap();
        assert_eq!(out_book_n3.tier, FetchTier::HotSwarmV2);
        assert_eq!(fs::read(&out_book_n3.saved_path).unwrap(), target_book);

        let out_cached = node3.fetch_or_promote(&req_book_hot).unwrap();
        assert_eq!(out_cached.tier, FetchTier::LocalCache);
        assert_eq!(out_cached.raw_network_bytes_fetched, 0);
    }

    fn make_rpk_test_book(
        cluster: &str,
        title: &str,
        author: &str,
        edition: &str,
        revise_ch: Option<usize>,
    ) -> CanonicalBook {
        let mut chapters = Vec::new();
        let mut toc = Vec::new();
        for ch in 1..=6 {
            let mut blocks = vec![Block::Heading {
                level: 1,
                id: Some(format!("c{ch}")),
                c: vec![Inline::Text {
                    v: format!("Chapter {ch}: {title}"),
                }],
            }];
            for p in 1..=14 {
                let text = if revise_ch == Some(ch) && p == 3 {
                    format!(
                        "[{edition} UPDATED] {title} by {author} ch {ch} para {p} demonstrates 1-piece surgical BEP 3 slicing of an intra-frame EditionDelta inside a RaivoPack (.rpk) swarm."
                    )
                } else {
                    format!(
                        "In {title} ({author}), chapter {ch} paragraph {p} discusses decentralized libraries, Merkle proofs, Zstd domain dictionaries, and seekable piece-aligned solid archives."
                    )
                };
                blocks.push(Block::Paragraph {
                    c: vec![Inline::Text { v: text }],
                    align: None,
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
        let mut b = CanonicalBook {
            schema_version: RBOOK_SCHEMA_VERSION,
            work_cluster_id: cluster.into(),
            edition_id: String::new(),
            metadata: BookMetadata {
                title: title.into(),
                authors: vec![author.into()],
                language: Some("en".into()),
                edition_label: Some(edition.into()),
                domain: Some("science".into()),
                is_stem: true,
                ..Default::default()
            },
            style_preset: StylePreset::Textbook,
            style_overrides: vec![],
            provenance: ProvenanceRecord {
                source_format: "epub".into(),
                source_byte_len: 120_000,
                overall_confidence: 100,
                ..Default::default()
            },
            assets: vec![],
            toc,
            chapters,
            footnotes: BTreeMap::new(),
            facsimile_fallbacks: vec![],
        };
        b.finalize_edition_id().unwrap();
        b
    }

    /// Live 3-Node `libtorrent-rasterbar` E2E test over a piece-aligned `.rpk` solid pack swarm:
    /// - Node 1 seeds a 16-book `.rpk` swarm (`ZstdDictV1` in Piece 0 + 4+ piece-aligned solid frames
    ///   including a multi-edition textbook family encoded as intra-frame `EditionDelta`).
    /// - Node 2 has ZERO `.torrent` file: fetches a 2nd-edition `EditionDelta` textbook by slicing
    ///   Piece 0 (cached once for the entire swarm!) + strictly 1 solid-frame piece, reconstructs the
    ///   exact `.rbk` bytes, promotes to Hot Tier v2, AND fetches a 2nd book from the same swarm in
    ///   **STRICTLY 1 PIECE** (zero Piece 0 re-fetch thanks to `CasStore` dictionary caching!).
    /// - Node 3 fetches the promoted `.rbk` purely from Node 2's Hot Tier v2 swarm!
    #[test]
    fn three_node_rpk_single_piece_wire_slice_reconstructs_base_and_delta_editions_over_live_p2p() {
        let dir = tempdir().unwrap();
        let seeder_dir = dir.path().join("rpk_seeder");
        fs::create_dir_all(&seeder_dir).unwrap();

        let ed1 = make_rpk_test_book("w:relativity", "General Relativity", "A. Einstein", "1st ed", None);
        let ed2 = make_rpk_test_book("w:relativity", "General Relativity", "A. Einstein", "2nd ed", Some(3));
        let target_novel = make_rpk_test_book("w:solaris", "Solaris Chronicles", "S. Lem", "1st ed", None);

        let mut books = vec![ed1.clone(), ed2.clone(), target_novel.clone()];
        for i in 0..13 {
            books.push(make_rpk_test_book(
                &format!("w:vol-{i:02}"),
                &format!("Monograph Volume {i:02}"),
                &format!("Scholar {:02}", i),
                "1st ed",
                None,
            ));
        }

        let piece_length = 32_768u32;
        let rpk_path = seeder_dir.join("rpk-stem-en-0001.rpk");
        let build_report = build_rpk_file(
            &rpk_path,
            books,
            &RpkBuildOptions {
                shard_name: "rpk-stem-en-0001".into(),
                piece_length,
                target_frame_pieces: 1,
                max_books_per_frame: 4,
                zstd_level: 6,
                use_zstd_dict: true,
                max_dict_bytes: 16_384,
                external_dict: None,
                external_neural: None,
                enable_edition_deltas: true,
            },
        )
        .unwrap();

        // Confirm one of `(ed1, ed2)` is the canonical base and the sibling is an intra-frame EditionDelta!
        let (delta_book, base_book) = {
            let m1 = build_report
                .index
                .books
                .iter()
                .find(|b| b.edition_id == ed1.edition_id)
                .expect("ed1 in .rpk index");
            let m2 = build_report
                .index
                .books
                .iter()
                .find(|b| b.edition_id == ed2.edition_id)
                .expect("ed2 in .rpk index");
            assert_eq!(
                m1.frame_index, m2.frame_index,
                "sibling editions must reside in the same piece-aligned solid frame"
            );
            assert!(
                m1.is_delta ^ m2.is_delta,
                "exactly one of (ed1, ed2) must be base and the other an intra-frame EditionDelta"
            );
            if m2.is_delta {
                (ed2.clone(), ed1.clone())
            } else {
                (ed1.clone(), ed2.clone())
            }
        };
        let _ = base_book;

        // Build v1 torrent over the `.rpk` file with exact matching `piece_length`
        let rpk_bytes = fs::read(&rpk_path).unwrap();
        let mut pieces = Vec::new();
        for chunk in rpk_bytes.chunks(piece_length as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let piece0_sha1: [u8; 20] = pieces[0..20].try_into().unwrap();
        let info = OwnedBencode::Dict(vec![
            (b"length".to_vec(), OwnedBencode::Int(rpk_bytes.len() as i64)),
            (b"name".to_vec(), OwnedBencode::bytes("rpk-stem-en-0001.rpk")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_length as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
        ]);
        let torrent_bytes = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
        let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
        assert!(meta.v1_pieces.len() >= 4);

        let (records, summary) = index_torrent(
            &meta,
            Some(&seeder_dir),
            &IndexOptions {
                inspect_containers: true,
                hash_payloads: false,
                require_containers: true,
                infer_md5_from_filename: false,
            },
        )
        .unwrap();
        assert_eq!(summary.rpk_records, 16);

        let delta_rec = records
            .iter()
            .find(|r| r.inner_path.as_deref() == Some(&format!("{}.rbk", delta_book.edition_id)))
            .unwrap()
            .clone();
        let novel_rec = records
            .iter()
            .find(|r| r.inner_path.as_deref() == Some(&format!("{}.rbk", target_novel.edition_id)))
            .unwrap()
            .clone();

        assert_eq!(delta_rec.container_type, ContainerType::RaivoPack);
        assert_eq!(delta_rec.compression_flag, CompressionFlag::ZstdDict);
        assert_eq!(delta_rec.intra_piece_offset, 0);
        assert_eq!(delta_rec.start_piece, delta_rec.end_piece);
        assert_eq!(novel_rec.start_piece, novel_rec.end_piece);

        // --- Node 1: Live libtorrent-rasterbar Seeder for the `.rpk` swarm ---
        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let sh = seeder
            .add_torrent_bytes(&torrent_bytes, &seeder_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(sh, Duration::from_secs(10)).unwrap();
        let seeder_addr: SocketAddr = format!("127.0.0.1:{}", seeder.listen_port())
            .parse()
            .unwrap();

        // --- Node 2: Reader A slices the EditionDelta book (auto-fetches Piece 0 dict once!) ---
        let node2 = HybridArchiveClient::new(
            dir.path().join("rpk_node2_cas"),
            &loopback_session_config(),
        )
        .unwrap();

        let mut req_delta = FetchRequest::from_record(delta_rec.clone());
        req_delta.cold_peers = vec![seeder_addr];
        req_delta.cold_total_stream_len = Some(meta.total_v1_stream_length);
        req_delta.rpk_piece0_sha1 = Some(piece0_sha1);

        let out_delta = node2.fetch_or_promote(&req_delta).unwrap();
        assert_eq!(out_delta.tier, FetchTier::ColdSlicedAndPromoted);
        let decoded_delta = decode_rbook(&fs::read(&out_delta.saved_path).unwrap()).unwrap();
        assert_eq!(
            decoded_delta, delta_book,
            "reconstructed EditionDelta must match target edition bit-exactly"
        );

        // --- Second request on Node 2 from the SAME `.rpk` swarm: hits cached dict -> STRICTLY 1 PIECE! ---
        let mut req_novel = FetchRequest::from_record(novel_rec.clone());
        req_novel.cold_peers = vec![seeder_addr];
        req_novel.cold_total_stream_len = Some(meta.total_v1_stream_length);
        // Deliberately NO rpk_dict and NO rpk_piece0_sha1: MUST reuse CasStore swarm dictionary!
        let out_novel = node2.fetch_or_promote(&req_novel).unwrap();
        assert_eq!(out_novel.tier, FetchTier::ColdSlicedAndPromoted);
        assert_eq!(
            out_novel.raw_network_bytes_fetched,
            piece_length as u64,
            "second book from .rpk swarm must fetch STRICTLY 1 single BitTorrent piece ({} bytes), got {}",
            piece_length,
            out_novel.raw_network_bytes_fetched
        );
        let decoded_novel = decode_rbook(&fs::read(&out_novel.saved_path).unwrap()).unwrap();
        assert_eq!(decoded_novel, target_novel);
        assert_eq!(
            fs::read(&out_novel.saved_path).unwrap(),
            encode_rbook(&target_novel).unwrap()
        );

        // --- Node 3: Reader B fetches promoted delta-reconstructed `.rbk` from Node 2 via Hot Tier v2! ---
        let node3 = HybridArchiveClient::new(
            dir.path().join("rpk_node3_cas"),
            &loopback_session_config(),
        )
        .unwrap();
        let node2_addr: SocketAddr = format!("127.0.0.1:{}", node2.listen_port())
            .parse()
            .unwrap();
        let mut req_delta_hot = FetchRequest::from_record(delta_rec);
        req_delta_hot.hot_v2_torrent = out_delta.promoted_v2_torrent;
        req_delta_hot.hot_peers = vec![node2_addr];
        let out_delta_n3 = node3.fetch_or_promote(&req_delta_hot).unwrap();
        assert_eq!(out_delta_n3.tier, FetchTier::HotSwarmV2);
        let decoded_delta_n3 = decode_rbook(&fs::read(&out_delta_n3.saved_path).unwrap()).unwrap();
        assert_eq!(decoded_delta_n3, delta_book);
    }
}
