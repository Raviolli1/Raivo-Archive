//! Full end-to-end CLI integration test for `core-distiller distill-rpk`:
//! - Ingests legacy EPUBs (multiple editions + duplicated cover PNG + embedded font) and a scanned PDF
//! - Runs `core-distiller distill-rpk` to build piece-aligned `.rpk` solid packs, Tier 2 `GlobalAssetPool`,
//!   hybrid BitTorrent `.torrent`, and `rpk_container_offsets.parquet` (`ContainerType::RaivoPack`)
//! - Seeds via live `libtorrent-rasterbar` and performs a 1-piece `bt-slicer` wire slice
//! - Decodes bit-exact `.rbk` and synthesizes EPUB 3.3 with the deduplicated Tier 2 cover!

use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::process::Command;
use std::time::Duration;

use archive_schema::ContainerType;
use base64::Engine as _;
use bt_slicer::{FetchRequest, FetchTier, HybridArchiveClient};
use canonical_ir::{decode_rbook, render_epub3_bytes};
use container_index::read_records_parquet;
use corpus_pack::GlobalAssetPool;
use crc32fast::Hasher as Crc32Hasher;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use libtorrent_bridge::{loopback_session_config, LibtorrentSession};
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

fn make_epub(title: &str, author: &str, edition_note: &str, extra_para: Option<&str>) -> Vec<u8> {
    let png = tiny_png();
    // Simulate typical bloated 24 KiB publisher embedded font subset (TimesNewRoman.ttf)
    let bloated_font: Vec<u8> = (0..24_576).map(|i| ((i * 73 + 11) % 251) as u8).collect();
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
    <dc:date>2025</dc:date>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="cov" href="cover.png" media-type="image/png" properties="cover-image"/>
    <item id="fnt" href="TimesNewRoman-Regular.ttf" media-type="font/ttf"/>
  </manifest>
  <spine><itemref idref="ch1"/><itemref idref="ch2"/></spine>
</package>"#
    );
    let mut body1 = String::from("<h1>Chapter One: Introduction</h1>");
    for p in 1..=18 {
        body1.push_str(&format!(
            "<p>Paragraph {p} of {title} ({edition_note}) explains canonical semantic books, shared asset pools, and decentralized piece-aligned solid archives for human knowledge preservation.</p>"
        ));
    }
    body1.push_str("<p><img src=\"cover.png\" alt=\"Cover Plate\"/></p>");
    let mut body2 = String::from("<h1>Chapter Two: Architecture</h1>");
    for p in 1..=18 {
        body2.push_str(&format!(
            "<p>Section {p} of {title} analyzes cross-edition deduplication, dictionary compression, and single-piece BitTorrent wire slicing.</p>"
        ));
    }
    if let Some(extra) = extra_para {
        body2.push_str(&format!("<p>{extra}</p>"));
    }
    let ch1 = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body>{body1}</body></html>"
    );
    let ch2 = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body>{body2}</body></html>"
    );
    build_zip(&[
        ("mimetype", b"application/epub+zip", false),
        ("META-INF/container.xml", container, true),
        ("OEBPS/content.opf", opf.as_bytes(), true),
        ("OEBPS/ch1.xhtml", ch1.as_bytes(), true),
        ("OEBPS/ch2.xhtml", ch2.as_bytes(), true),
        ("OEBPS/cover.png", &png, false),
        ("OEBPS/TimesNewRoman-Regular.ttf", &bloated_font, false),
    ])
}

