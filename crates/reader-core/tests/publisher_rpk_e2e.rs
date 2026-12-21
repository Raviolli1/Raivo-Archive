//! End-to-end integration tests verifying Day-One `.rpk` Solid Pack publishing & streaming:
//!
//! 1. **Publisher Studio `.rpk` Distillation -> Static Range Mirror -> Brand-New ReaderEngine**:
//!    - Publishes a mixed folder of `.epub` books (including embedded PNG figures) and multi-edition
//!      `.rbk` books with `distill_rpk = true`, `rpk_use_zstd_dict = true`, `rpk_codec_id = "raivo-dict-en-prose-v1"`.
//!    - Verifies `RpkPublishSummary` (solid frames, intra-frame `EditionDelta`, Tier 2 figure
//!      deduplication, pinned `raivo-dict-en-prose-v1.zdict` in `root_manifest.json`, static site HTML).
//!    - Serves `site_dir` over a real HTTP/1.1 **`Range: bytes=start-end` (`206 Partial Content`)** server.
//!    - Subscribes a **brand-new empty `ReaderEngine`** via `raivo://subscribe?...`, syncs, searches,
//!      streams single books via **1-piece HTTP `Range:` slicing** (`rpk-http-range-promoted`),
//!      auto-fetches & SHA-256-verifies `raivo-dict-en-prose-v1.zdict`, renders HTML5 via
//!      `open_readable_book`, and hydrates Tier 2 PNG figures on demand via `fetch_tier2_asset`!
//!
//! 2. **Starter Catalog Compact Parquet `retrieval_json` -> 1-Piece HTTP `Range:` `.rpk` Slicing**:
//!    - Encodes `CatalogDocument.retrieval_json` in the exact compact JSON schema emitted by
//!      `index-compiler`'s `load_documents_from_parquet` (numeric `container_type: 3`, numeric
//!      `compression_flag: 3`, `piece_sha1_hex`, WITHOUT `oa_pdf_url` set), proving that
//!      `parse_retrieval_record` + curator mirror `<mirror>/packs/<file>.rpk` fallback + pinned
//!      Stage A `.zdict` auto-fetch work seamlessly on day one.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use canonical_ir::{
    encode_rbook, Block, BookMetadata, CanonicalBook, CanonicalChapter, Inline, ProvenanceRecord,
    StylePreset,
};
use container_index::zip::build_test_zip;
use container_index::{index_torrent, IndexOptions, TorrentMeta};
use corpus_pack::{
    build_rpk_file, train_immutable_domain_dictionary, ExternalCodecDict, RpkBuildOptions,
};
use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
use libtorrent_bridge::create_torrent;
use manifest::{
    format_bt2_uri, normalize_bt2_hash, parse_ed25519_pubkey, CodecArtifactPin, CodecKind,
    CuratorInvite, CuratorKeypair, GovernancePolicy, RootManifestPayload, SignedRootManifest,
    BEP44_DEFAULT_SALT, MANIFEST_SCHEMA_VERSION,
};
use reader_core::{
    DownloadRequest, DownloadState, PublishShardRequest, ReaderEngine, ReaderSearchRequest,
};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tantivy_p2p_vfs::{CatalogDocument, SearchSort};
use tempfile::tempdir;

/// Valid 1x1 red PNG used to test Tier 2 EPUB extraction, deduplication & on-demand hydration.
const TINY_PNG_A: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
    0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
    0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
    0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
    0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

#[derive(Debug, Clone)]
struct RecordedRequest {
    path: String,
    had_range: bool,
    status: u16,
    bytes_sent: usize,
}

/// Minimal HTTP/1.1 static server supporting RFC 9110 `Range: bytes=start-end` (`206 Partial Content`)
/// and recording every request for strict wire-level assertions.
struct RangeTestHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RangeTestHttpServer {
    fn start(root: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&requests);

        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let mut buf = [0u8; 8192];
                        if let Ok(n) = stream.read(&mut buf) {
                            if n == 0 {
                                continue;
                            }
                            let req_str = String::from_utf8_lossy(&buf[..n]);
                            let mut lines = req_str.lines();
                            let req_line = lines.next().unwrap_or("");
                            let raw_path = req_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .split('?')
                                .next()
                                .unwrap_or("/");
                            let mut range_hdr: Option<String> = None;
                            for line in lines {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("range") {
                                        range_hdr = Some(v.trim().to_owned());
                                    }
                                }
                            }

