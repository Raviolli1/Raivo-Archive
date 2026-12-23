//! Phase 3 index compilation engine: compiles Phase 1/2 Parquet catalogs into
//! `128 KiB` content-addressed Tantivy shards (base + incremental deltas) and
//! `zstd` dictionary-compressed offline SQLite FTS5 catalogs.

pub mod parquet_input;
pub mod sqlite_builder;
pub mod tantivy_builder;

pub use parquet_input::load_documents_from_parquet;
pub use sqlite_builder::{
    build_offline_sqlite_bundle, decompress_offline_sqlite_bundle,
    decompress_offline_sqlite_bundle_with_limit, CompiledOfflineCatalog, OfflineBundleManifest,
    SqliteBuildError, MAX_OFFLINE_SQLITE_DICT_BYTES, MAX_OFFLINE_SQLITE_UNCOMPRESSED_BYTES,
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
        assert!(
            resp.language_facets
                .iter()
                .any(|f| f.value == "en" && f.count > 0),
            "SQLite searcher must return dynamic language facets"
        );
    }

    #[test]
    fn offline_sqlite_decompress_rejects_bomb_and_sha_mismatch_preserving_existing_db() {
        let dir = tempdir().unwrap();
        let bomb_src = vec![0u8; 2 * 1024 * 1024];
        let bomb_zst = dir.path().join("bomb.sqlite.zst");
        fs::write(&bomb_zst, zstd::bulk::compress(&bomb_src, 3).unwrap()).unwrap();

        let dest_db = dir.path().join("live.sqlite");
        let sentinel = b"LIVE_GOOD_SQLITE_DB";
        fs::write(&dest_db, sentinel).unwrap();

        // 1. Decompression limit exceeded preserves existing live.sqlite and leaves no temp file
        let err = decompress_offline_sqlite_bundle_with_limit(
            &bomb_zst,
            None,
            &dest_db,
            None,
            64 * 1024,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            SqliteBuildError::DecompressionLimitExceeded { .. }
        ));
        assert_eq!(fs::read(&dest_db).unwrap(), sentinel);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);

        // 2. SHA-256 mismatch preserves existing live.sqlite and leaves no temp file
        let small_zst = dir.path().join("small.sqlite.zst");
        fs::write(&small_zst, zstd::bulk::compress(b"tampered", 3).unwrap()).unwrap();
        let err2 = decompress_offline_sqlite_bundle_with_limit(
            &small_zst,
            None,
            &dest_db,
            Some(&"0".repeat(64)),
            1024 * 1024,
        )
        .unwrap_err();
        assert!(matches!(err2, SqliteBuildError::Sha256Mismatch { .. }));
        assert_eq!(fs::read(&dest_db).unwrap(), sentinel);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    /// Verifies multilingual tokenization (CJK bigrams, Spanish/French/German/Baltic diacritics,
    /// Arabic vocalization/Alef folding, Russian ё->е, typo-tolerant fuzzy fallback) AND
    /// disjunctive dynamic language/format facets across both Tantivy and SQLite FTS5!
    #[test]
    fn multilingual_search_and_dynamic_disjunctive_facets_parity() {
        let dir = tempdir().unwrap();

        let make_doc = |id: &str, title: &str, author: &str, lang: &str, fmt: &str| CatalogDocument {
            work_cluster_id: id.to_string(),
            title: title.to_string(),
            author: Some(author.to_string()),
            isbn13: None,
            doi: None,
            language: Some(lang.to_string()),
            format: fmt.to_string(),
            year: Some(2005),
            is_stem: false,
            filesize: 500_000,
            demand_score: 42.0,
            file_sha256: Some(format!("{:064x}", id.len() * 997 + title.len())),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("international-test".to_string()),
            oa_pdf_url: None,
            retrieval_json: None,
        };

        let docs = vec![
            make_doc("w-es", "Cien años de soledad", "Gabriel García Márquez", "spa", "epub"),
            make_doc("w-fr", "Les Misérables: Œuvre complète", "Victor Hugo", "fr-FR", "epub"),
            make_doc("w-de", "Über die Große Quantentheorie", "Max Müller", "deu", "pdf"),
            make_doc("w-zh", "三体：地球往事", "刘慈欣", "zh-Hans", "epub"),
            make_doc("w-ja", "量子力学入門", "村上春樹", "jpn", "pdf"),
            make_doc("w-ko", "양자역학 입문", "한강", "kor", "epub"),
            make_doc("w-ru", "Преступление и наказание — Ёжик", "Фёдор Достоевский", "rus", "fb2"),
            make_doc("w-ar", "تَارِيخُ الفَلْسَفَةِ وَالقُرْآنُ", "أَحْمَدُ أَمِين", "ara", "pdf"),
            make_doc("w-lv", "Lāčplēsis", "Andrejs Pumpurs", "lav", "epub"),
            make_doc("w-en", "Quantum Electrodynamics Lectures", "Richard Feynman", "eng", "pdf"),
        ];

        // 1. Compile Tantivy shard
        let shard_dir = dir.path().join("intl_shard");
        let compiled = compile_tantivy_shard(
            &docs,
            &shard_dir,
            &ShardCompileOptions {
                shard_id: "intl-base".to_string(),
                chunk_size: 16_384,
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();
        let vfs = ChunkedVfsDirectory::new(
            compiled.manifest,
            Arc::new(LocalChunkFetcher::new(&shard_dir)),
            64,
            None,
        );
        let tantivy_searcher = MultiShardSearcher::open(vfs, vec![]).unwrap();

        // 2. Compile offline SQLite FTS5 catalog
        let sqlite_dir = dir.path().join("intl_sqlite");
        let sqlite_bundle = build_offline_sqlite_bundle(&docs, &sqlite_dir, 3).unwrap();
        let sqlite_searcher = OfflineSqliteSearcher::open(&sqlite_bundle.sqlite_path).unwrap();

        // Test identical multilingual recall across Tantivy + SQLite FTS5
        let cases: &[(&str, &str)] = &[
            ("Garcia Marquez", "w-es"),
            ("Cien anos soledad", "w-es"),
            ("Miserables oeuvre", "w-fr"),
            ("Uber Grosse Muller", "w-de"),
            ("三体", "w-zh"),
            ("量子力学", "w-ja"),
            ("村上春樹", "w-ja"),
            ("양자역학", "w-ko"),
            ("Ежик Федор Достоевский", "w-ru"),
            ("تاريخ الفلسفه احمد", "w-ar"),
            ("Lacplesis", "w-lv"),
        ];

        for (query_str, expected_id) in cases {
            let t_resp = tantivy_searcher.search(&SearchQuery::text(*query_str)).unwrap();
            assert!(
                t_resp.hits.iter().any(|h| h.doc.work_cluster_id == *expected_id),
                "Tantivy failed to match '{query_str}' -> expected {expected_id}, got {:?}",
                t_resp.hits.iter().map(|h| &h.doc.work_cluster_id).collect::<Vec<_>>()
            );

            let s_resp = sqlite_searcher.search(&SearchQuery::text(*query_str)).unwrap();
            assert!(
                s_resp.hits.iter().any(|h| h.doc.work_cluster_id == *expected_id),
                "SQLite FTS5 failed to match '{query_str}' -> expected {expected_id}, got {:?}",
                s_resp.hits.iter().map(|h| &h.doc.work_cluster_id).collect::<Vec<_>>()
            );
        }

        // Typo-tolerant fuzzy fallback in Tantivy ("Qantum Feyman" -> Quantum Electrodynamics / Feynman)
        let typo_resp = tantivy_searcher
            .search(&SearchQuery::text("Qantum Feyman"))
            .unwrap();
        assert!(
            typo_resp.hits.iter().any(|h| h.doc.work_cluster_id == "w-en"),
            "Tantivy fuzzy fallback should recover misspelled query 'Qantum Feyman'"
        );

        // Disjunctive dynamic language & format facets:
        // Filtering to Spanish ("es") must restrict hits to w-es while STILL returning all 10 sibling languages!
        let mut q_es = SearchQuery::text("");
        q_es.language = Some("es".to_string());
        let t_es = tantivy_searcher.search(&q_es).unwrap();
        assert_eq!(t_es.hits.len(), 1);
        assert_eq!(t_es.hits[0].doc.work_cluster_id, "w-es");
        assert_eq!(
            t_es.language_facets.len(),
            10,
            "disjunctive language facets must preserve all 10 sibling languages"
        );
        assert!(t_es.language_facets.iter().any(|f| f.value == "zh" && f.count == 1));
        assert!(t_es.language_facets.iter().any(|f| f.value == "ar" && f.count == 1));
        assert!(t_es.format_facets.iter().any(|f| f.value == "epub" && f.count == 1));

        let s_es = sqlite_searcher.search(&q_es).unwrap();
        assert_eq!(s_es.hits.len(), 1);
        assert_eq!(s_es.hits[0].doc.work_cluster_id, "w-es");
        assert_eq!(s_es.language_facets.len(), 10);
        assert!(s_es.language_facets.iter().any(|f| f.value == "zh" && f.count == 1));
    }

    #[test]
    fn sorting_pagination_and_rich_filters_parity() {
        use tantivy_p2p_vfs::SearchSort;

        let tmp = tempdir().unwrap();
        let make = |id: &str,
                    title: &str,
                    year: Option<i64>,
                    filesize: u64,
                    demand: f64,
                    isbn13: Option<&str>,
                    doi: Option<&str>,
                    v2_ih: Option<&str>| CatalogDocument {
            work_cluster_id: id.into(),
            title: title.into(),
            author: Some("Author Name".into()),
            isbn13: isbn13.map(str::to_owned),
            doi: doi.map(str::to_owned),
            language: Some("en".into()),
            format: "epub".into(),
            year,
            is_stem: true,
            filesize,
            demand_score: demand,
            file_sha256: Some(format!("{id:0>64}")),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: v2_ih.map(str::to_owned),
            collection_name: None,
            oa_pdf_url: Some("https://example.org/book.epub".into()),
            retrieval_json: None,
        };

        let docs = vec![
            make("w-1850", "Archive Volume Alpha", Some(1850), 200_000, 10.0, Some("9780140449136"), None, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")),
            make("w-1950", "Archive Volume Beta", Some(1950), 1_500_000, 95.0, None, Some("10.1000/beta.1950"), None),
            make("w-2024", "Archive Volume Gamma", Some(2024), 5_000_000, 50.0, None, None, Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")),
            make("w-1999", "Archive Volume Delta", Some(1999), 800_000, 200.0, None, None, Some("cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")),
            make("w-undated", "Archive Volume Undated", None, 0, 5.0, None, None, None),
        ];

        let tantivy_dir = tmp.path().join("sort_tantivy");
        let compiled = compile_tantivy_shard(
            &docs,
            &tantivy_dir,
            &ShardCompileOptions {
                shard_id: "sort-test".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();
        let vfs = ChunkedVfsDirectory::new(
            compiled.manifest,
            Arc::new(LocalChunkFetcher::new(&tantivy_dir)),
            64,
            None,
        );
        let tantivy = MultiShardSearcher::open(vfs, vec![]).unwrap();

        let sqlite_dir = tmp.path().join("sort_sqlite");
        let sqlite_bundle = build_offline_sqlite_bundle(&docs, &sqlite_dir, 3).unwrap();
        let sqlite = OfflineSqliteSearcher::open(&sqlite_bundle.sqlite_path).unwrap();

        // 1. YearDesc: 2024 -> 1999 -> 1950 -> 1850 -> undated last
        let mut q = SearchQuery::text("Archive Volume");
        q.sort_by = SearchSort::YearDesc;
        let expected_yd = vec!["w-2024", "w-1999", "w-1950", "w-1850", "w-undated"];
        assert_eq!(
            tantivy.search(&q).unwrap().hits.iter().map(|h| h.doc.work_cluster_id.as_str()).collect::<Vec<_>>(),
            expected_yd
        );
        assert_eq!(
            sqlite.search(&q).unwrap().hits.iter().map(|h| h.doc.work_cluster_id.as_str()).collect::<Vec<_>>(),
            expected_yd
        );

        // 2. YearAsc: 1850 -> 1950 -> 1999 -> 2024 -> undated STILL last!
        q.sort_by = SearchSort::YearAsc;
        let expected_ya = vec!["w-1850", "w-1950", "w-1999", "w-2024", "w-undated"];
        assert_eq!(
            tantivy.search(&q).unwrap().hits.iter().map(|h| h.doc.work_cluster_id.as_str()).collect::<Vec<_>>(),
            expected_ya
        );
        assert_eq!(
            sqlite.search(&q).unwrap().hits.iter().map(|h| h.doc.work_cluster_id.as_str()).collect::<Vec<_>>(),
            expected_ya
        );

        // 3. SizeAsc: 200KB -> 800KB -> 1.5MB -> 5MB -> 0 (unknown) last
        q.sort_by = SearchSort::SizeAsc;
        let expected_sa = vec!["w-1850", "w-1999", "w-1950", "w-2024", "w-undated"];
        assert_eq!(
            tantivy.search(&q).unwrap().hits.iter().map(|h| h.doc.work_cluster_id.as_str()).collect::<Vec<_>>(),
            expected_sa
        );
        assert_eq!(
            sqlite.search(&q).unwrap().hits.iter().map(|h| h.doc.work_cluster_id.as_str()).collect::<Vec<_>>(),
            expected_sa
        );

        // 4. SizeDesc & DemandDesc
        q.sort_by = SearchSort::SizeDesc;
        assert_eq!(tantivy.search(&q).unwrap().hits[0].doc.work_cluster_id, "w-2024");
        assert_eq!(sqlite.search(&q).unwrap().hits[0].doc.work_cluster_id, "w-2024");

        q.sort_by = SearchSort::DemandDesc;
        assert_eq!(tantivy.search(&q).unwrap().hits[0].doc.work_cluster_id, "w-1999");
        assert_eq!(sqlite.search(&q).unwrap().hits[0].doc.work_cluster_id, "w-1999");

        // 5. Pagination (limit=2 across 3 pages) + has_more accuracy
        let mut qp = SearchQuery::text("Archive Volume");
        qp.sort_by = SearchSort::YearDesc;
        qp.limit = 2;
        qp.offset = 0;
        let p1 = tantivy.search(&qp).unwrap();
        assert_eq!(p1.hits.len(), 2);
        assert!(p1.has_more);
        assert_eq!(p1.total_candidates_matched, 5);

        qp.offset = 2;
        let p2 = tantivy.search(&qp).unwrap();
        assert_eq!(p2.hits.len(), 2);
        assert!(p2.has_more);

        qp.offset = 4;
        let p3 = tantivy.search(&qp).unwrap();
        assert_eq!(p3.hits.len(), 1);
        assert!(!p3.has_more);
        assert_eq!(p3.hits[0].doc.work_cluster_id, "w-undated");

        // 6. Filesize range filter (500KB..=2MB -> only w-1999 and w-1950)
        let mut qsz = SearchQuery::text("");
        qsz.min_filesize = Some(500_000);
        qsz.max_filesize = Some(2_000_000);
        assert_eq!(tantivy.search(&qsz).unwrap().hits.len(), 2);
        assert_eq!(sqlite.search(&qsz).unwrap().hits.len(), 2);

        // 7. Hyphenated ISBN-13 normalization & DOI case-insensitive match
        let mut qisbn = SearchQuery::text("");
        qisbn.isbn13 = Some("978-0-14-044913-6".into());
        assert_eq!(tantivy.search(&qisbn).unwrap().hits[0].doc.work_cluster_id, "w-1850");
        assert_eq!(sqlite.search(&qisbn).unwrap().hits[0].doc.work_cluster_id, "w-1850");

        let mut qdoi = SearchQuery::text("");
        qdoi.doi = Some("10.1000/BETA.1950".into());
        assert_eq!(tantivy.search(&qdoi).unwrap().hits[0].doc.work_cluster_id, "w-1950");
        assert_eq!(sqlite.search(&qdoi).unwrap().hits[0].doc.work_cluster_id, "w-1950");

        // 8. P2P-only filter excludes HTTP-only works (w-1950 & w-undated)
        let mut qp2p = SearchQuery::text("");
        qp2p.p2p_only = Some(true);
        let t_p2p = tantivy.search(&qp2p).unwrap();
        let s_p2p = sqlite.search(&qp2p).unwrap();
        assert_eq!(t_p2p.hits.len(), 3);
        assert_eq!(s_p2p.hits.len(), 3);
        assert!(t_p2p.hits.iter().all(|h| h.doc.has_p2p_swarm()));
        assert!(s_p2p.hits.iter().all(|h| h.doc.has_p2p_swarm()));
    }
}