#[test]
fn distill_rpk_cli_end_to_end_packs_indexes_slices_and_synthesizes_epub3() {
    let dir = tempdir().unwrap();
    let input_dir = dir.path().join("legacy_books");
    let out_dir = dir.path().join("distilled_rpk");
    fs::create_dir_all(&input_dir).unwrap();

    // 1. Two editions of the exact same EPUB sharing an identical cover PNG & bloated embedded font!
    fs::write(
        input_dir.join("archival_systems_ed1.epub"),
        make_epub("Archival Systems", "Ada Lovelace", "shared", None),
    )
    .unwrap();
    fs::write(
        input_dir.join("archival_systems_ed2.epub"),
        make_epub(
            "Archival Systems",
            "Ada Lovelace",
            "shared",
            Some("New 2nd-edition epilogue detailing deterministic CBOR and ZstdDictV1."),
        ),
    )
    .unwrap();

    // 2. Six additional distinct English EPUBs so we trigger multi-frame + ZstdDictV1 training
    for i in 1..=6 {
        fs::write(
            input_dir.join(format!("novel_{i:02}.epub")),
            make_epub(
                &format!("Chronicle Volume {i}"),
                &format!("Author {i}"),
                &format!("vol-{i}"),
                None,
            ),
        )
        .unwrap();
    }

    // 3. One scanned-only PDF to verify automatic Tier 3 VLM-OCR flagging
    let scanned_pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Page /Resources << /XObject << /Im1 2 0 R >> >> /Contents 3 0 R >> endobj\n\
2 0 obj << /Type /XObject /Subtype /Image /Width 1600 /Height 2400 /Filter /DCTDecode >> stream\n\xff\xd8\xff\xd9\nendstream endobj\n\
3 0 obj << /Length 12 >> stream\nq /Im1 Do Q\nendstream endobj\n%%EOF\n";
    fs::write(input_dir.join("rare_1890_scan.pdf"), scanned_pdf).unwrap();

    // Run the real `core-distiller distill-rpk` binary!
    let bin = env!("CARGO_BIN_EXE_core-distiller");
    let status = Command::new(bin)
        .args([
            "distill-rpk",
            "--input-dir",
            input_dir.to_str().unwrap(),
            "--output-dir",
            out_dir.to_str().unwrap(),
            "--piece-size",
            "32768",
            "--max-books-per-frame",
            "4",
        ])
        .output()
        .expect("failed executing core-distiller");

    assert!(
        status.status.success(),
        "distill-rpk failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );

    // Inspect summary JSON
    let summary: Value =
        serde_json::from_slice(&fs::read(out_dir.join("rpk_distill_summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["books_distilled"].as_u64(), Some(9));
    assert!(
        summary["edition_deltas_coded"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 EditionDelta between Archival Systems ed1 and ed2: {summary}"
    );
    assert_eq!(
        summary["scanned_pdfs_flagged_for_vlm_ocr"].as_u64(),
        Some(1)
    );
    // All 8 EPUBs shared the exact same cover PNG -> 1 unique Tier 2 asset + 7 duplicate hits!
    assert_eq!(summary["tier2_asset_pool"]["unique_assets"].as_u64(), Some(1));
    assert_eq!(summary["tier2_asset_pool"]["duplicate_hits"].as_u64(), Some(7));

    // Read generated `rpk_container_offsets.parquet`
    let records = read_records_parquet(&out_dir.join("rpk_container_offsets.parquet")).unwrap();
    assert_eq!(records.len(), 9);
    assert!(records
        .iter()
        .all(|r| r.container_type == ContainerType::RaivoPack && r.intra_piece_offset == 0));

    // Find the English prose `.rpk` shard and spin up a live `libtorrent-rasterbar` seeder!
    let shard = summary["shards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["shard_name"].as_str().unwrap().contains("prose-en"))
        .expect("expected rpk-prose-en-0001 shard");

    let torrent_bytes = fs::read(shard["torrent_path"].as_str().unwrap()).unwrap();
    let piece0_sha1: [u8; 20] = hex::decode(shard["piece0_sha1"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let shard_v1 = shard["v1_infohash"].as_str().unwrap();

    let seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let sh = seeder
        .add_torrent_bytes(&torrent_bytes, &out_dir.join("packs"), true, false, false)
        .unwrap();
    seeder.wait_for_seeding(sh, Duration::from_secs(10)).unwrap();
    let seeder_addr: SocketAddr = format!("127.0.0.1:{}", seeder.listen_port())
        .parse()
        .unwrap();

    // Pick ONE English EPUB record from the 8-book `.rpk` shard and slice it live via `bt-slicer`!
    let target_rec = records
        .iter()
        .find(|r| r.v1_infohash.as_deref() == Some(shard_v1))
        .unwrap()
        .clone();

    let reader_client = HybridArchiveClient::new(
        dir.path().join("reader_cas"),
        &loopback_session_config(),
    )
    .unwrap();
    let mut req = FetchRequest::from_record(target_rec);
    req.cold_peers = vec![seeder_addr];
    req.rpk_piece0_sha1 = Some(piece0_sha1);

    let outcome = reader_client.fetch_or_promote(&req).unwrap();
    assert_eq!(outcome.tier, FetchTier::ColdSlicedAndPromoted);

    // Decode the wire-sliced `.rbk` book and synthesize a valid EPUB 3.3 using the Tier 2 Asset Pool!
    let rbk_bytes = fs::read(&outcome.saved_path).unwrap();
    let book = decode_rbook(&rbk_bytes).unwrap();
    let pool = GlobalAssetPool::open(out_dir.join("tier2_assets")).unwrap();
    let blobs = pool.load_assets_for_refs(&book.assets).unwrap();
    assert_eq!(blobs.len(), 1, "expected deduplicated Tier 2 cover image resolved from GlobalAssetPool");

    let epub3 = render_epub3_bytes(&book, &blobs).unwrap();
    assert_eq!(&epub3[30..58], b"mimetypeapplication/epub+zip");
}