                            let rel = raw_path.trim_start_matches('/');
                            let target = root.join(rel);
                            if !target.is_file() {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                reqs_clone.lock().unwrap().push(RecordedRequest {
                                    path: raw_path.to_owned(),
                                    had_range: range_hdr.is_some(),
                                    status: 404,
                                    bytes_sent: 0,
                                });
                                continue;
                            }

                            let body = fs::read(&target).unwrap_or_default();
                            if let Some(ref rh) = range_hdr {
                                if let Some(spec) = rh.strip_prefix("bytes=") {
                                    if let Some((s_str, e_str)) = spec.split_once('-') {
                                        if let Ok(start) = s_str.trim().parse::<usize>() {
                                            let end_incl = e_str
                                                .trim()
                                                .parse::<usize>()
                                                .ok()
                                                .unwrap_or_else(|| body.len().saturating_sub(1))
                                                .min(body.len().saturating_sub(1));
                                            if start <= end_incl && start < body.len() {
                                                let slice = &body[start..=end_incl];
                                                let hdr = format!(
                                                    "HTTP/1.1 206 Partial Content\r\n\
                                                     Accept-Ranges: bytes\r\n\
                                                     Content-Range: bytes {}-{}/{}\r\n\
                                                     Content-Length: {}\r\n\
                                                     Connection: close\r\n\r\n",
                                                    start,
                                                    end_incl,
                                                    body.len(),
                                                    slice.len()
                                                );
                                                let _ = stream.write_all(hdr.as_bytes());
                                                let _ = stream.write_all(slice);
                                                reqs_clone.lock().unwrap().push(RecordedRequest {
                                                    path: raw_path.to_owned(),
                                                    had_range: true,
                                                    status: 206,
                                                    bytes_sent: slice.len(),
                                                });
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }

                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(&body);
                            reqs_clone.lock().unwrap().push(RecordedRequest {
                                path: raw_path.to_owned(),
                                had_range: range_hdr.is_some(),
                                status: 200,
                                bytes_sent: body.len(),
                            });
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(8));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            requests,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for RangeTestHttpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Builds a valid EPUB 3 file with substantial English prose (~28 KiB) and an optional embedded PNG.
fn build_rich_epub_with_optional_figure(
    title: &str,
    author: &str,
    topic_phrase: &str,
    embed_png: Option<&[u8]>,
) -> Vec<u8> {
    let container_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;

    let mut ch1_body = String::new();
    if embed_png.is_some() {
        ch1_body.push_str(
            r#"<figure><img src="images/diagram.png" alt="Archival Diagram"/><figcaption>Canonical Tier 2 Figure</figcaption></figure>"#,
        );
    }
    for i in 1..=90 {
        ch1_body.push_str(&format!(
            "<p>Paragraph {i}: {topic_phrase}. A decentralized archive endures when semantic text, \
             footnotes, mathematics, and deduplicated diagrams can be mirrored by any reader on consumer \
             hardware without single points of failure, opaque bloat, or fragile servers.</p>\n"
        ));
    }

    let mut ch2_body = String::new();
    for i in 1..=70 {
        ch2_body.push_str(&format!(
            "<p>Section {i}: Furthermore, {topic_phrase} demonstrates how shared domain dictionaries \
             and piece-aligned solid frames allow surgical single-piece streaming over both BitTorrent \
             and static HTTP Range mirrors with full cryptographic integrity verification.</p>\n"
        ));
    }

    let ch1_xhtml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter 1</title></head>
<body><h1>Chapter 1 — {title}</h1>{ch1_body}</body></html>"#
    );
    let ch2_xhtml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter 2</title></head>
<body><h1>Chapter 2 — Reflections on {title}</h1>{ch2_body}</body></html>"#
    );

    let img_manifest = if embed_png.is_some() {
        r#"<item id="fig1" href="images/diagram.png" media-type="image/png"/>"#
    } else {
        ""
    };
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="uid">urn:uuid:{title}</dc:identifier>
    <dc:title>{title}</dc:title>
    <dc:creator>{author}</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    {img_manifest}
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#
    );

    let mut entries: Vec<(&str, &[u8], bool)> = vec![
        ("mimetype", b"application/epub+zip", false),
        ("META-INF/container.xml", container_xml.as_bytes(), true),
        ("OEBPS/content.opf", opf.as_bytes(), true),
        ("OEBPS/ch1.xhtml", ch1_xhtml.as_bytes(), true),
        ("OEBPS/ch2.xhtml", ch2_xhtml.as_bytes(), true),
    ];
    if let Some(png) = embed_png {
        entries.push(("OEBPS/images/diagram.png", png, false));
    }
    build_test_zip(&entries)
}

fn make_canonical_edition(
    work_cluster_id: &str,
    title: &str,
    author: &str,
    edition_tag: &str,
    unique_marker: &str,
) -> CanonicalBook {
    let mut blocks = vec![Block::Heading {
        level: 1,
        id: Some("book1".into()),
        c: vec![Inline::Text {
            v: format!("{title} ({edition_tag})"),
        }],
    }];
    blocks.push(Block::Paragraph {
        c: vec![Inline::Text {
            v: format!("Edition signature: {unique_marker}."),
        }],
        align: None,
    });
    for i in 1..=80 {
        blocks.push(Block::Paragraph {
            c: vec![Inline::Text {
                v: format!(
                    "Meditation {i}: Concentrate every minute like a Roman on doing what is in front \
                     of you with precise and genuine seriousness, tenderly, willingly, with justice, \
                     and on freeing yourself from all other distractions while preserving clear thought."
                ),
            }],
            align: None,
        });
    }

    let mut book = CanonicalBook {
        schema_version: canonical_ir::RBOOK_SCHEMA_VERSION,
        work_cluster_id: work_cluster_id.to_owned(),
        edition_id: String::new(),
        metadata: BookMetadata {
            title: format!("{title} — {edition_tag}"),
            authors: vec![author.to_owned()],
            language: Some("en".to_owned()),
            year: Some(180),
            publisher: Some("Public Domain Classics".to_owned()),
            edition_label: Some(edition_tag.to_owned()),
            domain: Some("prose".to_owned()),
            is_stem: false,
            subjects: vec!["philosophy".to_owned()],
            ..Default::default()
        },
        style_preset: StylePreset::default(),
        style_overrides: vec![],
        provenance: ProvenanceRecord {
            source_format: "rbk".to_owned(),
            overall_confidence: 100,
            ..Default::default()
        },
        assets: Vec::new(),
        toc: Vec::new(),
        chapters: vec![CanonicalChapter {
            id: "book1".to_owned(),
            title: format!("Book I ({edition_tag})"),
            blocks,
        }],
        footnotes: BTreeMap::new(),
        facsimile_fallbacks: Vec::new(),
    };
    let _ = book.finalize_edition_id();
    book
}

#[test]
fn publisher_studio_rpk_distill_and_day_one_http_range_slice_e2e() {
    let tmp = tempdir().unwrap();
    let publisher_data = tmp.path().join("publisher_engine");
    let reader_data = tmp.path().join("day_one_reader_engine");
    let books_dir = tmp.path().join("books");
    let site_dir = tmp.path().join("published_site");
    fs::create_dir_all(&books_dir).unwrap();
    fs::create_dir_all(&site_dir).unwrap();

    // 1. Seed local folder with 4 rich EPUBs (2 sharing the exact same PNG figure for Tier 2 dedup!)
    //    plus 2 sibling `.rbk` editions sharing `work_cluster_id` to trigger intra-frame EditionDelta!
    let epub_specs = [
        (
            "walden_thoreau.epub",
            "Walden or Life in the Woods",
            "Henry David Thoreau",
            "Concord pond solitude and deliberate living",
            Some(TINY_PNG_A),
        ),
        (
            "self_reliance_emerson.epub",
            "Self Reliance and Essays",
            "Ralph Waldo Emerson",
            "Transcendental philosophy and individual intellect",
            Some(TINY_PNG_A),
        ),
        (
            "frankenstein_shelley.epub",
            "Frankenstein or the Modern Prometheus",
            "Mary Wollstonecraft Shelley",
            "Geneva natural philosophy and alpine reflections",
            None,
        ),
        (
            "pride_and_prejudice.epub",
            "Pride and Prejudice",
            "Jane Austen",
            "Hertfordshire estates and incisive social comedy",
            None,
        ),
    ];
    for (fname, title, author, topic, png) in epub_specs {
        let bytes = build_rich_epub_with_optional_figure(title, author, topic, png);
        fs::write(books_dir.join(fname), bytes).unwrap();
    }

    let ed1 = make_canonical_edition(
        "work:stoic-meditations",
        "Meditations",
        "Marcus Aurelius",
        "First Edition",
        "FIRST_EDITION_STOIC_MARKER",
    );
    let ed2 = make_canonical_edition(
        "work:stoic-meditations",
        "Meditations",
        "Marcus Aurelius",
        "Revised Annotated Edition",
        "REVISED_DELTA_EDITION_MARKER_2026",
    );
    fs::write(
        books_dir.join("meditations_ed1.rbk"),
        encode_rbook(&ed1).unwrap(),
    )
    .unwrap();
    fs::write(
        books_dir.join("meditations_ed2.rbk"),
        encode_rbook(&ed2).unwrap(),
    )
    .unwrap();

    // 2. Start Range-capable static HTTP mirror serving `site_dir` BEFORE publishing so the exact
    //    mirror URL is cryptographically signed into `root_manifest.json` and `index_manifest.json`.
    let mut server = RangeTestHttpServer::start(site_dir.clone());
    let mirror_url = format!("{}/catalog", server.base_url());

    // 3. Publish via Publisher Studio (`ReaderEngine::publish_curator_shard`) with `distill_rpk = true`
    let publisher_engine = ReaderEngine::open(&publisher_data, true).unwrap();
    let pub_req = PublishShardRequest {
        name: "Day One Canonical Classics".into(),
        description: Some("Public-domain classics distilled into piece-aligned .rpk solid packs".into()),
        maintainer: Some("Raivo Test Archivist".into()),
        mirror_url: Some(mirror_url.clone()),
        trust_priority: Some(80),
        books_dirs: vec![books_dir.to_string_lossy().into_owned()],
        distill_rpk: true,
        rpk_piece_size: Some(65_536),
        rpk_use_zstd_dict: true,
        rpk_codec_id: Some("raivo-dict-en-prose-v1".into()),
        rpk_enable_edition_deltas: true,
        rpk_max_books_per_frame: Some(4),
        build_torrent: false,
        build_offline_sqlite: false,
        subscribe_locally: false,
        announce_nostr: false,
        output_dir: Some(site_dir.to_string_lossy().into_owned()),
        ..Default::default()
    };

    let pub_res = publisher_engine.publish_curator_shard(pub_req).unwrap();
    let rpk_summary = pub_res
        .rpk_summary
        .as_ref()
        .expect("distill_rpk=true must produce RpkPublishSummary");
    assert_eq!(rpk_summary.packs_built, 1);
    assert_eq!(rpk_summary.books_packed, 6);
    assert!(
        rpk_summary.edition_deltas_coded >= 1,
        "expected sibling Meditations editions to trigger EditionDelta, got summary: {rpk_summary:?}"
    );
    assert!(
        rpk_summary.solid_frames_built >= 2,
        "expected >=2 solid frames with max_books_per_frame=4 and 6 books"
    );
    assert!(
        rpk_summary.tier2_unique_assets >= 1,
        "expected embedded EPUB PNG to be extracted into Tier 2 GlobalAssetPool"
    );
    assert!(
        rpk_summary.tier2_dedup_bytes_saved > 0,
        "expected duplicate PNG across Walden + Emerson to save Tier 2 dedup bytes"
    );
    assert_eq!(rpk_summary.pinned_codecs.len(), 1);
    assert_eq!(
        rpk_summary.pinned_codecs[0].codec_id,
        "raivo-dict-en-prose-v1"
    );
    assert_eq!(rpk_summary.pinned_codecs[0].codec, CodecKind::ZstdDict);

    // Verify signed root_manifest.json cryptographically embeds the pinned codec artifact.
    let signed_manifest: SignedRootManifest =
        serde_json::from_slice(&fs::read(&pub_res.root_manifest_path).unwrap()).unwrap();
    let pub_pk = parse_ed25519_pubkey(&pub_res.pkarr_uri).unwrap();
    signed_manifest
        .verify(&GovernancePolicy::single_key(&pub_pk), Some(1))
        .expect("signed root_manifest.json must verify");
    assert_eq!(signed_manifest.payload.codec_artifacts.len(), 1);
    assert_eq!(
        signed_manifest.payload.codec_artifacts[0].codec_id,
        "raivo-dict-en-prose-v1"
    );
    assert!(
        !signed_manifest.payload.codec_artifacts[0]
            .mirror_urls
            .is_empty(),
        "pinned codec must publish HTTP mirror URLs for zero-peer day-one bootstrap"
    );

    // Verify static site HTML surfaces the .rpk packs & pinned codec cleanly.
    let html = fs::read_to_string(&pub_res.index_html_path).unwrap();
    assert!(html.contains("raivo-dict-en-prose-v1"));
    assert!(html.contains(".rpk"));

    let pack_rel = &rpk_summary.pack_files[0];
    let pack_disk_size = fs::metadata(pub_res.catalog_dir.join(pack_rel))
        .unwrap()
        .len() as usize;

    // 4. Open a BRAND-NEW empty ReaderEngine (zero local files, zero cached codecs, zero Tier 2 assets!)
    let reader_engine = ReaderEngine::open(&reader_data, true).unwrap();
    assert!(
        reader_engine.list_installed_codecs().is_empty(),
        "brand-new day-one client should start with zero cached codecs"
    );

    let subs = reader_engine
        .subscribe_invite_uri(&pub_res.invite_uri)
        .unwrap();
    assert_eq!(subs.len(), 1);
    let sync_status = reader_engine.sync_curator(&subs[0].alias).unwrap();
    assert_eq!(sync_status.sequence, 1);

    // 5. Search for the Revised Annotated Edition (stored as intra-frame EditionDelta!) and stream
    //    via 1-piece HTTP `Range:` slicing.
    let search_med = reader_engine
        .search(ReaderSearchRequest {
            text: "Revised Annotated Edition".into(),
            format: Some("rbk".into()),
            language: None,
            isbn13: None,
            doi: None,
            is_stem: None,
            year_min: None,
            year_max: None,
            min_filesize: None,
            max_filesize: None,
            sort_by: SearchSort::Relevance,
            p2p_only: None,
            curator_alias: None,
            limit: 10,
            offset: 0,
        })
        .unwrap();
    assert!(
        !search_med.hits.is_empty(),
        "expected search to find Revised Annotated Edition of Meditations"
    );
    let med_doc = search_med.hits[0].doc.clone();
    assert_eq!(med_doc.format, "rbk");

    let dl_med = reader_engine
        .download_book_blocking(DownloadRequest {
            doc: med_doc.clone(),
            hot_v2_torrent_path: None,
            hot_peers: vec![],
            cold_peers: vec![],
            cold_torrent_path: None,
            fallback_sources: vec![],
        })
        .unwrap();
    assert_eq!(dl_med.state, DownloadState::Completed);
    assert_eq!(
        dl_med.source_tier.as_deref(),
        Some("rpk-http-range-promoted"),
        "expected static mirror download to use 1-piece HTTP Range slicing"
    );

    // Confirm HTTP server served `.rpk` ONLY via `206 Partial Content` (`Range:`), strictly smaller than the full pack!
    let rpk_reqs: Vec<RecordedRequest> = server
        .recorded()
        .into_iter()
        .filter(|r| r.path.ends_with(".rpk"))
        .collect();
    assert!(
        !rpk_reqs.is_empty(),
        "expected at least one HTTP Range request to the .rpk pack"
    );
    assert!(
        rpk_reqs.iter().all(|r| r.had_range && r.status == 206),
        "every .rpk request must use RFC 9110 Range -> 206 Partial Content: {rpk_reqs:?}"
    );
    assert!(
        rpk_reqs[0].bytes_sent < pack_disk_size,
        "1-piece Range slice ({} B) must transfer strictly less than full .rpk pack ({} B)",
        rpk_reqs[0].bytes_sent,
        pack_disk_size
    );

    // Confirm Stage A `raivo-dict-en-prose-v1.zdict` was automatically fetched, SHA-256 verified, and cached!
    let installed_codecs = reader_engine.list_installed_codecs();
    assert!(
        installed_codecs
            .iter()
            .any(|c| c.codec_id == "raivo-dict-en-prose-v1" && c.cached_path.is_file()),
        "expected raivo-dict-en-prose-v1 to be auto-fetched and cached on demand: {installed_codecs:?}"
    );

    // Confirm the EditionDelta book opens cleanly in the native HTML5 reader with its exact unique text!
    let med_sha = med_doc.file_sha256.as_deref().unwrap();
    let parsed_med = reader_engine.open_readable_book(med_sha).unwrap();
    assert!(!parsed_med.chapters.is_empty());
    assert!(
        parsed_med.chapters[0]
            .body_html
            .contains("REVISED_DELTA_EDITION_MARKER_2026"),
        "reconstructed EditionDelta chapter HTML did not contain revised edition marker"
    );

    // 6. Now search & download Walden (distilled from EPUB with embedded PNG), render it, and
    //    hydrate its Tier 2 PNG figure on demand from `/catalog/tier2_assets/...`!
    let search_walden = reader_engine
        .search(ReaderSearchRequest {
            text: "Walden".into(),
            format: Some("rbk".into()),
            language: None,
            isbn13: None,
            doi: None,
            is_stem: None,
            year_min: None,
            year_max: None,
            min_filesize: None,
            max_filesize: None,
            sort_by: SearchSort::Relevance,
            p2p_only: None,
            curator_alias: None,
            limit: 10,
            offset: 0,
        })
        .unwrap();
    assert!(!search_walden.hits.is_empty());
    let walden_doc = search_walden.hits[0].doc.clone();
    let dl_walden = reader_engine
        .download_book_blocking(DownloadRequest {
            doc: walden_doc.clone(),
            hot_v2_torrent_path: None,
            hot_peers: vec![],
            cold_peers: vec![],
            cold_torrent_path: None,
            fallback_sources: vec![],
        })
        .unwrap();
    assert_eq!(dl_walden.state, DownloadState::Completed);
    assert_eq!(
        dl_walden.source_tier.as_deref(),
        Some("rpk-http-range-promoted")
    );

    let walden_sha = walden_doc.file_sha256.as_deref().unwrap();
    let parsed_walden = reader_engine.open_readable_book(walden_sha).unwrap();
    assert!(parsed_walden
        .chapters
        .iter()
        .any(|c| c.body_html.contains("Concord pond solitude")));

    let expected_png_sha = hex::encode(Sha256::digest(TINY_PNG_A));
    let fetched_fig = reader_engine
        .fetch_tier2_asset(&expected_png_sha, Some(walden_sha), None, None, &[], &[])
        .unwrap();
    assert_eq!(fetched_fig.sha256, expected_png_sha);
    assert_eq!(fetched_fig.mime_type, "image/png");
    assert_eq!(fetched_fig.source_tier, "tier2-http-mirror");
    assert!(!fetched_fig.data_base64.is_empty());
    assert_eq!(fetched_fig.byte_len, TINY_PNG_A.len() as u64);

    server.shutdown();
}

#[test]
fn compact_parquet_retrieval_json_http_range_rpk_slice_e2e() {
    let tmp = tempdir().unwrap();
    let site_dir = tmp.path().join("starter_site");
    let catalog_dir = site_dir.join("catalog");
    let packs_dir = catalog_dir.join("packs");
    let codecs_dir = catalog_dir.join("codecs");
    fs::create_dir_all(&packs_dir).unwrap();
    fs::create_dir_all(&codecs_dir).unwrap();

    // 1. Build 4 canonical books -> train Stage A ZstdDict -> build piece-aligned `.rpk` + hybrid torrent.
    let books: Vec<CanonicalBook> = (1..=4)
        .map(|i| {
            make_canonical_edition(
                &format!("work:starter-book-{i}"),
                &format!("Starter Classic Volume {i}"),
                "Public Domain Author",
                "Starter Edition",
                &format!("STARTER_UNIQUE_TEXT_VOL_{i}"),
            )
        })
        .collect();
    let raw_rbks: Vec<Vec<u8>> = books.iter().map(|b| encode_rbook(b).unwrap()).collect();
    let refs: Vec<&[u8]> = raw_rbks.iter().map(Vec::as_slice).collect();
    let trained = train_immutable_domain_dictionary(&refs, 32_768)
        .expect("training Stage A dict on 4 rich canonical books must succeed");

    let codec_id = "raivo-dict-en-prose-v1";
    let dict_path = codecs_dir.join(format!("{codec_id}.zdict"));
    fs::write(&dict_path, &trained.bytes).unwrap();
    fs::write(
        codecs_dir.join(format!("{}.zdict", trained.sha256_hex)),
        &trained.bytes,
    )
    .unwrap();

    let pack_filename = "starter-en-prose-0001.rpk";
    let pack_path = packs_dir.join(pack_filename);
    build_rpk_file(
        &pack_path,
        books.clone(),
        &RpkBuildOptions {
            piece_length: 65_536,
            max_books_per_frame: 2,
            zstd_level: 6,
            use_zstd_dict: true,
            external_dict: Some(ExternalCodecDict {
                codec_id: codec_id.to_owned(),
                dict_bytes: trained.bytes.clone(),
            }),
            external_neural: None,
            enable_edition_deltas: true,
            ..Default::default()
        },
    )
    .unwrap();

    let created = create_torrent(&pack_path, 65_536, false, vec![], "Starter RPK").unwrap();
    let meta = TorrentMeta::from_bytes(&created.torrent_bytes).unwrap();
    let (records, _) = index_torrent(&meta, Some(&packs_dir), &IndexOptions::default()).unwrap();
    assert_eq!(records.len(), 4);

    // 2. Start Range HTTP server and build CatalogDocuments using the EXACT compact JSON format
    //    produced by `index-compiler/src/parquet_input.rs` (numeric container_type=3, numeric
    //    compression_flag=3, piece_sha1_hex, and `oa_pdf_url: None` to prove mirror pack fallback!).
    let mut server = RangeTestHttpServer::start(site_dir.clone());
    let mirror_url = format!("{}/catalog", server.base_url());

    let sha_to_vol: std::collections::HashMap<String, usize> = raw_rbks
        .iter()
        .enumerate()
        .map(|(i, b)| (hex::encode(Sha256::digest(b)), i + 1))
        .collect();

    let mut docs = Vec::new();
    for rec in &records {
        let vol = rec
            .file_sha256
            .as_deref()
            .and_then(|s| sha_to_vol.get(s))
            .copied()
            .expect("indexed .rpk record file_sha256 must match one of the 4 input .rbk books");
        let mut piece_blob = Vec::with_capacity(rec.piece_sha1_list.len() * 20);
        for h in &rec.piece_sha1_list {
            piece_blob.extend_from_slice(h);
        }
        let compact_retrieval = json!({
            "torrent_name": rec.torrent_name,
            "torrent_file_path": rec.torrent_file_path,
            "inner_path": rec.inner_path,
            "container_type": rec.container_type as u8,
            "piece_length": rec.piece_length,
            "torrent_total_length": rec.torrent_total_length,
            "start_piece": rec.start_piece,
            "end_piece": rec.end_piece,
            "piece_sha1_hex": hex::encode(&piece_blob),
            "global_byte_offset": rec.global_byte_offset,
            "intra_piece_offset": rec.intra_piece_offset,
            "byte_length": rec.byte_length,
            "uncompressed_length": rec.uncompressed_length,
            "compression_flag": rec.compression_flag as u8,
            "raw_compression_method": rec.raw_compression_method,
        })
        .to_string();

        docs.push(CatalogDocument {
            work_cluster_id: format!("work:starter-book-{vol}"),
            title: format!("Starter Classic Volume {vol}"),
            author: Some("Public Domain Author".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "rbk".into(),
            year: Some(1890 + vol as i64),
            is_stem: false,
            filesize: rec.uncompressed_length,
            demand_score: 90.0,
            file_sha256: rec.file_sha256.clone(),
            file_md5: rec.file_md5.clone(),
            bt2_merkle_root: rec.bt2_merkle_root.clone(),
            v1_infohash: rec.v1_infohash.clone(),
            v2_infohash: rec.v2_infohash.clone(),
            collection_name: Some("starter-en-prose-0001".into()),
            oa_pdf_url: None, // intentionally omitted to prove mirror `<mirror>/packs/<file>.rpk` fallback!
            retrieval_json: Some(compact_retrieval),
        });
    }

    // 3. Compile Tantivy shard & sign `root_manifest.json` with pinned `raivo-dict-en-prose-v1`.
    let _compiled = compile_tantivy_shard(
        &docs,
        &catalog_dir,
        &ShardCompileOptions {
            shard_id: "starter-base".into(),
            chunk_size: 65_536,
            build_torrent: false,
            ..Default::default()
        },
    )
    .unwrap();
    let idx_manifest_bytes = fs::read(catalog_dir.join("index_manifest.json")).unwrap();
    let idx_sha256 = hex::encode(Sha256::digest(&idx_manifest_bytes));

    let dict_torrent = create_torrent(&dict_path, 16_384, true, vec![], "zdict").unwrap();
    let dict_bt2 = format_bt2_uri(&normalize_bt2_hash(&dict_torrent.v2_infohash).unwrap());
    let pin = CodecArtifactPin {
        codec_id: codec_id.to_owned(),
        codec: CodecKind::ZstdDict,
        language: "en".to_owned(),
        domain: "prose".to_owned(),
        artifact_sha256: trained.sha256_hex.clone(),
        bt2_infohash: dict_bt2,
        byte_len: trained.bytes.len() as u64,
        mirror_urls: vec![format!("{mirror_url}/codecs/{codec_id}.zdict")],
        description: Some("Starter Stage A ZstdDict".into()),
    };

    let kp = CuratorKeypair::generate().unwrap();
    let payload = RootManifestPayload {
        schema_version: MANIFEST_SCHEMA_VERSION,
        curator_pubkey: kp.pkarr_uri(),
        curator_name: "Starter Compact Parquet Test".into(),
        sequence: 1,
        timestamp: 1_760_000_000,
        base_index_bt2: format_bt2_uri(&[0x11u8; 32]),
        base_manifest_sha256: idx_sha256,
        delta_segments: vec![],
        offline_sqlite_bt2: None,
        bootstrap_relays: vec![mirror_url.clone()],
        key_rotation: None,
        recommended_curators: vec![],
        codec_artifacts: vec![pin],
    };
    let signed = SignedRootManifest::sign_new(payload, &kp).unwrap();
    fs::write(
        catalog_dir.join("root_manifest.json"),
        serde_json::to_vec_pretty(&signed).unwrap(),
    )
    .unwrap();

    // 4. Subscribe a fresh ReaderEngine, sync, search Volume 3, slice via HTTP Range, and render!
    let reader_engine = ReaderEngine::open(&tmp.path().join("reader_compact"), true).unwrap();
    let invite = CuratorInvite {
        alias: "starter-compact".into(),
        governance: GovernancePolicy::single_key(&kp.public_key_bytes()),
        description: Some("Starter compact Parquet test".into()),
        trust_priority: 90,
        dht_salt: BEP44_DEFAULT_SALT.into(),
        nostr_relays: vec![],
        mirror_urls: vec![mirror_url],
        local_shard_dir: None,
    };
    reader_engine.subscribe_invite(invite).unwrap();
    reader_engine.sync_curator("starter-compact").unwrap();

    let hits = reader_engine
        .search(ReaderSearchRequest {
            text: "Starter Classic Volume 3".into(),
            format: Some("rbk".into()),
            language: None,
            isbn13: None,
            doi: None,
            is_stem: None,
            year_min: None,
            year_max: None,
            min_filesize: None,
            max_filesize: None,
            sort_by: SearchSort::Relevance,
            p2p_only: None,
            curator_alias: None,
            limit: 5,
            offset: 0,
        })
        .unwrap();
    assert_eq!(hits.hits.len(), 1);
    let doc = hits.hits[0].doc.clone();
    assert!(doc.oa_pdf_url.is_none());

    let dl = reader_engine
        .download_book_blocking(DownloadRequest {
            doc: doc.clone(),
            hot_v2_torrent_path: None,
            hot_peers: vec![],
            cold_peers: vec![],
            cold_torrent_path: None,
            fallback_sources: vec![],
        })
        .unwrap();
    assert_eq!(dl.state, DownloadState::Completed);
    assert_eq!(dl.source_tier.as_deref(), Some("rpk-http-range-promoted"));

    let parsed = reader_engine
        .open_readable_book(doc.file_sha256.as_deref().unwrap())
        .unwrap();
    assert!(parsed.chapters[0]
        .body_html
        .contains("STARTER_UNIQUE_TEXT_VOL_3"));

    server.shutdown();
}
