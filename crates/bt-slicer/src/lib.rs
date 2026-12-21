//! Phase 2 transport layer: Content-Addressed Store, zero-metadata `BEP 3`
//! surgical v1 piece-range slicer, and Cold-to-Hot BitTorrent v2 swarm promoter.

pub mod cas;
pub mod client;
pub mod harvester;
pub mod wire_slicer;

pub use cas::{CasError, CasStore, HotSwarmEntry, StoredFile};
pub use client::{ClientError, FetchOutcome, FetchRequest, FetchTier, HybridArchiveClient};
pub use harvester::{
    harvest_magnet_or_torrent, HarvestError, HarvestOptions, HarvestedTorrentReport,
    DEFAULT_MAX_ZIP_CD_BYTES,
};
pub use wire_slicer::{
    extract_and_verify_payload, slice_record_from_peers, WireSliceError, WireSliceOutcome,
};

#[cfg(test)]
mod integration_tests {
    use std::fs;
    use std::net::SocketAddr;
    use std::time::Duration;

    use container_index::bencode::OwnedBencode;
    use container_index::tar::build_test_tar;
    use container_index::zip::build_test_zip;
    use container_index::{index_torrent, IndexOptions, TorrentMeta};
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

    /// Live 3-Node End-to-End P2P Test over real `libtorrent-rasterbar` 2.0 sessions:
    /// - Node 1 (Cold Seeder): seeds a ~220 KiB legacy BitTorrent v1 archive (14 pieces).
    /// - Node 2 (Reader A): has ZERO `.torrent` file for Node 1. Uses zero-metadata `BEP 3`
    ///   wire slicing to pluck strictly the pieces for `quantum_textbook.pdf` (from `.tar`)
    ///   and `shannon_1948.pdf` (DEFLATE `.zip`), verifies hashes, stores in CAS, builds
    ///   standalone `BEP 52` BitTorrent v2 torrents, and starts seeding them in the Hot Tier!
    /// - Node 3 (Reader B): knows ONLY Node 2's Hot Tier BitTorrent v2 `.torrent` and port
    ///   (ZERO contact with Cold Seeder Node 1!) -> fetches directly from Node 2 via
    ///   BitTorrent v2 (`FetchTier::HotSwarmV2`), and subsequent call hits `FetchTier::LocalCache`!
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
        req_paper.cold_total_stream_len = None; // Exercises automatic SHA-1 final-piece boundary detection!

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
        // Deliberately NO cold_peers and NO cold_torrent_bytes: MUST succeed via Hot Tier v2 alone!
        let out_paper_n3 = node3.fetch_or_promote(&req_hot).unwrap();
        assert_eq!(out_paper_n3.tier, FetchTier::HotSwarmV2);
        assert_eq!(fs::read(&out_paper_n3.saved_path).unwrap(), target_paper);
        assert_eq!(out_paper_n3.file_sha256, out_paper_n2.file_sha256);
        assert_eq!(out_paper_n3.bt2_merkle_root, out_paper_n2.bt2_merkle_root);

        // Also test Hot Tier v2 download of the promoted book
        let mut req_book_hot = FetchRequest::from_record(book_rec.clone());
        req_book_hot.hot_v2_torrent = Some(promoted_book_v2);
        req_book_hot.hot_peers = vec![node2_addr];
        let out_book_n3 = node3.fetch_or_promote(&req_book_hot).unwrap();
        assert_eq!(out_book_n3.tier, FetchTier::HotSwarmV2);
        assert_eq!(fs::read(&out_book_n3.saved_path).unwrap(), target_book);

        // Second request on Node 3 hits LocalCache with 0 network bytes!
        let out_cached = node3.fetch_or_promote(&req_book_hot).unwrap();
        assert_eq!(out_cached.tier, FetchTier::LocalCache);
        assert_eq!(out_cached.raw_network_bytes_fetched, 0);
    }
}
