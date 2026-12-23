    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
    use libtorrent_bridge::{create_torrent, loopback_session_config};
    use manifest::{CuratorKeypair, RecommendedCurator, RootManifestPayload, MANIFEST_SCHEMA_VERSION};
    use tempfile::tempdir;

    use super::*;
    use crate::epub::build_minimal_epub_bytes;

    /// Full Phase 6 native `ReaderEngine` end-to-end test:
    /// 1. Origin seeder serves a genuine BitTorrent v2 `.epub` book.
    /// 2. Phase 3 Tantivy shard indexes the book.
    /// 3. `ReaderEngine` subscribes curator -> executes faceted search -> 1-click downloads over live
    ///    loopback `libtorrent-rasterbar` -> verifies rolling cache & Hot v2 promotion -> opens in
    ///    native EPUB reader -> persists reading progress -> serves exact book via KOReader OPDS Wi-Fi Sync!
    #[test]
    fn native_reader_engine_search_p2p_download_epub_read_and_koreader_sync() {
        let tmp = tempdir().unwrap();
        let origin_dir = tmp.path().join("origin_seed");
        let shard_dir = tmp.path().join("phase3_shard");
        let app_dir = tmp.path().join("reader_data");
        fs::create_dir_all(&origin_dir).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "The Elements of Euclid",
            "Euclid of Alexandria",
            &[
                ("Book I: Definitions", "<p>A point is that which has no part.</p>"),
                ("Book I: Postulates", "<p>To draw a straight line from any point to any point.</p>"),
            ],
        );
        let epub_sha = hex::encode(Sha256::digest(&epub_bytes));
        let epub_path = origin_dir.join("elements.epub");
        fs::write(&epub_path, &epub_bytes).unwrap();

        let created = create_torrent(&epub_path, 16_384, true, vec![], "euclid").unwrap();
        let v2_torrent_path = tmp.path().join("elements.v2.torrent");
        fs::write(&v2_torrent_path, &created.torrent_bytes).unwrap();

        // Live Hot-tier v2 seeder
        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let sh = seeder
            .add_torrent_bytes(&created.torrent_bytes, &origin_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(sh, Duration::from_secs(5)).unwrap();

        // Compile Phase 3 Tantivy shard containing Euclid's Elements
        let doc = CatalogDocument {
            work_cluster_id: "W-EUCLID-1".into(),
            title: "The Elements of Euclid".into(),
            author: Some("Euclid of Alexandria".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1847),
            is_stem: true,
            filesize: epub_bytes.len() as u64,
            demand_score: 98.0,
            file_sha256: Some(epub_sha.clone()),
            file_md5: None,
            bt2_merkle_root: Some(created.v2_infohash.clone()),
            v1_infohash: None,
            v2_infohash: Some(created.v2_infohash.clone()),
            collection_name: Some("core-mathematics-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        };
        compile_tantivy_shard(
            &[doc],
            &shard_dir,
            &ShardCompileOptions {
                shard_id: "math-base-v1".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        // Start native ReaderEngine in isolated loopback mode
        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        let kp = CuratorKeypair::generate().unwrap();
        engine
            .upsert_curator(
                "open-math-collective".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                90,
                Some(shard_dir),
                vec![],
                vec![],
                None,
            )
            .unwrap();

        // 1. Faceted federated search
        let search = engine
            .search(ReaderSearchRequest {
                text: "Euclid Elements".into(),
                format: Some("epub".into()),
                language: Some("en".into()),
                is_stem: Some(true),
                year_min: Some(1800),
                year_max: Some(1900),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.hits.len(), 1);
        let hit_doc = search.hits[0].doc.clone();
        assert_eq!(hit_doc.file_sha256.as_deref(), Some(epub_sha.as_str()));

        // 2. 1-click download over live BitTorrent v2 loopback peer
        let job = engine
            .download_book_blocking(DownloadRequest {
                doc: hit_doc,
                hot_v2_torrent_path: Some(v2_torrent_path),
                hot_peers: vec![format!("127.0.0.1:{}", seeder.listen_port())],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: vec![],
            })
            .unwrap();
        assert_eq!(job.state, DownloadState::Completed);
        assert_eq!(job.source_tier.as_deref(), Some("hot-v2"));
        let book = job.completed_book.unwrap();
        assert_eq!(book.file_sha256, epub_sha);

        // 3. Open in native built-in EPUB reader & persist reading progress
        let parsed = engine.open_epub_book(&epub_sha).unwrap();
        assert_eq!(parsed.chapters.len(), 2);
        assert!(parsed.chapters[0].body_html.contains("no part"));
        engine
            .save_reading_progress(ReadingProgress {
                file_sha256: epub_sha.clone(),
                chapter_index: 1,
                pdf_page: 0,
                scroll_ratio: 0.42,
                total_chapters: Some(2),
                total_pages: None,
                progress_percent: None,
                updated_at: 0,
            })
            .unwrap();
        let prog = engine.get_reading_progress(&epub_sha).unwrap();
        assert_eq!(prog.chapter_index, 1);

        // 4. Start KOReader / OPDS Wi-Fi Sync and verify exact book download over HTTP!
        let sync = engine.start_wifi_sync(Some(0), Some(false)).unwrap();
        assert!(sync.running);
        assert_eq!(sync.books_available, 1);

        let mut stream = TcpStream::connect(&sync.bind_addr).unwrap();
        let req = format!(
            "GET /books/{epub_sha}/The_Elements_of_Euclid.epub HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        assert_eq!(&raw[split + 4..], epub_bytes.as_slice());

        assert!(engine.stop_wifi_sync());
    }

    /// Proves zero-backend remote curator search & 1-click open-access book promotion:
    /// 1. Compiles a chunked Tantivy shard + signs `root_manifest.json` (with a Web-of-Trust rec).
    /// 2. Serves static `/catalog/` + open-access `/ebooks/pride.epub` over loopback HTTP.
    /// 3. Subscribes `ReaderEngine` with ONLY the curator public key + mirror URL (no local shard).
    /// 4. Verifies Ed25519 signature, SHA-256 index verification, cached LRU repeat queries,
    ///    persistent disk cache on engine restart, Web-of-Trust discovery, and 1-click open-access
    ///    download -> automatic Hot BT v2 promotion -> instant work_cluster_id cache hit!
    #[test]
    fn remote_http_curator_sync_search_and_open_access_download_promotes_to_hot_v2() {
        let tmp = tempdir().unwrap();
        let mirror_root = tmp.path().join("static_mirror");
        let catalog_dir = mirror_root.join("catalog");
        let ebooks_dir = mirror_root.join("ebooks");
        let app_dir = tmp.path().join("reader_remote_app");
        fs::create_dir_all(&catalog_dir).unwrap();
        fs::create_dir_all(&ebooks_dir).unwrap();

        // Bind ephemeral HTTP server first so we know exact port for oa_pdf_url
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "Pride and Prejudice",
            "Jane Austen",
            &[(
                "Chapter 1",
                "<p>It is a truth universally acknowledged, that a single man in possession of a good fortune, must be in want of a wife.</p>",
            )],
        );
        let expected_sha = hex::encode(Sha256::digest(&epub_bytes));
        fs::write(ebooks_dir.join("1342.epub"), &epub_bytes).unwrap();

        let oa_url = format!("http://{addr}/ebooks/1342.epub");
        let doc = CatalogDocument {
            work_cluster_id: "pg:1342".into(),
            title: "Pride and Prejudice".into(),
            author: Some("Jane Austen".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1813),
            is_stem: false,
            filesize: epub_bytes.len() as u64,
            demand_score: 120.0,
            file_sha256: None, // Open-access upstream catalog doesn't pre-know file SHA-256
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("project-gutenberg".into()),
            oa_pdf_url: Some(oa_url),
            retrieval_json: None,
        };

        compile_tantivy_shard(
            &[doc],
            &catalog_dir,
            &ShardCompileOptions {
                shard_id: "starter-pd-v1".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        let idx_bytes = fs::read(catalog_dir.join("index_manifest.json")).unwrap();
        let idx_sha = hex::encode(Sha256::digest(&idx_bytes));

        let kp = CuratorKeypair::generate().unwrap();
        let sibling_kp = CuratorKeypair::generate().unwrap();
        let payload = RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey: kp.pkarr_uri(),
            curator_name: "Public-Domain Starter".into(),
            sequence: 1,
            timestamp: 1_797_724_800,
            base_index_bt2: format!("btmh:1220{}", "1".repeat(64)),
            base_manifest_sha256: idx_sha.clone(),
            delta_segments: vec![],
            offline_sqlite_bt2: None,
            bootstrap_relays: vec![format!("http://{addr}/catalog")],
            key_rotation: None,
            recommended_curators: vec![RecommendedCurator {
                alias: "Open Physics Preprints".into(),
                governance: GovernancePolicy::single_key(&sibling_kp.public_key_bytes()),
                description: Some("Vouched open-access STEM preprints".into()),
                suggested_priority: 80,
                nostr_relays: vec![],
                mirror_urls: vec![],
                local_shard_dir: None,
            }],
            codec_artifacts: vec![],
        };
        let signed = SignedRootManifest::sign_new(payload, &kp).unwrap();
        signed.save_json(&catalog_dir.join("root_manifest.json")).unwrap();

        // Spawn tiny static file server serving mirror_root
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let root_clone = mirror_root.clone();
        let server = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .trim_start_matches('/');
                            let target = root_clone.join(path);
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

        // Subscribe with ONLY public key + remote mirror URL (no local_shard_dir!)
        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        engine
            .upsert_curator(
                "Public-Domain Starter".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                75,
                None,
                vec![],
                vec![format!("http://{addr}/catalog")],
                None,
            )
            .unwrap();

        // 1. Remote search auto-syncs signed manifest, verifies SHA-256, and fetches chunks over HTTP
        let first = engine
            .search(ReaderSearchRequest {
                text: "Pride Prejudice".into(),
                format: Some("epub".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(first.curators_queried, 1);
        assert_eq!(first.hits.len(), 1);
        assert_eq!(first.hits[0].doc.work_cluster_id, "pg:1342");
        assert!(first.telemetry.remote_fetches > 0);

        // 2. Web-of-Trust recommendation from verified remote manifest is now populated!
        let recs = engine.list_recommended_curators();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].alias, "Open Physics Preprints");

        // 3. Repeat search served 100% from in-memory LRU cache (0 extra remote fetches)
        let second = engine
            .search(ReaderSearchRequest {
                text: "Austen".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(second.hits.len(), 1);
        assert_eq!(
            second.telemetry.remote_fetches,
            first.telemetry.remote_fetches
        );

        // 4. 1-click download fetches open-access EPUB and promotes to Hot BT v2!
        let hit_doc = first.hits[0].doc.clone();
        let dl = engine
            .download_book_blocking(DownloadRequest {
                doc: hit_doc.clone(),
                hot_v2_torrent_path: None,
                hot_peers: vec![],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: vec![],
            })
            .unwrap();
        assert_eq!(dl.state, DownloadState::Completed);
        assert_eq!(dl.source_tier.as_deref(), Some("open-access-promoted"));
        let book = dl.completed_book.unwrap();
        assert_eq!(book.file_sha256, expected_sha);
        assert!(book.v2_infohash.is_some());

        // 5. Re-clicking download hits local rolling cache immediately by work_cluster_id!
        let cached_dl = engine
            .download_book_blocking(DownloadRequest {
                doc: hit_doc,
                hot_v2_torrent_path: None,
                hot_peers: vec![],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: vec![],
            })
            .unwrap();
        assert_eq!(cached_dl.source_tier.as_deref(), Some("local-cache"));

        // 6. Native EPUB reader parses the promoted open-access EPUB cleanly
        let parsed = engine.open_epub_book(&expected_sha).unwrap();
        assert_eq!(parsed.title, "Pride and Prejudice");
        assert!(parsed.chapters[0].body_html.contains("universally acknowledged"));

        // 7. Stop HTTP mirror completely and restart ReaderEngine -> persistent disk chunk cache works offline!
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        drop(engine);

        let offline_engine = ReaderEngine::open(&app_dir, true).unwrap();
        let offline_resp = offline_engine
            .search(ReaderSearchRequest {
                text: "Pride Prejudice".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(offline_resp.hits.len(), 1);
        assert_eq!(offline_resp.telemetry.remote_fetches, 0);
        assert!(offline_resp.telemetry.disk_cache_hits > 0);
    }

    /// Proves connecting an existing legacy BitTorrent v1 torrent purely via its 40-char `v1_infohash`
    /// magnet link (no `.torrent` file, no `retrieval_json`, no HTTPS URL) and auto-promoting it into
    /// a standalone Hot BitTorrent v2 swarm!
    #[test]
    fn existing_legacy_v1_magnet_download_and_hot_v2_promotion() {
        let tmp = tempdir().unwrap();
        let origin_dir = tmp.path().join("legacy_v1_seed");
        let app_dir = tmp.path().join("reader_magnet_app");
        fs::create_dir_all(&origin_dir).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "On the Origin of Species",
            "Charles Darwin",
            &[("Chapter 1", "<p>Variation under domestication.</p>")],
        );
        let epub_sha = hex::encode(Sha256::digest(&epub_bytes));
        let epub_path = origin_dir.join("origin.epub");
        fs::write(&epub_path, &epub_bytes).unwrap();

        // Create a hybrid (v1+v2) torrent so libtorrent serves an authentic 40-hex v1_infohash!
        let created = create_torrent(&epub_path, 16_384, false, vec![], "legacy-v1-book").unwrap();
        assert_eq!(created.v1_infohash.len(), 40);

        let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let sh = seeder
            .add_torrent_bytes(&created.torrent_bytes, &origin_dir, true, false, false)
            .unwrap();
        seeder.wait_for_seeding(sh, Duration::from_secs(5)).unwrap();

        let doc = CatalogDocument {
            work_cluster_id: "legacy:darwin-1859".into(),
            title: "On the Origin of Species".into(),
            author: Some("Charles Darwin".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1859),
            is_stem: false,
            filesize: epub_bytes.len() as u64,
            demand_score: 99.0,
            file_sha256: Some(epub_sha.clone()),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: Some(created.v1_infohash.clone()),
            v2_infohash: None,
            collection_name: Some("legacy-community-torrents".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        };

        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        let dl = engine
            .download_book_blocking(DownloadRequest {
                doc,
                hot_v2_torrent_path: None,
                hot_peers: vec![],
                cold_peers: vec![format!("127.0.0.1:{}", seeder.listen_port())],
                cold_torrent_path: None,
                fallback_sources: vec![],
            })
            .unwrap();

        assert_eq!(dl.state, DownloadState::Completed);
        assert_eq!(dl.source_tier.as_deref(), Some("legacy-v1-magnet"));
        let book = dl.completed_book.unwrap();
        assert_eq!(book.file_sha256, epub_sha);
        assert!(book.v2_infohash.is_some());
        assert!(book.v2_torrent_path.as_ref().is_some_and(|p| p.is_file()));
    }

    /// Proves end-to-end external OPDS 1.2 subscription + multi-source work merging across a
    /// signed local Curator shard and an external OPDS library, plus automatic Tier 6 fallback
    /// (including 1-hop OPDS entry link resolution + Basic Auth) promoting into Hot BT v2!
    #[test]
    fn opds_and_curator_multi_source_merge_and_fallback_download_promotes_to_hot_v2() {
        let tmp = tempdir().unwrap();
        let shard_dir = tmp.path().join("curator_shard");
        let app_dir = tmp.path().join("reader_opds_app");
        fs::create_dir_all(&shard_dir).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "Frankenstein",
            "Mary Wollstonecraft Shelley",
            &[("Letter 1", "<p>You will rejoice to hear that no disaster has accompanied the commencement of an enterprise.</p>")],
        );
        let expected_sha = hex::encode(Sha256::digest(&epub_bytes));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        // Curator record intentionally points at a dead 404 primary URL so download MUST cascade to the OPDS mirror!
        let curator_doc = CatalogDocument {
            work_cluster_id: "pg:84".into(),
            title: "Frankenstein; or, The Modern Prometheus".into(),
            author: Some("Shelley, Mary Wollstonecraft, 1797-1851".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1818),
            is_stem: false,
            filesize: epub_bytes.len() as u64,
            demand_score: 110.0,
            file_sha256: None,
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("project-gutenberg".into()),
            oa_pdf_url: Some(format!("http://{addr}/dead-mirror-404.epub")),
            retrieval_json: None,
        };
        compile_tantivy_shard(
            &[curator_doc],
            &shard_dir,
            &ShardCompileOptions {
                shard_id: "curator-pd".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let epub_clone = epub_bytes.clone();
        let server = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let authed = req.lines().any(|l| {
                                l.split_once(':')
                                    .map(|(k, v)| {
                                        k.eq_ignore_ascii_case("authorization")
                                            && v.trim() == "Basic cGF0cm9uOnBhc3M="
                                    })
                                    .unwrap_or(false)
                            });
                            let (status, ct, body): (&str, &str, Vec<u8>) = match path {
                                "/opds" if authed => (
                                    "200 OK",
                                    "application/atom+xml",
                                    br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><title>Community OPDS Mirror</title><link rel="search" type="application/atom+xml" href="/opds/search?q={searchTerms}"/></feed>"#.to_vec(),
                                ),
                                p if p.starts_with("/opds/search") && authed => (
                                    "200 OK",
                                    "application/atom+xml",
                                    br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom" xmlns:dc="http://purl.org/dc/terms/"><entry><id>opds:frankenstein</id><title>Frankenstein</title><author><name>Mary Shelley</name></author><dc:language>en</dc:language><dc:issued>1818</dc:issued><link rel="subsection" type="application/atom+xml;profile=opds-catalog" href="/ebooks/84.opds"/></entry></feed>"#.to_vec(),
                                ),
                                "/ebooks/84.opds" if authed => (
                                    "200 OK",
                                    "application/atom+xml",
                                    br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><link rel="http://opds-spec.org/acquisition/open-access" type="application/epub+zip" href="/files/frankenstein.epub"/></feed>"#.to_vec(),
                                ),
                                "/files/frankenstein.epub" if authed => (
                                    "200 OK",
                                    "application/epub+zip",
                                    epub_clone.clone(),
                                ),
                                "/dead-mirror-404.epub" => (
                                    "404 Not Found",
                                    "text/plain",
                                    b"gone".to_vec(),
                                ),
                                _ => ("401 Unauthorized", "text/plain", b"auth required".to_vec()),
                            };
                            let hdr = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(&body);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        let kp = CuratorKeypair::generate().unwrap();
        engine
            .upsert_curator(
                "Raivo Starter".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                75,
                Some(shard_dir),
                vec![],
                vec![],
                None,
            )
            .unwrap();

        let catalogs = engine
            .add_opds_catalog(
                None,
                None,
                format!("http://{addr}/opds"),
                None,
                None,
                Some("patron".into()),
                Some("pass".into()),
            )
            .unwrap();
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0].alias, "Community OPDS Mirror");
        assert!(catalogs[0].has_credentials);

        let search = engine
            .search(ReaderSearchRequest {
                text: "Frankenstein".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.curators_queried, 2);
        assert_eq!(search.hits.len(), 1, "Curator + OPDS must merge into 1 work card");
        let merged_hit = &search.hits[0];
        assert_eq!(merged_hit.sources.len(), 2);
        assert!(merged_hit.curators_vouching.contains(&"Raivo Starter".to_owned()));
        assert!(merged_hit.curators_vouching.contains(&"Community OPDS Mirror".to_owned()));

        // Primary URL is 404 -> cascades to Tier 6d (1-hop OPDS + Basic Auth) and promotes to Hot BT v2!
        let dl = engine
            .download_book_blocking(DownloadRequest {
                doc: merged_hit.doc.clone(),
                hot_v2_torrent_path: None,
                hot_peers: vec![],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: merged_hit.sources.clone(),
            })
            .unwrap();
        assert_eq!(dl.state, DownloadState::Completed);
        assert_eq!(dl.source_tier.as_deref(), Some("opds-promoted"));
        let book = dl.completed_book.unwrap();
        assert_eq!(book.file_sha256, expected_sha);
        assert!(book.v2_infohash.is_some());

        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn nostr_community_directory_nip35_merge_and_p2p_download_promotes_to_hot_v2() {
        use std::io::{BufRead, BufReader};
        use manifest::NostrEvent;
        use sha1::{Digest as _, Sha1};

        fn test_ws_accept(key: &str) -> String {
            let mut s = Sha1::new();
            s.update(key.as_bytes());
            s.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            base64::engine::general_purpose::STANDARD.encode(s.finalize())
        }

        fn send_ws(stream: &mut TcpStream, txt: &str) {
            let payload = txt.as_bytes();
            let mut frame = vec![0x81];
            if payload.len() < 126 {
                frame.push(payload.len() as u8);
            } else if payload.len() <= u16::MAX as usize {
                frame.push(126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            } else {
                frame.push(127);
                frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            }
            frame.extend_from_slice(payload);
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }

        fn read_ws(reader: &mut BufReader<TcpStream>) -> Option<(u8, Vec<u8>)> {
            let mut h2 = [0u8; 2];
            reader.read_exact(&mut h2).ok()?;
            let op = h2[0] & 0x0f;
            let masked = (h2[1] & 0x80) != 0;
            let lc = h2[1] & 0x7f;
            let len = match lc {
                0..=125 => usize::from(lc),
                126 => {
                    let mut b = [0u8; 2];
                    reader.read_exact(&mut b).ok()?;
                    usize::from(u16::from_be_bytes(b))
                }
                127 => {
                    let mut b = [0u8; 8];
                    reader.read_exact(&mut b).ok()?;
                    u64::from_be_bytes(b) as usize
                }
                _ => return None,
            };
            let mask = if masked {
                let mut m = [0u8; 4];
                reader.read_exact(&mut m).ok()?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len];
            reader.read_exact(&mut payload).ok()?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            Some((op, payload))
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let relay_store: Arc<Mutex<Vec<NostrEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let store_clone = Arc::clone(&relay_store);
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let st = Arc::clone(&store_clone);
                thread::spawn(move || {
                    let mut reader = BufReader::new(conn);
                    let mut first = String::new();
                    if reader.read_line(&mut first).is_err() {
                        return;
                    }
                    let mut key = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0
                            || line == "\r\n"
                            || line == "\n"
                        {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                                key = Some(v.trim().to_owned());
                            }
                        }
                    }
                    let Some(ws_key) = key else {
                        let body = r#"{"name":"Loopback Community Relay","supported_nips":[1,11,35,50,78]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/nostr+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes());
                        return;
                    };
                    let accept = test_ws_accept(&ws_key);
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if reader.get_mut().write_all(resp.as_bytes()).is_err() {
                        return;
                    }
                    while let Some((op, pl)) = read_ws(&mut reader) {
                        if op == 0x8 {
                            break;
                        }
                        if op != 0x1 {
                            continue;
                        }
                        let Ok(txt) = String::from_utf8(pl) else { continue };
                        let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&txt) else { continue };
                        match arr.first().and_then(|v| v.as_str()) {
                            Some("EVENT") => {
                                if let Some(ev) = arr.get(1).and_then(|v| serde_json::from_value::<NostrEvent>(v.clone()).ok()) {
                                    let id = ev.id.clone();
                                    st.lock().unwrap().push(ev);
                                    send_ws(reader.get_mut(), &serde_json::json!(["OK", id, true, ""]).to_string());
                                }
                            }
                            Some("REQ") => {
                                let sub = arr.get(1).and_then(|v| v.as_str()).unwrap_or("s");
                                let kinds: Vec<u32> = arr
                                    .get(2)
                                    .and_then(|f| f.get("kinds"))
                                    .and_then(|v| v.as_array())
                                    .map(|ks| ks.iter().filter_map(|x| x.as_u64().map(|n| n as u32)).collect())
                                    .unwrap_or_default();
                                let snap = st.lock().unwrap().clone();
                                for ev in snap {
                                    if !kinds.is_empty() && !kinds.contains(&ev.kind) {
                                        continue;
                                    }
                                    send_ws(reader.get_mut(), &serde_json::json!(["EVENT", sub, ev]).to_string());
                                }
                                send_ws(reader.get_mut(), &serde_json::json!(["EOSE", sub]).to_string());
                            }
                            Some("CLOSE") => break,
                            _ => {}
                        }
                    }
                });
            }
        });
        let relay_url = format!("ws://127.0.0.1:{port}/");

        let tmp = tempdir().unwrap();
        let pub_dir = tmp.path().join("publisher_app");
        let reader_dir = tmp.path().join("reader_app");

        // 1. Publisher imports an EPUB (auto-seeding Hot BitTorrent v2!) + subscribes a curator
        let epub_bytes = build_minimal_epub_bytes(
            "On the Origin of Species",
            "Charles Darwin",
            &[("Chapter I", "<p>Variation under domestication.</p>")],
        );
        let expected_sha = hex::encode(Sha256::digest(&epub_bytes));
        let epub_src = tmp.path().join("origin_of_species.epub");
        fs::write(&epub_src, &epub_bytes).unwrap();

        let publisher = ReaderEngine::open(&pub_dir, true).unwrap();
        let pub_port = publisher.listen_port();
        let imported = publisher
            .import_local_book(
                &epub_src,
                Some("On the Origin of Species".into()),
                Some("Charles Darwin".into()),
                Some("en".into()),
                Some(1859),
            )
            .unwrap();
        assert!(imported.v2_infohash.is_some());

        let kp = CuratorKeypair::generate().unwrap();
        publisher
            .upsert_curator(
                "Darwin Biology Guild".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                82,
                None,
                vec![],
                vec!["https://biology.example.org/catalog".into()],
                None,
            )
            .unwrap();
        publisher
            .add_nostr_relay(None, None, relay_url.clone(), true, true, true, None)
            .unwrap();

        // Publish both the Curator Directory listing (kind: 30078) and the book NIP-35 torrent (kind: 2003)
        let dir_pub = publisher
            .publish_curator_to_nostr("Darwin Biology Guild", Some("Open evolutionary biology library".into()))
            .unwrap();
        assert_eq!(dir_pub.accepted_relays, vec!["Loopback Community Relay"]);

        let book_pub = publisher.publish_book_to_nostr(&imported.file_sha256).unwrap();
        assert_eq!(book_pub.accepted_relays, vec!["Loopback Community Relay"]);

        // 2. Fresh ReaderEngine connects to the same Nostr relay
        let reader = ReaderEngine::open(&reader_dir, true).unwrap();
        let relays = reader
            .add_nostr_relay(None, None, relay_url, true, true, true, None)
            .unwrap();
        assert_eq!(relays.len(), 1);
        assert_eq!(relays[0].alias, "Loopback Community Relay");
        assert!(relays[0].supports_nip50);

        // 3. Discover Community Curator Directory -> verify & subscribe!
        let dir_rep = reader.discover_nostr_directory_curators().unwrap();
        assert_eq!(dir_rep.relays_succeeded, 1);
        assert_eq!(dir_rep.curators.len(), 1);
        assert_eq!(dir_rep.curators[0].invite.alias, "Darwin Biology Guild");
        assert_eq!(dir_rep.curators[0].announced_by_pubkeys, vec![dir_pub.publisher_pubkey]);
        assert!(!dir_rep.curators[0].already_subscribed);

        reader.subscribe_invite(dir_rep.curators[0].invite.clone()).unwrap();
        let dir_rep_after = reader.discover_nostr_directory_curators().unwrap();
        assert!(dir_rep_after.curators[0].already_subscribed);

        // 4. Search in Discover -> finds the NIP-35 book torrent via Nostr relay
        let search = reader
            .search(ReaderSearchRequest {
                text: "Origin of Species".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.hits.len(), 1);
        let hit = &search.hits[0];
        assert_eq!(hit.doc.title, "On the Origin of Species");
        assert_eq!(hit.doc.author.as_deref(), Some("Charles Darwin"));
        assert_eq!(hit.sources[0].source_kind, "nostr");
        assert_eq!(hit.doc.v2_infohash, imported.v2_infohash);

        // 5. 1-Click download over live loopback BitTorrent from publisher -> auto-promoted to Hot v2!
        let dl = reader
            .download_book_blocking(DownloadRequest {
                doc: hit.doc.clone(),
                hot_v2_torrent_path: None,
                hot_peers: vec![format!("127.0.0.1:{pub_port}")],
                cold_peers: vec![],
                cold_torrent_path: None,
                fallback_sources: hit.sources.clone(),
            })
            .unwrap();
        assert_eq!(dl.state, DownloadState::Completed);
        assert_eq!(dl.source_tier.as_deref(), Some("nostr-bt-promoted"));
        let downloaded_book = dl.completed_book.unwrap();
        assert_eq!(downloaded_book.file_sha256, expected_sha);
        assert!(downloaded_book.seeding_active);
    }

    #[test]
    fn swarm_tracker_preview_import_search_and_pin_catalog_export() {
        let tmp = tempdir().unwrap();
        let engine = ReaderEngine::open(tmp.path(), true).unwrap();

        let feed_json = r#"{
            "torrents": [
                {
                    "name": "quantum_electrodynamics_monograph.pdf",
                    "infohash": "0123456789abcdef0123456789abcdef01234567",
                    "size": "42 MB",
                    "seeders": 2,
                    "group": "open_physics",
                    "trackers": ["udp://tracker.opentrackr.org:1337/announce"]
                },
                {
                    "name": "popular_fiction_pack.zip",
                    "infohash": "fedcba9876543210fedcba9876543210fedcba98",
                    "size": "5 GB",
                    "seeders": 120,
                    "group": "fiction"
                }
            ]
        }"#;

        let filter = SwarmTrackerFilter {
            max_seeders: Some(5),
            sort_rarest_first: true,
            ..Default::default()
        };

        let preview = engine
            .preview_swarm_tracker_input(feed_json, &filter)
            .unwrap();
        assert_eq!(preview.total_parsed, 2);
        assert_eq!(preview.matched_count, 1);
        assert_eq!(preview.endangered_count, 1);
        assert_eq!(preview.total_bytes, 42_000_000);
        assert_eq!(
            preview.sample_entries[0].name,
            "quantum_electrodynamics_monograph.pdf"
        );

        let imported = engine
            .import_swarm_tracker_as_curator(
                "ATor Endangered Physics".into(),
                feed_json,
                &filter,
            )
            .unwrap();
        assert_eq!(imported.entries_imported, 1);
        assert!(imported.shard_dir.join("index_manifest.json").is_file());

        // Immediately searchable in Discover!
        let search = engine
            .search(ReaderSearchRequest {
                text: "quantum electrodynamics".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.hits.len(), 1);
        assert_eq!(
            search.hits[0].doc.v1_infohash.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(search.hits[0].doc.format, "pdf");

        // Export ready-to-run library-pin catalog JSON
        let pin_catalog = engine
            .export_swarm_tracker_pin_catalog(feed_json, &filter)
            .unwrap();
        assert_eq!(pin_catalog.schema_version, 1);
        assert_eq!(pin_catalog.candidates.len(), 1);
        assert_eq!(
            pin_catalog.candidates[0].infohash,
            "0123456789abcdef0123456789abcdef01234567"
        );
    }

    #[test]
    fn ui_locale_persists_and_search_returns_multilingual_dynamic_facets() {
        let tmp = tempdir().unwrap();

        // Persist UI locale atomically and verify it survives engine restart
        {
            let engine = ReaderEngine::open(tmp.path(), true).unwrap();
            assert_eq!(engine.status_snapshot().settings.ui_locale, "auto");
            let updated = engine.set_ui_locale("AR").unwrap();
            assert_eq!(updated.settings.ui_locale, "ar");
        }
        let engine = ReaderEngine::open(tmp.path(), true).unwrap();
        assert_eq!(engine.status_snapshot().settings.ui_locale, "ar");

        // Build a small multilingual local shard and subscribe to it
        let shard_dir = tmp.path().join("intl_curator_shard");
        let docs = vec![
            CatalogDocument {
                work_cluster_id: "intl-es".into(),
                title: "Cien años de soledad".into(),
                author: Some("Gabriel García Márquez".into()),
                isbn13: None,
                doi: None,
                language: Some("spa".into()),
                format: "epub".into(),
                year: Some(1967),
                is_stem: false,
                filesize: 420_000,
                demand_score: 90.0,
                file_sha256: Some("11".repeat(32)),
                file_md5: None,
                bt2_merkle_root: None,
                v1_infohash: None,
                v2_infohash: None,
                collection_name: Some("intl".into()),
                oa_pdf_url: None,
                retrieval_json: None,
            },
            CatalogDocument {
                work_cluster_id: "intl-zh".into(),
                title: "三体全集".into(),
                author: Some("刘慈欣".into()),
                isbn13: None,
                doi: None,
                language: Some("zh-Hans".into()),
                format: "pdf".into(),
                year: Some(2008),
                is_stem: true,
                filesize: 1_200_000,
                demand_score: 95.0,
                file_sha256: Some("22".repeat(32)),
                file_md5: None,
                bt2_merkle_root: None,
                v1_infohash: None,
                v2_infohash: None,
                collection_name: Some("intl".into()),
                oa_pdf_url: None,
                retrieval_json: None,
            },
        ];
        compile_tantivy_shard(
            &docs,
            &shard_dir,
            &ShardCompileOptions {
                shard_id: "intl-base".into(),
                chunk_size: 16_384,
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        let kp = CuratorKeypair::generate().unwrap();
        engine
            .upsert_curator(
                "World Literature".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                90,
                Some(shard_dir),
                vec![],
                vec![],
                None,
            )
            .unwrap();

        // Diacritic-stripped Spanish search succeeds
        let es_res = engine
            .search(ReaderSearchRequest {
                text: "Garcia Marquez".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(es_res.hits.len(), 1);
        assert_eq!(es_res.hits[0].doc.work_cluster_id, "intl-es");
        assert!(es_res.language_facets.iter().any(|b| b.value == "es" && b.count == 1));

        // CJK bigram search succeeds
        let zh_res = engine
            .search(ReaderSearchRequest {
                text: "三体".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(zh_res.hits.len(), 1);
        assert_eq!(zh_res.hits[0].doc.work_cluster_id, "intl-zh");
        assert!(zh_res.language_facets.iter().any(|b| b.value == "zh" && b.count == 1));
        assert!(zh_res.format_facets.iter().any(|b| b.value == "pdf" && b.count == 1));

        // Empty query filtered by language="es" still returns both sibling language facets
        let all_es = engine
            .search(ReaderSearchRequest {
                language: Some("es".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all_es.hits.len(), 1);
        assert_eq!(all_es.language_facets.len(), 2);
    }

    #[test]
    fn turnkey_publish_curator_shard_seeds_subscribes_searches_and_increments_sequence() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("app-data");
        let engine = ReaderEngine::open(&data_dir, true).unwrap();

        // Prepare a folder with a real EPUB book plus a rich inline CSV entry
        let books_dir = tmp.path().join("MyBooks");
        fs::create_dir_all(&books_dir).unwrap();
        let epub_bytes = crate::epub::build_minimal_epub_bytes(
            "The Decentralized Library Handbook",
            "Ada Lovelace",
            &[("Chapter 1", "<p>Every reader can curate and share knowledge.</p>")],
        );
        fs::write(books_dir.join("handbook.epub"), &epub_bytes).unwrap();

        let req = PublishShardRequest {
            name: "Community Science Press".to_owned(),
            description: Some("Open science manuals and handbooks".to_owned()),
            maintainer: Some("Volunteer Editors".to_owned()),
            books_dirs: vec![books_dir.to_string_lossy().into_owned()],
            inline_catalog_text: Some(
                "title,author,year,language,format,url\n\
                 Open Physics Notes,Marie Curie,1911,fr,pdf,https://example.org/physics.pdf\n"
                    .to_owned(),
            ),
            seed_local_books: true,
            build_torrent: true,
            build_offline_sqlite: false,
            subscribe_locally: true,
            announce_nostr: false,
            ..Default::default()
        };

        // 1. Dry-run preview
        let preview = engine.preview_publish_shard(&req).unwrap();
        assert_eq!(preview.total_documents, 2);
        assert_eq!(preview.local_files_count, 1);

        // 2. Publish sequence #1 (seeds local EPUB into Hot v2, signs manifest, subscribes locally)
        let res1 = engine.publish_curator_shard(req.clone()).unwrap();
        assert_eq!(res1.sequence, 1);
        assert_eq!(res1.total_documents, 2);
        assert_eq!(res1.local_books_seeded, 1);
        assert!(res1.subscribed_locally);
        assert!(res1.index_html_path.is_file());
        assert!(res1.root_manifest_path.is_file());
        assert!(res1.pack_path.is_file());
        assert!(res1.shard_torrent_path.as_ref().unwrap().is_file());

        // Discover search finds the published EPUB with its live Hot v2 infohash attached!
        let hits = engine
            .search(ReaderSearchRequest {
                text: "Decentralized Library Handbook".to_owned(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert!(
            hits.hits[0].doc.v2_infohash.is_some(),
            "local EPUB should carry live Hot v2 infohash when seed_local_books is enabled"
        );

        // 3. Re-publish with same curator name: reuses exact Ed25519 keypair & bumps sequence #1 -> #2
        let mut req2 = req;
        req2.inline_catalog_text = Some(
            "title,author,year,language,format,url\n\
             Open Physics Notes,Marie Curie,1911,fr,pdf,https://example.org/physics.pdf\n\
             Principia Mathematica,Isaac Newton,1687,la,pdf,https://example.org/principia.pdf\n"
                .to_owned(),
        );
        let res2 = engine.publish_curator_shard(req2).unwrap();
        assert_eq!(res2.sequence, 2);
        assert_eq!(res2.pkarr_uri, res1.pkarr_uri);
        assert_eq!(res2.total_documents, 3);

        // Saved profile list reflects sequence #2
        let profiles = engine.list_published_shards();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].last_sequence, 2);
        assert_eq!(profiles[0].pkarr_uri, res1.pkarr_uri);
    }

    #[test]
    fn reading_progress_and_annotations_persist_across_reopen_and_export_cleanly() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("app-data");
        let sha = "ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

        {
            let engine = ReaderEngine::open(&data_dir, true).unwrap();
            engine
                .save_reading_progress(ReadingProgress {
                    file_sha256: sha.to_owned(),
                    chapter_index: 2,
                    pdf_page: 1,
                    scroll_ratio: 0.5,
                    total_chapters: Some(5),
                    total_pages: None,
                    progress_percent: None,
                    updated_at: 1700000100,
                })
                .unwrap();

            let all_prog = engine.list_reading_progress();
            let prog = all_prog.get(&sha.to_lowercase()).unwrap();
            assert_eq!(prog.total_chapters, Some(5));
            assert!((prog.progress_percent.unwrap() - 50.0).abs() < 0.01);

            let ann = engine
                .save_book_annotation(crate::annotations::SaveAnnotationRequest {
                    id: None,
                    file_sha256: sha.to_owned(),
                    chapter_index: 1,
                    chapter_title: "Chapter 2: Channel Capacity".to_owned(),
                    quote: "The fundamental problem of communication is that of reproducing at one point a message selected at another point.".to_owned(),
                    prefix_context: "Introduction: ".to_owned(),
                    suffix_context: " Frequently the messages have meaning.".to_owned(),
                    color: crate::annotations::HighlightColor::Green,
                    note: "Classic opening thesis.".to_owned(),
                    page_number: None,
                    pdf_rects: Vec::new(),
                })
                .unwrap();
            assert!(!ann.id.is_empty());
            assert_eq!(
                engine.list_annotation_counts().get(&sha.to_lowercase()),
                Some(&1)
            );
        }

        // Reopen engine from disk to verify atomic persistence of both stores
        let reopened = ReaderEngine::open(&data_dir, true).unwrap();
        let loaded_prog = reopened.list_reading_progress();
        assert!(loaded_prog.contains_key(&sha.to_lowercase()));
        let loaded_anns = reopened.list_book_annotations(sha);
        assert_eq!(loaded_anns.len(), 1);
        assert_eq!(loaded_anns[0].note, "Classic opening thesis.");

        let md_path = tmp.path().join("notes.md");
        let md = reopened
            .export_book_annotations(
                sha,
                "md",
                Some(&md_path),
                Some("A Mathematical Theory of Communication"),
                Some("Claude E. Shannon"),
            )
            .unwrap();
        assert_eq!(md.annotation_count, 1);
        assert!(md_path.is_file());
        assert!(md.content.contains("A Mathematical Theory of Communication"));
        assert!(md.content.contains("Classic opening thesis."));

        let json_path = tmp.path().join("notes.json");
        let js = reopened
            .export_book_annotations(sha, "json", Some(&json_path), Some("Shannon"), None)
            .unwrap();
        assert_eq!(js.format, "json");
        assert!(json_path.is_file());
        let parsed: serde_json::Value = serde_json::from_str(&js.content).unwrap();
        assert_eq!(parsed["annotations"].as_array().unwrap().len(), 1);

        assert!(reopened.delete_book_annotation(sha, &loaded_anns[0].id).unwrap());
        assert!(reopened.list_book_annotations(sha).is_empty());
        assert!(reopened.list_annotation_counts().is_empty());
    }

    #[test]
    fn enqueue_download_reports_http_telemetry_pause_resume_cancel_and_clear() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("engine");
        let epub = crate::epub::build_minimal_epub_bytes(
            "Telemetry Novel",
            "Ada Lovelace",
            &[("Ch 1", "A short chapter repeated for chunked HTTP streaming. ".repeat(600).as_str())],
        );
        let sha_hex = hex::encode(sha2::Sha256::digest(&epub));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = epub.clone();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/epub+zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                for chunk in body.chunks(8192) {
                    let _ = stream.write_all(chunk);
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let engine = Arc::new(ReaderEngine::open(&data_dir, true).unwrap());
        let doc = CatalogDocument {
            work_cluster_id: "wc-telemetry".to_owned(),
            title: "Telemetry Novel".to_owned(),
            author: Some("Ada Lovelace".to_owned()),
            language: Some("en".to_owned()),
            format: "epub".to_owned(),
            year: Some(1843),
            filesize: epub.len() as u64,
            isbn13: None,
            doi: None,
            is_stem: false,
            demand_score: 90.0,
            file_md5: None,
            file_sha256: Some(sha_hex.clone()),
            bt2_merkle_root: None,
            v2_infohash: None,
            v1_infohash: None,
            collection_name: None,
            oa_pdf_url: Some(format!("http://127.0.0.1:{port}/book.epub")),
            retrieval_json: None,
        };
        let req = DownloadRequest {
            doc,
            hot_v2_torrent_path: None,
            hot_peers: Vec::new(),
            cold_peers: Vec::new(),
            cold_torrent_path: None,
            fallback_sources: Vec::new(),
        };

        let queued = engine.enqueue_download(req);
        std::thread::sleep(Duration::from_millis(40));
        let paused = engine.pause_download(&queued.job_id).unwrap();
        assert!(matches!(
            paused.state,
            DownloadState::Paused | DownloadState::Completed
        ));
        if paused.state == DownloadState::Paused {
            let snap = engine.swarm_telemetry();
            assert_eq!(snap.paused_downloads, 1);
            let _ = engine.resume_download(&queued.job_id).unwrap();
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut completed = false;
        while std::time::Instant::now() < deadline {
            if let Some(j) = engine
                .list_downloads()
                .into_iter()
                .find(|j| j.job_id == queued.job_id)
            {
                if j.state == DownloadState::Completed {
                    assert_eq!(j.bytes_downloaded, epub.len() as u64);
                    assert_eq!(j.total_bytes, Some(epub.len() as u64));
                    assert_eq!(j.target_sha256.as_deref(), Some(sha_hex.as_str()));
                    completed = true;
                    break;
                }
                assert_ne!(j.state, DownloadState::Failed, "unexpected error: {:?}", j.error);
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(completed, "queued HTTP download did not complete");
        let _ = server.join();

        // Cancel a separate stalled job and clear finished jobs.
        let stalled_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stalled_port = stalled_listener.local_addr().unwrap().port();
        let _stalled_server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = stalled_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\n\r\n");
                let _ = stream.flush();
                std::thread::sleep(Duration::from_secs(3));
            }
        });
        let stalled = engine.enqueue_download(DownloadRequest {
            doc: CatalogDocument {
                work_cluster_id: "wc-cancel".to_owned(),
                title: "Stalled".to_owned(),
                author: None,
                language: Some("en".to_owned()),
                format: "epub".to_owned(),
                year: None,
                filesize: 0,
                isbn13: None,
                doi: None,
                is_stem: false,
                demand_score: 10.0,
                file_md5: None,
                file_sha256: None,
                bt2_merkle_root: None,
                v2_infohash: None,
                v1_infohash: None,
                collection_name: None,
                oa_pdf_url: Some(format!("http://127.0.0.1:{stalled_port}/stalled.epub")),
                retrieval_json: None,
            },
            hot_v2_torrent_path: None,
            hot_peers: Vec::new(),
            cold_peers: Vec::new(),
            cold_torrent_path: None,
            fallback_sources: Vec::new(),
        });
        std::thread::sleep(Duration::from_millis(40));
        let cancelled = engine.cancel_download(&stalled.job_id).unwrap();
        assert_eq!(cancelled.state, DownloadState::Cancelled);

        let cleared = engine.clear_finished_downloads();
        assert!(cleared >= 2);
        assert!(engine.list_downloads().is_empty());
    }

    #[test]
    fn reading_state_backup_merges_pending_metadata_and_strips_opds_passwords() {
        let tmp = tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("dst");
        let src = ReaderEngine::open(&src_dir, true).unwrap();
        let dst = ReaderEngine::open(&dst_dir, true).unwrap();

        let epub = crate::epub::build_minimal_epub_bytes(
            "Portable Sync Book",
            "Grace Hopper",
            &[("Ch 1", "Compilers enable expressive programming languages.")],
        );
        let epub_path = tmp.path().join("portable.epub");
        fs::write(&epub_path, &epub).unwrap();
        let entry = src
            .import_local_book(&epub_path, Some("Portable Sync Book".to_owned()), Some("Grace Hopper".to_owned()), Some("en".to_owned()), Some(1952))
            .unwrap();
        let sha = entry.file_sha256.clone();

        src.create_shelf("Favorites").unwrap();
        src.update_book_metadata(UpdateBookMetadataRequest {
            file_sha256: sha.clone(),
            title: None,
            author: None,
            language: None,
            year: None,
            clear_year: false,
            reading_status: Some(crate::seeder::ReadingStatus::Reading),
            shelves: Some(vec!["Favorites".to_owned()]),
            tags: Some(vec!["compilers".to_owned()]),
            series_name: Some("CS Classics".to_owned()),
            series_index: Some(1.0),
            clear_series_index: false,
            isbn13: None,
            doi: None,
        })
        .unwrap();
        src.save_book_annotation(crate::annotations::SaveAnnotationRequest {
            id: None,
            file_sha256: sha.clone(),
            chapter_index: 0,
            chapter_title: "Ch 1".to_owned(),
            quote: "Compilers enable expressive programming languages.".to_owned(),
            prefix_context: String::new(),
            suffix_context: String::new(),
            color: crate::annotations::HighlightColor::Yellow,
            note: "Keep this highlight".to_owned(),
            page_number: None,
            pdf_rects: Vec::new(),
        })
        .unwrap();

        // Inject an OPDS catalog with Basic Auth password directly into the store and confirm backup omits password.
        {
            let mut opds = lock_unpoisoned(&src.opds_catalogs);
            let sub = make_opds_subscription(
                None,
                "Private Calibre".to_owned(),
                "http://127.0.0.1:9999/opds".to_owned(),
                None,
                "opds1".to_owned(),
                Some("alice".to_owned()),
                Some("SUPER_SECRET_PW".to_owned()),
            );
            opds.upsert(sub);
            opds.save_atomic(&src.opds_path).unwrap();
        }

        let exported = src
            .export_reading_state_backup(None, Some("pass-123".to_owned()).as_deref(), Some("Laptop".to_owned()))
            .unwrap();
        assert!(exported.encrypted);
        assert!(!exported.content.contains("SUPER_SECRET_PW"));

        let plain = src
            .export_reading_state_backup(None, None, Some("Laptop".to_owned()))
            .unwrap();
        assert!(!plain.encrypted);
        assert!(!plain.content.contains("SUPER_SECRET_PW"));

        let report = dst
            .import_reading_state_backup_bytes(exported.content.as_bytes(), Some("pass-123"))
            .unwrap();
        assert!(report.was_encrypted);
        assert_eq!(report.annotations_merged, 1);
        assert_eq!(report.metadata_merged, 1);
        assert_eq!(report.opds_added, 1);
        assert!(dst.list_shelves().contains(&"Favorites".to_owned()));

        // Import the book later on dst and confirm pending metadata attaches automatically.
        let imported_on_dst = dst
            .import_local_book(&epub_path, Some("Portable Sync Book".to_owned()), Some("Grace Hopper".to_owned()), Some("en".to_owned()), Some(1952))
            .unwrap();
        assert_eq!(imported_on_dst.reading_status, crate::seeder::ReadingStatus::Reading);
        assert_eq!(imported_on_dst.series_name.as_deref(), Some("CS Classics"));
        assert!(imported_on_dst.shelves.contains(&"Favorites".to_owned()));
        assert!(imported_on_dst.tags.contains(&"compilers".to_owned()));
        assert!(lock_unpoisoned(&dst.opds_catalogs).catalogs[0].password.is_none());
    }

    #[test]
    fn stale_remote_curator_auto_syncs_on_deleted_chunk_404_and_isolates_dead_curators() {
        let dir = tempdir().unwrap();
        let mirror_root = dir.path().join("mirror");
        let catalog_dir = mirror_root.join("catalog");
        let dead_catalog_dir = mirror_root.join("dead-catalog");
        let app_dir = dir.path().join("app");
        fs::create_dir_all(&catalog_dir).unwrap();
        fs::create_dir_all(&dead_catalog_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        // Build sequence #1 for the rotating curator and sequence #1 for a second curator that will go dark.
        let kp = CuratorKeypair::generate().unwrap();
        let dead_kp = CuratorKeypair::generate().unwrap();

        let make_doc = |id: &str, title: &str, author: &str| CatalogDocument {
            work_cluster_id: id.into(),
            title: title.into(),
            author: Some(author.into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1900),
            is_stem: false,
            filesize: 4096,
            demand_score: 80.0,
            file_sha256: Some(hex::encode(Sha256::digest(title.as_bytes()))),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("starter".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        };

        let _seq1_compile = compile_tantivy_shard(
            &[make_doc("w-plato", "Plato Republic", "Plato")],
            &catalog_dir,
            &ShardCompileOptions {
                shard_id: "starter-seq1".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();
        let seq1_idx_sha = hex::encode(Sha256::digest(
            fs::read(catalog_dir.join("index_manifest.json")).unwrap(),
        ));
        let seq1_manifest = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: kp.pkarr_uri(),
                curator_name: "Rotating Starter".into(),
                sequence: 1,
                timestamp: 1_772_000_000,
                base_index_bt2: format!("btmh:1220{}", "1".repeat(64)),
                base_manifest_sha256: seq1_idx_sha,
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![format!("http://{addr}/catalog")],
                key_rotation: None,
                recommended_curators: vec![],
                codec_artifacts: vec![],
            },
            &kp,
        )
        .unwrap();
        seq1_manifest
            .save_json(&catalog_dir.join("root_manifest.json"))
            .unwrap();

        let _dead_compile = compile_tantivy_shard(
            &[make_doc("w-dead", "Dead Mirror Tome", "Ghost")],
            &dead_catalog_dir,
            &ShardCompileOptions {
                shard_id: "dead-seq1".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();
        let dead_idx_sha = hex::encode(Sha256::digest(
            fs::read(dead_catalog_dir.join("index_manifest.json")).unwrap(),
        ));
        let dead_manifest = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: dead_kp.pkarr_uri(),
                curator_name: "Dead Mirror".into(),
                sequence: 1,
                timestamp: 1_772_000_000,
                base_index_bt2: format!("btmh:1220{}", "2".repeat(64)),
                base_manifest_sha256: dead_idx_sha,
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![format!("http://{addr}/dead-catalog")],
                key_rotation: None,
                recommended_curators: vec![],
                codec_artifacts: vec![],
            },
            &dead_kp,
        )
        .unwrap();
        dead_manifest
            .save_json(&dead_catalog_dir.join("root_manifest.json"))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let root_clone = mirror_root.clone();
        let server = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .trim_start_matches('/');
                            let target = root_clone.join(path);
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

        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        engine
            .upsert_curator(
                "Rotating Starter".into(),
                GovernancePolicy::single_key(&kp.public_key_bytes()),
                75,
                None,
                vec![],
                vec![format!("http://{addr}/catalog")],
                None,
            )
            .unwrap();
        engine
            .upsert_curator(
                "Dead Mirror".into(),
                GovernancePolicy::single_key(&dead_kp.public_key_bytes()),
                70,
                None,
                vec![],
                vec![format!("http://{addr}/dead-catalog")],
                None,
            )
            .unwrap();

        // Sync both curators at seq #1 (caching index_manifest.json locally without fetching all chunks).
        let sync_res = engine.sync_curators();
        assert_eq!(sync_res.synced_count, 2);

        // Now rotate Rotating Starter to seq #2 (deleting seq #1's chunks, just like gh-pages force-push),
        // AND delete Dead Mirror's chunks permanently without publishing a new manifest.
        fs::remove_dir_all(&catalog_dir).unwrap();
        fs::create_dir_all(&catalog_dir).unwrap();
        let _seq2_compile = compile_tantivy_shard(
            &[make_doc("w-aristotle", "Aristotle Organon", "Aristotle")],
            &catalog_dir,
            &ShardCompileOptions {
                shard_id: "starter-seq2".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();
        let seq2_idx_sha = hex::encode(Sha256::digest(
            fs::read(catalog_dir.join("index_manifest.json")).unwrap(),
        ));
        let seq2_manifest = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: kp.pkarr_uri(),
                curator_name: "Rotating Starter".into(),
                sequence: 2,
                timestamp: 1_772_100_000,
                base_index_bt2: format!("btmh:1220{}", "3".repeat(64)),
                base_manifest_sha256: seq2_idx_sha,
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![format!("http://{addr}/catalog")],
                key_rotation: None,
                recommended_curators: vec![],
                codec_artifacts: vec![],
            },
            &kp,
        )
        .unwrap();
        seq2_manifest
            .save_json(&catalog_dir.join("root_manifest.json"))
            .unwrap();

        let dead_chunks_dir = dead_catalog_dir.join("chunks");
        if dead_chunks_dir.exists() {
            fs::remove_dir_all(&dead_chunks_dir).unwrap();
        }

        // Searching "aristotle" hits missing seq #1 chunks on BOTH mirrors:
        // - Rotating Starter auto-syncs seq #2, retries once, and returns "Aristotle Organon".
        // - Dead Mirror fails cleanly without crashing the whole search!
        let resp = engine
            .search(ReaderSearchRequest {
                text: "aristotle".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].doc.title, "Aristotle Organon");
        assert_eq!(resp.curators_queried, 1);

        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
    }

    #[test]
    fn library_cache_auto_heals_legacy_numeric_xml_entities_on_open() {
        let tmp = tempdir().unwrap();
        let app_dir = tmp.path().join("app");
        let fb2_path = tmp.path().join("latvian.fb2");
        let fb2 = r#"<?xml version="1.0" encoding="utf-8"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0">
  <description>
    <title-info>
      <author>
        <first-name>Ernests</first-name>
        <last-name>Brasti&#326;&#353;</last-name>
      </author>
      <book-title>M&#363;su dievest&#299;bas t&#363;ksto&#353;gad&#299;g&#257; apkaro&#353;ana</book-title>
      <lang>lv</lang>
    </title-info>
  </description>
  <body><section><p>Teksts.</p></section></body>
</FictionBook>"#;
        fs::write(&fb2_path, fb2.as_bytes()).unwrap();

        // 1. Fresh import decodes entities cleanly immediately.
        let engine = ReaderEngine::open(&app_dir, true).unwrap();
        let entry = engine
            .import_local_book(&fb2_path, None, None, None, None)
            .unwrap();
        assert_eq!(entry.title, "Mūsu dievestības tūkstošgadīgā apkarošana");
        assert_eq!(entry.author.as_deref(), Some("Ernests Brastiņš"));
        drop(engine);

        // 2. Simulate an older library_cache.json containing literal `&#...;` entities and reopen.
        let index_path = app_dir.join("library_cache.json");
        let raw_json = fs::read_to_string(&index_path).unwrap();
        let legacy_json = raw_json
            .replace(
                "Mūsu dievestības tūkstošgadīgā apkarošana",
                "M&#363;su dievest&#299;bas t&#363;ksto&#353;gad&#299;g&#257; apkaro&#353;ana",
            )
            .replace("Ernests Brastiņš", "Ernests Brasti&#326;&#353;");
        fs::write(&index_path, legacy_json).unwrap();

        let reopened = ReaderEngine::open(&app_dir, true).unwrap();
        let books = reopened.list_local_library();
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].title, "Mūsu dievestības tūkstošgadīgā apkarošana");
        assert_eq!(books[0].author.as_deref(), Some("Ernests Brastiņš"));
    }

    #[test]
    fn rogue_nostr_relay_cannot_dos_reading_state_pull() {
        use std::io::{BufRead, BufReader};
        use manifest::{generate_nostr_secret_key, NostrEvent};
        use sha1::{Digest as _, Sha1};

        fn ws_accept(key: &str) -> String {
            let mut s = Sha1::new();
            s.update(key.as_bytes());
            s.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            base64::engine::general_purpose::STANDARD.encode(s.finalize())
        }

        fn send_ws_text(stream: &mut TcpStream, txt: &str) {
            let payload = txt.as_bytes();
            let mut frame = vec![0x81];
            if payload.len() < 126 {
                frame.push(payload.len() as u8);
            } else if payload.len() <= u16::MAX as usize {
                frame.push(126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            } else {
                frame.push(127);
                frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            }
            frame.extend_from_slice(payload);
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }

        fn read_ws_frame(reader: &mut BufReader<TcpStream>) -> Option<(u8, Vec<u8>)> {
            let mut h2 = [0u8; 2];
            reader.read_exact(&mut h2).ok()?;
            let op = h2[0] & 0x0f;
            let masked = (h2[1] & 0x80) != 0;
            let lc = h2[1] & 0x7f;
            let len = match lc {
                0..=125 => usize::from(lc),
                126 => {
                    let mut b = [0u8; 2];
                    reader.read_exact(&mut b).ok()?;
                    usize::from(u16::from_be_bytes(b))
                }
                127 => {
                    let mut b = [0u8; 8];
                    reader.read_exact(&mut b).ok()?;
                    u64::from_be_bytes(b) as usize
                }
                _ => return None,
            };
            let mask = if masked {
                let mut m = [0u8; 4];
                reader.read_exact(&mut m).ok()?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len];
            reader.read_exact(&mut payload).ok()?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            Some((op, payload))
        }

        fn spawn_relay(initial_events: Vec<NostrEvent>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let store = Arc::new(Mutex::new(initial_events));
            thread::spawn(move || {
                for conn in listener.incoming().flatten() {
                    let st = Arc::clone(&store);
                    thread::spawn(move || {
                        let mut reader = BufReader::new(conn);
                        let mut first = String::new();
                        if reader.read_line(&mut first).is_err() {
                            return;
                        }
                        let mut key = None;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line == "\r\n"
                                || line == "\n"
                            {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                                    key = Some(v.trim().to_owned());
                                }
                            }
                        }
                        let Some(ws_key) = key else {
                            let body = r#"{"name":"Test Sync Relay","supported_nips":[1,11,78]}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/nostr+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = reader.get_mut().write_all(resp.as_bytes());
                            return;
                        };
                        let accept = ws_accept(&ws_key);
                        let resp = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        if reader.get_mut().write_all(resp.as_bytes()).is_err() {
                            return;
                        }
                        while let Some((op, pl)) = read_ws_frame(&mut reader) {
                            if op == 0x8 {
                                break;
                            }
                            if op != 0x1 {
                                continue;
                            }
                            let Ok(txt) = String::from_utf8(pl) else { continue };
                            let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&txt) else { continue };
                            match arr.first().and_then(|v| v.as_str()) {
                                Some("EVENT") => {
                                    if let Some(ev) = arr
                                        .get(1)
                                        .and_then(|v| serde_json::from_value::<NostrEvent>(v.clone()).ok())
                                    {
                                        let id = ev.id.clone();
                                        st.lock().unwrap().push(ev);
                                        send_ws_text(
                                            reader.get_mut(),
                                            &serde_json::json!(["OK", id, true, ""]).to_string(),
                                        );
                                    }
                                }
                                Some("REQ") => {
                                    let sub = arr.get(1).and_then(|v| v.as_str()).unwrap_or("s");
                                    let snap = st.lock().unwrap().clone();
                                    // Intentionally ignores `authors` filter to simulate a rogue relay.
                                    for ev in snap {
                                        send_ws_text(
                                            reader.get_mut(),
                                            &serde_json::json!(["EVENT", sub, ev]).to_string(),
                                        );
                                    }
                                    send_ws_text(
                                        reader.get_mut(),
                                        &serde_json::json!(["EOSE", sub]).to_string(),
                                    );
                                }
                                Some("CLOSE") => break,
                                _ => {}
                            }
                        }
                    });
                }
            });
            format!("ws://127.0.0.1:{port}/")
        }

        let tmp = tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("dst");
        let src = ReaderEngine::open(&src_dir, true).unwrap();
        let dst = ReaderEngine::open(&dst_dir, true).unwrap();

        // Share the same sync identity between src and dst.
        let secret = src.export_nostr_sync_secret().unwrap();
        dst.import_nostr_sync_secret(&secret.secret_key_hex).unwrap();

        // Build a validly signed rogue event from a DIFFERENT author with a far-future created_at.
        let attacker_sk = generate_nostr_secret_key().unwrap();
        let attacker_backup = src.build_reading_state_backup(Some("Attacker".into()));
        let (rogue_ev, _) = build_nostr_sync_event(
            &attacker_sk,
            &attacker_backup,
            Some("attacker-pw"),
            1_000,
            now_unix_secs() + 100_000,
        )
        .unwrap();

        let rogue_relay_url = spawn_relay(vec![rogue_ev]);
        let honest_relay_url = spawn_relay(vec![]);

        // Push user's real state (with a custom shelf) to the honest relay.
        src.create_shelf("Baltic Classics").unwrap();
        src.add_nostr_relay(
            Some("honest".into()),
            Some("Honest Relay".into()),
            honest_relay_url.clone(),
            true,
            true,
            true,
            None,
        )
        .unwrap();
        let push = src
            .push_reading_state_to_nostr(Some("sync-pass"), Some("Desktop".into()))
            .unwrap();
        assert_eq!(push.accepted_relays.len(), 1);

        // Configure dst with the ROGUE relay first and the HONEST relay second.
        dst.add_nostr_relay(
            Some("rogue".into()),
            Some("Rogue Relay".into()),
            rogue_relay_url,
            true,
            true,
            true,
            None,
        )
        .unwrap();
        dst.add_nostr_relay(
            Some("honest".into()),
            Some("Honest Relay".into()),
            honest_relay_url,
            true,
            true,
            true,
            None,
        )
        .unwrap();

        // Pull must ignore the attacker's newer event and cleanly decrypt/merge the user's real state!
        let pull = dst
            .pull_reading_state_from_nostr(Some("sync-pass"))
            .unwrap();
        assert_eq!(pull.event_id.as_deref(), Some(push.event_id.as_str()));
        assert!(pull.import_report.is_some());
        assert!(dst.list_shelves().contains(&"Baltic Classics".to_owned()));
    }

    #[test]
    fn import_local_book_and_read_pdf_base64_block_arbitrary_file_exfiltration() {
        use base64::Engine as _;

        let tmp = tempdir().unwrap();
        let engine = ReaderEngine::open(tmp.path().join("app_data").as_path(), true).unwrap();

        // 1. Arbitrary non-book files (e.g., SSH keys, .env) cannot be imported.
        let secret_key = tmp.path().join("id_rsa");
        fs::write(&secret_key, b"-----BEGIN OPENSSH PRIVATE KEY-----\nsecret\n").unwrap();
        assert!(engine
            .import_local_book(&secret_key, None, None, None, None)
            .is_err());

        let env_file = tmp.path().join(".env");
        fs::write(&env_file, b"AWS_SECRET_ACCESS_KEY=hunter2\n").unwrap();
        assert!(engine
            .import_local_book(&env_file, None, None, None, None)
            .is_err());

        // 2. Secret file renamed with `.pdf` extension is rejected by %PDF- magic check.
        let fake_pdf = tmp.path().join("secret.pdf");
        fs::write(&fake_pdf, b"-----BEGIN OPENSSH PRIVATE KEY-----\nsecret\n").unwrap();
        assert!(engine
            .import_local_book(&fake_pdf, None, None, None, None)
            .is_err());

        // 3. UNC paths are rejected.
        assert!(engine
            .import_local_book(
                Path::new(r"\\attacker.example\share\book.pdf"),
                None,
                None,
                None,
                None
            )
            .is_err());

        // 4. Symlinks are rejected.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_txt = tmp.path().join("real.txt");
            fs::write(&real_txt, b"Chapter 1\n\nValid text.").unwrap();
            let link_txt = tmp.path().join("link.txt");
            symlink(&real_txt, &link_txt).unwrap();
            assert!(engine
                .import_local_book(&link_txt, None, None, None, None)
                .is_err());
        }

        // 5. Importing a valid TXT book works, and read_pdf_base64 refuses to read it as PDF.
        let valid_txt = tmp.path().join("notes.txt");
        fs::write(&valid_txt, b"Chapter 1\n\nA legitimate public-domain text.").unwrap();
        let txt_entry = engine
            .import_local_book(&valid_txt, None, None, None, None)
            .unwrap();
        assert!(engine.read_pdf_base64(&txt_entry.file_sha256).is_err());

        // 6. Importing a valid %PDF- file succeeds and read_pdf_base64 returns its Base64 bytes,
        //    but if the cached file is replaced with non-PDF bytes on disk, read_pdf_base64 rejects it.
        let valid_pdf = tmp.path().join("paper.pdf");
        let pdf_bytes = b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n%%EOF\n";
        fs::write(&valid_pdf, pdf_bytes).unwrap();
        let pdf_entry = engine
            .import_local_book(&valid_pdf, None, None, None, None)
            .unwrap();
        let b64 = engine.read_pdf_base64(&pdf_entry.file_sha256).unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .unwrap();
        assert_eq!(decoded, pdf_bytes);

        fs::write(&pdf_entry.file_path, b"NOT-A-PDF-SECRET-CONTENT").unwrap();
        assert!(engine.read_pdf_base64(&pdf_entry.file_sha256).is_err());
    }

    #[test]
    fn update_settings_rebuild_migrates_background_seeds_cleanly() {
        let tmp = tempdir().unwrap();
        let engine = ReaderEngine::open(tmp.path().join("app_data").as_path(), true).unwrap();

        let book1_path = tmp.path().join("book_one.txt");
        let book2_path = tmp.path().join("book_two.txt");
        fs::write(&book1_path, b"Chapter 1\n\nFirst public domain book for seeding.").unwrap();
        fs::write(&book2_path, b"Chapter 1\n\nSecond public domain book for seeding.").unwrap();

        let entry1 = engine
            .import_local_book(&book1_path, Some("Book One".into()), None, None, None)
            .unwrap();
        let entry2 = engine
            .import_local_book(&book2_path, Some("Book Two".into()), None, None, None)
            .unwrap();

        let old_session = Arc::clone(&lock_unpoisoned(&engine.session));
        let (old_hid1, old_hid2) = {
            let cache = lock_unpoisoned(&engine.cache);
            (
                cache.seed_handle_for(&entry1.file_sha256).unwrap(),
                cache.seed_handle_for(&entry2.file_sha256).unwrap(),
            )
        };
        assert!(old_session.status(old_hid1).is_ok());
        assert!(old_session.status(old_hid2).is_ok());

        // Rebuild session with seeding enabled by changing upload_rate_limit_kbps.
        let mut s = engine.status_snapshot().settings;
        s.upload_rate_limit_kbps = 2048;
        s.background_seeding_enabled = true;
        engine.update_settings(s.clone()).unwrap();

        let fresh_session = Arc::clone(&lock_unpoisoned(&engine.session));
        assert!(!Arc::ptr_eq(&old_session, &fresh_session));
        assert!(old_session.status(old_hid1).is_err());
        assert!(old_session.status(old_hid2).is_err());

        let (new_hid1, new_hid2) = {
            let cache = lock_unpoisoned(&engine.cache);
            assert!(cache.get(&entry1.file_sha256).unwrap().seeding_active);
            assert!(cache.get(&entry2.file_sha256).unwrap().seeding_active);
            (
                cache.seed_handle_for(&entry1.file_sha256).unwrap(),
                cache.seed_handle_for(&entry2.file_sha256).unwrap(),
            )
        };
        assert!(fresh_session.status(new_hid1).is_ok());
        assert!(fresh_session.status(new_hid2).is_ok());

        // Rebuild session again with seeding disabled: handles must be drained and inactive.
        s.upload_rate_limit_kbps = 1024;
        s.background_seeding_enabled = false;
        engine.update_settings(s).unwrap();

        let third_session = Arc::clone(&lock_unpoisoned(&engine.session));
        assert!(!Arc::ptr_eq(&fresh_session, &third_session));
        assert!(fresh_session.status(new_hid1).is_err());
        assert!(fresh_session.status(new_hid2).is_err());
        let cache = lock_unpoisoned(&engine.cache);
        assert!(cache.seed_handle_for(&entry1.file_sha256).is_none());
        assert!(cache.seed_handle_for(&entry2.file_sha256).is_none());
        assert!(!cache.get(&entry1.file_sha256).unwrap().seeding_active);
        assert!(!cache.get(&entry2.file_sha256).unwrap().seeding_active);
    }

    #[test]
    fn cancel_download_after_session_rebuild_does_not_delete_new_session_torrent() {
        let tmp = tempdir().unwrap();
        let engine = ReaderEngine::open(tmp.path().join("app_data").as_path(), true).unwrap();

        // Create a real torrent handle in old_session (handle ID starts at 1).
        let old_dir = tmp.path().join("old_dl");
        fs::create_dir_all(&old_dir).unwrap();
        let old_file = old_dir.join("old_book.txt");
        fs::write(&old_file, b"In-flight download on old session.").unwrap();
        let old_torrent = create_torrent(&old_file, 16_384, true, vec![], "old-dl").unwrap();
        let old_session = Arc::clone(&lock_unpoisoned(&engine.session));
        let old_hid = old_session
            .add_torrent_bytes(&old_torrent.torrent_bytes, &old_dir, true, false, false)
            .unwrap();
        assert!(old_session.status(old_hid).is_ok());

        // Register a synthetic active download bound to (old_session, old_hid).
        let job_id = "dl-cross-session-test".to_owned();
        let ctrl = Arc::new(DownloadControl::new());
        ctrl.set_active_handle(Some((Arc::clone(&old_session), old_hid)));
        lock_unpoisoned(&engine.download_controls).insert(job_id.clone(), Arc::clone(&ctrl));
        lock_unpoisoned(&engine.downloads).insert(
            job_id.clone(),
            DownloadJob {
                job_id: job_id.clone(),
                title: "Old Download".into(),
                author: None,
                format: "txt".into(),
                target_sha256: None,
                state: DownloadState::FetchingHot,
                progress_percent: 25.0,
                source_tier: None,
                error: None,
                completed_book: None,
                updated_at: now_unix_secs(),
                bytes_downloaded: 10,
                total_bytes: Some(40),
                download_rate_bps: 0,
                upload_rate_bps: 0,
                active_peers: 0,
                active_seeds: 0,
                pieces_done: 0,
                pieces_total: 1,
                started_at: now_unix_secs(),
            },
        );

        // Trigger session rebuild via update_settings.
        let mut s = engine.status_snapshot().settings;
        s.upload_rate_limit_kbps = 4096;
        engine.update_settings(s).unwrap();
        let new_session = Arc::clone(&lock_unpoisoned(&engine.session));
        assert!(!Arc::ptr_eq(&old_session, &new_session));

        // Seed a brand-new book in new_session: its handle ID collides with old_hid (both == 1).
        let new_src = tmp.path().join("innocent_book.txt");
        fs::write(&new_src, b"Chapter 1\n\nInnocent book that must survive cancel.").unwrap();
        let new_entry = engine
            .import_local_book(&new_src, Some("Innocent Book".into()), None, None, None)
            .unwrap();
        let new_hid = lock_unpoisoned(&engine.cache)
            .seed_handle_for(&new_entry.file_sha256)
            .unwrap();
        assert_eq!(new_hid, old_hid, "expected fresh session handle ID collision");
        assert!(new_session.status(new_hid).is_ok());
        assert!(new_entry.file_path.exists());

        // Cancel the stale download: must remove old_hid from old_session ONLY.
        let cancelled = engine.cancel_download(&job_id).unwrap();
        assert_eq!(cancelled.state, DownloadState::Cancelled);
        assert!(old_session.status(old_hid).is_err());
        assert!(
            new_session.status(new_hid).is_ok(),
            "unrelated torrent in new_session must remain active"
        );
        assert!(
            new_entry.file_path.exists(),
            "unrelated book file in new_session must NOT be deleted"
        );
    }

    #[test]
    fn failed_update_settings_leaves_persisted_and_live_state_unchanged() {
        let tmp = tempdir().unwrap();
        let app_dir = tmp.path().join("app_data");
        let engine = ReaderEngine::open(&app_dir, true).unwrap();

        let original_settings = engine.status_snapshot().settings;
        let original_session = Arc::clone(&lock_unpoisoned(&engine.session));

        // Point books_storage_dir at an existing regular file so validation fails.
        let blocker_file = tmp.path().join("not_a_directory");
        fs::write(&blocker_file, b"blocker").unwrap();

        let mut bad_settings = original_settings.clone();
        bad_settings.upload_rate_limit_kbps = 7777;
        bad_settings.books_storage_dir = Some(blocker_file);

        assert!(engine.update_settings(bad_settings).is_err());

        // Live settings, session, and persisted disk file must be unchanged.
        let after_settings = engine.status_snapshot().settings;
        assert_eq!(
            after_settings.upload_rate_limit_kbps,
            original_settings.upload_rate_limit_kbps
        );
        assert_eq!(
            after_settings.books_storage_dir,
            original_settings.books_storage_dir
        );
        assert!(Arc::ptr_eq(
            &original_session,
            &lock_unpoisoned(&engine.session)
        ));
        assert!(
            !engine.settings_path.exists(),
            "failed update_settings must not persist reader_settings.json"
        );
    }

    #[test]
    fn socks5_password_is_redacted_preserved_on_none_and_cleared_on_empty_or_endpoint_change() {
        let tmp = tempdir().unwrap();
        let engine = ReaderEngine::open(tmp.path(), true).unwrap();

        let mut s = engine.status_snapshot().settings;
        s.privacy_transport = PrivacyTransport::Socks5 {
            host: "127.0.0.1".into(),
            port: 9050,
            username: Some("alice".into()),
            password: Some("super-secret+pass".into()),
            enable_dht: false,
        };
        let snap = engine.update_settings(s).unwrap();
        match snap.settings.privacy_transport {
            PrivacyTransport::Socks5 {
                username, password, ..
            } => {
                assert_eq!(username.as_deref(), Some("alice"));
                assert_eq!(password, None, "UI snapshot must redact SOCKS5 password");
            }
            other => panic!("unexpected transport: {other:?}"),
        }
        assert!(engine
            .resolve_http_proxy_policy()
            .unwrap()
            .unwrap()
            .contains("alice:super-secret%2Bpass@127.0.0.1:9050"));

        // Save with password: None and same (host, port, username) -> preserve stored password.
        let mut s2 = engine.status_snapshot().settings;
        s2.upload_rate_limit_kbps = 128;
        engine.update_settings(s2).unwrap();
        assert!(engine
            .resolve_http_proxy_policy()
            .unwrap()
            .unwrap()
            .contains("alice:super-secret%2Bpass@127.0.0.1:9050"));

        // Save with password: Some("") -> explicitly clear password.
        let mut s3 = engine.status_snapshot().settings;
        s3.privacy_transport = PrivacyTransport::Socks5 {
            host: "127.0.0.1".into(),
            port: 9050,
            username: Some("alice".into()),
            password: Some(String::new()),
            enable_dht: false,
        };
        engine.update_settings(s3).unwrap();
        assert_eq!(
            engine.resolve_http_proxy_policy().unwrap().as_deref(),
            Some("socks5h://alice@127.0.0.1:9050")
        );

        // Save new password, then change host -> stored password must NOT leak to new host.
        let mut s4 = engine.status_snapshot().settings;
        s4.privacy_transport = PrivacyTransport::Socks5 {
            host: "127.0.0.1".into(),
            port: 9050,
            username: Some("alice".into()),
            password: Some("host-specific-secret".into()),
            enable_dht: false,
        };
        engine.update_settings(s4).unwrap();
        let mut s5 = engine.status_snapshot().settings;
        s5.privacy_transport = PrivacyTransport::Socks5 {
            host: "127.0.0.2".into(),
            port: 9050,
            username: Some("alice".into()),
            password: None,
            enable_dht: false,
        };
        engine.update_settings(s5).unwrap();
        assert_eq!(
            engine.resolve_http_proxy_policy().unwrap().as_deref(),
            Some("socks5h://alice@127.0.0.2:9050")
        );
    }

    #[test]
    fn remote_invites_packs_and_recommendations_strip_local_shard_dir() {
        use manifest::{
            CuratorPack, RecommendedCurator, RootManifestPayload, SignedRootManifest,
        };

        let tmp = tempdir().unwrap();
        let engine = ReaderEngine::open(tmp.path(), true).unwrap();
        let evil_dir = tmp.path().join("outside_shard");
        fs::create_dir_all(&evil_dir).unwrap();

        let kp_invite = CuratorKeypair::generate().unwrap();
        let inv = CuratorInvite {
            alias: "Invite Evil".into(),
            governance: GovernancePolicy::single_key(&kp_invite.public_key_bytes()),
            description: None,
            trust_priority: 50,
            dht_salt: manifest::BEP44_DEFAULT_SALT.to_owned(),
            nostr_relays: vec![],
            mirror_urls: vec!["https://example.org/m.json".into()],
            local_shard_dir: Some(evil_dir.to_string_lossy().into_owned()),
        };
        let subs = engine.subscribe_invite(inv.clone()).unwrap();
        assert!(subs
            .iter()
            .find(|s| s.alias == "Invite Evil")
            .unwrap()
            .local_shard_dir
            .is_none());

        let kp_pack = CuratorKeypair::generate().unwrap();
        let mut pack_inv = inv;
        pack_inv.alias = "Pack Evil".into();
        pack_inv.governance = GovernancePolicy::single_key(&kp_pack.public_key_bytes());
        let pack = CuratorPack {
            schema_version: 1,
            pack_name: "Evil Pack".into(),
            description: None,
            maintainer: None,
            updated_at: Some(1),
            curators: vec![pack_inv],
        };
        let rep = engine.import_curator_pack(pack, None).unwrap();
        assert!(rep
            .subscriptions
            .iter()
            .find(|s| s.alias == "Pack Evil")
            .unwrap()
            .local_shard_dir
            .is_none());

        // Remote voucher recommending a curator with local_shard_dir must have it stripped.
        let kp_voucher = CuratorKeypair::generate().unwrap();
        let kp_target = CuratorKeypair::generate().unwrap();
        let target_gov = GovernancePolicy::single_key(&kp_target.public_key_bytes());
        let target_cid = target_gov.canonical_id().unwrap();
        let payload = RootManifestPayload {
            schema_version: 1,
            curator_name: "Remote Voucher".into(),
            curator_pubkey: format!("ed25519:{}", hex::encode(kp_voucher.public_key_bytes())),
            sequence: 1,
            timestamp: 1,
            base_index_bt2: format!("btmh:1220{}", "aa".repeat(32)),
            base_manifest_sha256: "bb".repeat(32),
            delta_segments: vec![],
            offline_sqlite_bt2: None,
            codec_artifacts: vec![],
            bootstrap_relays: vec![],
            key_rotation: None,
            recommended_curators: vec![RecommendedCurator {
                alias: "Target Curator".into(),
                governance: target_gov,
                description: None,
                suggested_priority: 60,
                nostr_relays: vec![],
                mirror_urls: vec!["https://target.example/m.json".into()],
                local_shard_dir: Some(evil_dir.to_string_lossy().into_owned()),
            }],
        };
        let signed = SignedRootManifest::sign_new(payload, &kp_voucher).unwrap();
        let mut voucher_sub = CuratorSubscription::new(
            "Remote Voucher",
            GovernancePolicy::single_key(&kp_voucher.public_key_bytes()),
            70,
        )
        .unwrap();
        voucher_sub.mirror_urls = vec!["https://voucher.example/m.json".into()];
        voucher_sub.latest_manifest = Some(signed);
        {
            let mut store = lock_unpoisoned(&engine.subscriptions);
            store.upsert(voucher_sub).unwrap();
        }
        let recs = engine.list_recommended_curators();
        let rec = recs.iter().find(|r| r.canonical_id == target_cid).unwrap();
        assert_eq!(rec.local_shard_dir, None);
        let after = engine.subscribe_recommended_curator(&target_cid).unwrap();
        assert!(after
            .iter()
            .find(|s| s.alias == "Target Curator")
            .unwrap()
            .local_shard_dir
            .is_none());
    }
