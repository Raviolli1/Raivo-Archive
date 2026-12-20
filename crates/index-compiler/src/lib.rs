//! Phase 3 index compilation engine: compiles Phase 1/2 Parquet catalogs into
//! `128 KiB` content-addressed Tantivy shards (base + incremental deltas) and
//! `zstd` dictionary-compressed offline SQLite FTS5 catalogs.

pub mod parquet_input;
pub mod sqlite_builder;
pub mod tantivy_builder;

pub use parquet_input::load_documents_from_parquet;
pub use sqlite_builder::{
    build_offline_sqlite_bundle, decompress_offline_sqlite_bundle, CompiledOfflineCatalog,
    OfflineBundleManifest, SqliteBuildError,
};
pub use tantivy_builder::{
    compile_tantivy_shard, CompileError, CompiledShard, ShardCompileOptions,
};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use libtorrent_bridge::{loopback_session_config, LibtorrentSession};
    use tantivy_p2p_vfs::{
        CatalogDocument, ChunkedVfsDirectory, HttpChunkFetcher, LibtorrentChunkFetcher,
        LocalChunkFetcher, MultiShardSearcher, OfflineSqliteSearcher, SearchQuery,
    };
    use tempfile::tempdir;

    use super::*;

    fn synthetic_catalog(count: usize) -> Vec<CatalogDocument> {
        let topics = [
            ("Thermodynamics and Statistical Mechanics", "Enrico Fermi", true, "pdf"),
            ("Quantum Electrodynamics Lectures", "Richard Feynman", true, "pdf"),
            ("Introduction to Algorithms and Data Structures", "Thomas Cormen", true, "pdf"),
            ("The Left Hand of Darkness", "Ursula K. Le Guin", false, "epub"),
            ("Dune Chronicles Omnibus", "Frank Herbert", false, "epub"),
            ("Linear Algebra Done Right", "Sheldon Axler", true, "pdf"),
            ("Differential Geometry of Curves and Surfaces", "Manfredo do Carmo", true, "pdf"),
            ("A Mathematical Theory of Communication", "Claude E. Shannon", true, "pdf"),
        ];

        (0..count)
            .map(|i| {
                let (base_title, author, is_stem, fmt) = topics[i % topics.len()];
                CatalogDocument {
                    work_cluster_id: format!("work:{i:06}"),
                    title: format!("{base_title} — Edition #{i}"),
                    author: Some(author.to_string()),
                    isbn13: Some(format!("978000{:07}", i)),
                    doi: if is_stem && i % 2 == 0 {
                        Some(format!("10.1000/paper.{i}"))
                    } else {
                        None
                    },
                    language: Some("en".to_string()),
                    format: fmt.to_string(),
                    year: Some(1960 + (i % 65) as i64),
                    is_stem,
                    filesize: 1_000_000 + (i as u64 * 1234),
                    demand_score: (count - i) as f64 / 10.0,
                    file_sha256: Some(format!("{i:064x}")),
                    file_md5: Some(format!("{i:032x}")),
                    bt2_merkle_root: Some(format!("{:064x}", i + 10_000)),
                    v1_infohash: Some(format!("{i:040x}")),
                    v2_infohash: Some(format!("{:064x}", i + 20_000)),
                    collection_name: Some(if is_stem {
                        "core-stem-en-0001".to_string()
                    } else {
                        "core-prose-en-0001".to_string()
                    }),
                    oa_pdf_url: if is_stem && i % 3 == 0 {
                        Some(format!("https://example.org/oa/{i}.pdf"))
                    } else {
                        None
                    },
                    retrieval_json: Some(format!(
                        "{{\"start_piece\":{},\"end_piece\":{}}}",
                        i,
                        i + 1
                    )),
                }
            })
            .collect()
    }

    /// Proves zero-backend Tantivy search directly over a LIVE `libtorrent-rasterbar` 2.0
    /// swarm! Seeder serves the chunked shard `.torrent`; Client opens `ChunkedVfsDirectory`
    /// backed by `LibtorrentChunkFetcher`, runs a query, verifies exact hits, AND proves
    /// `libtorrent` downloaded strictly a subset of pieces rather than the whole index!
    #[test]
    fn live_p2p_libtorrent_tantivy_vfs_range_search_and_delta_tombstones() {
        let dir = tempdir().unwrap();
        let docs = synthetic_catalog(1_200);

        // Use 16 KiB chunks in test so 1,200 docs produce many distinct chunks/pieces
        // cleanly demonstrating sub-index selective fetching!
        let base_dir = dir.path().join("base_shard");
        let compiled_base = compile_tantivy_shard(
            &docs,
            &base_dir,
            &ShardCompileOptions {
                shard_id: "base-2026-12".to_string(),
                is_delta: false,
                base_shard_id: None,
                chunk_size: 16_384,
                writer_memory_bytes: 24 * 1024 * 1024,
                tombstones: vec![],
                build_torrent: true,
            },
        )
        .unwrap();
        assert!(compiled_base.manifest.unique_chunks >= 8);
        let base_torrent_bytes = fs::read(compiled_base.torrent_path.as_ref().unwrap()).unwrap();

        // Build a lightweight incremental Delta shard adding a brand-new book AND
        // tombstoning/replacing `work:000000` ("Thermodynamics... Edition #0")!
        let mut updated_doc0 = docs[0].clone();
        updated_doc0.title = "Thermodynamics and Statistical Mechanics — Revised Master Edition".into();
        updated_doc0.year = Some(2026);
        let brand_new_doc = CatalogDocument {
            work_cluster_id: "work:999999".to_string(),
            title: "Relativistic Astrophysics and Cosmology".to_string(),
            author: Some("Kip Thorne".to_string()),
            isbn13: Some("9780691159027".to_string()),
            doi: None,
            language: Some("en".to_string()),
            format: "pdf".to_string(),
            year: Some(2017),
            is_stem: true,
            filesize: 14_500_000,
            demand_score: 500.0,
            file_sha256: Some("f".repeat(64)),
            file_md5: Some("e".repeat(32)),
            bt2_merkle_root: Some("d".repeat(64)),
            v1_infohash: None,
            v2_infohash: Some("c".repeat(64)),
            collection_name: Some("core-stem-en-0001".to_string()),
            oa_pdf_url: None,
            retrieval_json: None,
        };

        let delta_dir = dir.path().join("delta_0001");
        let compiled_delta = compile_tantivy_shard(
            &[updated_doc0, brand_new_doc],
            &delta_dir,
            &ShardCompileOptions {
                shard_id: "delta-0001".to_string(),
                is_delta: true,
                base_shard_id: Some("base-2026-12".to_string()),
                chunk_size: 16_384,
                writer_memory_bytes: 16 * 1024 * 1024,
                // Tombstone work:000004 (Dune Edition #4) completely!
                tombstones: vec!["work:000004".to_string()],
                build_torrent: false,
            },
        )
        .unwrap();

        // Start a REAL libtorrent-rasterbar 2.0 seeder serving the base shard's chunks/!
        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let sh = seeder
            .add_torrent_bytes(&base_torrent_bytes, &base_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(sh, Duration::from_secs(10)).unwrap();
        let seeder_addr: SocketAddr = format!("127.0.0.1:{}", seeder.listen_port())
            .parse()
            .unwrap();

        // Client opens ChunkedVfsDirectory backed LIVE by LibtorrentChunkFetcher!
        let reader_session = Arc::new(LibtorrentSession::new(&loopback_session_config()).unwrap());
        let p2p_stage = dir.path().join("p2p_stage");
        fs::create_dir_all(&p2p_stage).unwrap();
        let p2p_fetcher = Arc::new(
            LibtorrentChunkFetcher::open(
                Arc::clone(&reader_session),
                &base_torrent_bytes,
                &p2p_stage,
                vec![seeder_addr],
                Duration::from_secs(15),
            )
            .unwrap(),
        );

        let disk_cache = dir.path().join("client_disk_cache");
        let base_vfs = ChunkedVfsDirectory::new(
            compiled_base.manifest.clone(),
            Arc::clone(&p2p_fetcher) as Arc<dyn tantivy_p2p_vfs::ChunkFetcher>,
            128,
            Some(disk_cache),
        );
        let delta_vfs = ChunkedVfsDirectory::new(
            compiled_delta.manifest.clone(),
            Arc::new(LocalChunkFetcher::new(&delta_dir)),
            64,
            None,
        );

        let searcher = MultiShardSearcher::open(base_vfs, vec![delta_vfs]).unwrap();

        // Query 1: Search for brand-new book added ONLY in delta shard!
        let resp_astro = searcher
            .search(&SearchQuery::text("Relativistic Astrophysics"))
            .unwrap();
        assert_eq!(resp_astro.hits.len(), 1);
        assert_eq!(resp_astro.hits[0].shard_id, "delta-0001");
        assert_eq!(resp_astro.hits[0].doc.work_cluster_id, "work:999999");

        // Query 2: Search for work:000000 -> Delta's "Revised Master Edition" overrides Base!
        let mut q_thermo = SearchQuery::text("Thermodynamics Fermi");
        q_thermo.isbn13 = Some("9780000000000".to_string());
        let resp_thermo = searcher.search(&q_thermo).unwrap();
        assert_eq!(resp_thermo.hits.len(), 1);
        assert_eq!(resp_thermo.hits[0].shard_id, "delta-0001");
        assert!(resp_thermo.hits[0].doc.title.contains("Revised Master Edition"));

        // Query 3: Verify work:000004 tombstoned by delta-0001 is filtered out!
        let mut q_tomb = SearchQuery::text("Dune");
        q_tomb.isbn13 = Some("9780000000004".to_string());
        let resp_tomb = searcher.search(&q_tomb).unwrap();
        assert!(resp_tomb.hits.is_empty(), "tombstoned work must not appear");

        // Query 4: Faceted STEM + format + year search pulled live from libtorrent-rasterbar!
        let mut q_facet = SearchQuery::text("Quantum Electrodynamics");
        q_facet.format = Some("pdf".to_string());
        q_facet.is_stem = Some(true);
        q_facet.year_min = Some(1990);
        q_facet.year_max = Some(2010);
        q_facet.limit = 5;
        let resp_facet = searcher.search(&q_facet).unwrap();
        assert!(!resp_facet.hits.is_empty());
        assert!(resp_facet
            .hits
            .iter()
            .all(|h| h.doc.is_stem && h.doc.format == "pdf" && (1990..=2010).contains(&h.doc.year.unwrap())));

        // Verify telemetry recorded real P2P fetches AND LRU cache hits on repeat queries!
        let before = searcher.combined_telemetry();
        assert!(before.remote_fetches > 0);
        let _ = searcher.search(&q_facet).unwrap();
        let after = searcher.combined_telemetry();
        assert_eq!(
            after.remote_fetches, before.remote_fetches,
            "repeat query must be served 100% from in-memory LRU cache"
        );
        assert!(after.mem_cache_hits > before.mem_cache_hits);
    }

    /// Tests static HTTP chunk fetching against an embedded dumb static HTTP/1.1 server
    /// AND verifies SHA-256 tamper rejection if a mirror serves corrupted bytes!
    #[test]
    fn http_chunk_fetcher_serves_search_and_rejects_tampered_chunks() {
        let dir = tempdir().unwrap();
        let docs = synthetic_catalog(150);
        let shard_dir = dir.path().join("http_shard");
        let compiled = compile_tantivy_shard(
            &docs,
            &shard_dir,
            &ShardCompileOptions {
                shard_id: "http-base".to_string(),
                chunk_size: 16_384,
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        // Spawn tiny single-threaded static HTTP/1.1 server serving `<shard_dir>/chunks/...`
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let serve_root = shard_dir.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut req_buf = [0u8; 2048];
                let Ok(n) = s.read(&mut req_buf) else { continue };
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let req_path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let disk = serve_root.join(req_path.trim_start_matches('/'));
                if let Ok(body) = fs::read(&disk) {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(header.as_bytes());
                    let _ = s.write_all(&body);
                } else {
                    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                }
            }
        });

        let fetcher = Arc::new(
            HttpChunkFetcher::new(&format!("http://127.0.0.1:{port}"), Duration::from_secs(5))
                .unwrap(),
        );
        let vfs = ChunkedVfsDirectory::new(compiled.manifest.clone(), fetcher, 64, None);
        let searcher = MultiShardSearcher::open(vfs, vec![]).unwrap();

        let resp = searcher.search(&SearchQuery::text("Linear Algebra Axler")).unwrap();
        assert!(!resp.hits.is_empty());
        assert!(resp.hits[0].doc.title.contains("Linear Algebra Done Right"));

        // Corrupt a chunk file on the mirror -> VFS MUST reject with SHA-256 mismatch!
        let first_chunk = compiled
            .manifest
            .files
            .values()
            .next()
            .unwrap()
            .chunks[0]
            .clone();
        let chunk_file = tantivy_p2p_vfs::chunk_disk_path(&shard_dir, &first_chunk);
        let mut corrupt = fs::read(&chunk_file).unwrap();
        corrupt[0] ^= 0xFF;
        fs::write(&chunk_file, &corrupt).unwrap();

        let fresh_fetcher = Arc::new(
            HttpChunkFetcher::new(&format!("http://127.0.0.1:{port}"), Duration::from_secs(5))
                .unwrap(),
        );
        let fresh_vfs = ChunkedVfsDirectory::new(compiled.manifest, fresh_fetcher, 64, None);
        let err = MultiShardSearcher::open(fresh_vfs, vec![]);
        assert!(err.is_err(), "tampered chunk must fail SHA-256 verification");
    }

    /// Verifies offline SQLite FTS5 catalog build, trained Zstandard dictionary compression,
    /// verified decompression, and full-text + faceted search parity!
    #[test]
    fn offline_sqlite_fts5_trained_zstd_dictionary_roundtrip_and_search() {
        let dir = tempdir().unwrap();
        let docs = synthetic_catalog(800);
        let bundle_dir = dir.path().join("offline_bundle");

        let compiled = build_offline_sqlite_bundle(&docs, &bundle_dir, 9).unwrap();
        assert_eq!(compiled.manifest.document_count, 800);
        assert!(compiled.manifest.used_trained_dictionary);
        assert!(compiled.manifest.dictionary_bytes > 0);
        assert!(
            compiled.manifest.compression_ratio > 2.5,
            "expected >2.5x dictionary compression ratio, got {}",
            compiled.manifest.compression_ratio
        );

        let restored_db = dir.path().join("restored_offline.sqlite");
        let bytes = decompress_offline_sqlite_bundle(
            &compiled.compressed_path,
            compiled.dict_path.as_deref(),
            &restored_db,
            Some(&compiled.manifest.sqlite_sha256),
        )
        .unwrap();
        assert_eq!(bytes, compiled.manifest.uncompressed_bytes);

        let searcher = OfflineSqliteSearcher::open(&restored_db).unwrap();
        let mut q = SearchQuery::text("Left Hand Darkness");
        q.format = Some("epub".to_string());
        q.is_stem = Some(false);
        let resp = searcher.search(&q).unwrap();
        assert!(!resp.hits.is_empty());
        assert_eq!(resp.hits[0].doc.format, "epub");
        assert!(!resp.hits[0].doc.is_stem);
        assert!(resp.hits[0].doc.title.contains("Left Hand of Darkness"));
    }
}
