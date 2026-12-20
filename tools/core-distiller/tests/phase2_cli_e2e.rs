use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use arrow_array::builder::{BinaryBuilder, BooleanBuilder, Int64Builder, StringBuilder, UInt16Builder, UInt32Builder, UInt64Builder, UInt8Builder};
use arrow_array::RecordBatch;
use arrow_schema::{DataType, Field, Schema};
use container_index::bencode::OwnedBencode;
use container_index::tar::build_test_tar;
use container_index::zip::build_test_zip;
use container_index::{index_torrent, IndexOptions, TorrentMeta, TorrentVersion};
use libtorrent_bridge::{loopback_session_config, LibtorrentSession};
use parquet::arrow::ArrowWriter;
use sha1::{Digest as _, Sha1};
use tempfile::tempdir;

#[test]
fn core_distiller_distill_v2_from_live_cold_seeder_and_fetch_cli() {
    let dir = tempdir().unwrap();
    let cold_root = dir.path().join("cold_seeder");
    let pack_dir = cold_root.join("legacy_pack");
    fs::create_dir_all(&pack_dir).unwrap();

    let filler = vec![0x42u8; 70_000];
    let prose_epub = b"Complete Works of Jules Verne - clean EPUB bytes. ".repeat(400);
    let stem_pdf = b"%PDF-1.7 Statistical Mechanics Textbook vector PDF. ".repeat(500);

    let tar_bytes = build_test_tar(&[
        ("padding.bin", &filler),
        ("verne.epub", &prose_epub),
    ]);
    let zip_bytes = build_test_zip(&[("gibbs.pdf", &stem_pdf, true)]);

    fs::write(pack_dir.join("prose.tar"), &tar_bytes).unwrap();
    fs::write(pack_dir.join("stem.zip"), &zip_bytes).unwrap();

    let piece_len = 16_384u32;
    let mut stream = Vec::new();
    stream.extend_from_slice(&tar_bytes);
    stream.extend_from_slice(&zip_bytes);
    let mut pieces = Vec::new();
    for chunk in stream.chunks(piece_len as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }

    let info = OwnedBencode::Dict(vec![
        (b"name".to_vec(), OwnedBencode::bytes("legacy_pack")),
        (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
        (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
        (
            b"files".to_vec(),
            OwnedBencode::List(vec![
                OwnedBencode::Dict(vec![
                    (b"length".to_vec(), OwnedBencode::Int(tar_bytes.len() as i64)),
                    (
                        b"path".to_vec(),
                        OwnedBencode::List(vec![OwnedBencode::bytes("prose.tar")]),
                    ),
                ]),
                OwnedBencode::Dict(vec![
                    (b"length".to_vec(), OwnedBencode::Int(zip_bytes.len() as i64)),
                    (
                        b"path".to_vec(),
                        OwnedBencode::List(vec![OwnedBencode::bytes("stem.zip")]),
                    ),
                ]),
            ]),
        ),
    ]);
    let cold_torrent_bytes = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
    let meta = TorrentMeta::from_bytes(&cold_torrent_bytes).unwrap();

    let (records, _) = index_torrent(
        &meta,
        Some(&cold_root),
        &IndexOptions {
            inspect_containers: true,
            hash_payloads: true,
            require_containers: true,
            infer_md5_from_filename: true,
        },
    )
    .unwrap();

    let verne_rec = records
        .iter()
        .find(|r| r.inner_path.as_deref() == Some("verne.epub"))
        .unwrap();
    let gibbs_rec = records
        .iter()
        .find(|r| r.inner_path.as_deref() == Some("gibbs.pdf"))
        .unwrap();

    // Write a minimal core_manifest.parquet matching Phase 1's DuckDB schema.
    let manifest_path = dir.path().join("core_manifest.parquet");
    write_fixture_core_manifest(&manifest_path, &[
        ("olw:OL1W", "Twenty Thousand Leagues", "Jules Verne", "en", "epub", false, None, verne_rec),
        (
            "doi:10.1000/gibbs",
            "Elementary Principles in Statistical Mechanics",
            "J. Willard Gibbs",
            "en",
            "pdf",
            true,
            Some("https://example.org/oa/gibbs.pdf"),
            gibbs_rec,
        ),
    ]);

    // Start live libtorrent-rasterbar Cold Seeder on loopback.
    let cold_seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let seed_h = cold_seeder
        .add_torrent_bytes(&cold_torrent_bytes, &cold_root, true, false, false)
        .unwrap();
    cold_seeder
        .wait_for_seeding(seed_h, Duration::from_secs(10))
        .unwrap();
    let cold_peer_arg = format!("127.0.0.1:{}", cold_seeder.listen_port());

    let bin = env!("CARGO_BIN_EXE_core-distiller");
    let distill_out = dir.path().join("distilled_v2");

    // 1. Run `core-distiller distill-v2 --cold-peer ... --v2-only --also-standalone-v2`
    let distill = Command::new(bin)
        .args([
            "distill-v2",
            "--v2-only",
            "--also-standalone-v2",
            "--piece-size",
            "16384",
        ])
        .arg("--manifest")
        .arg(&manifest_path)
        .arg("--output-dir")
        .arg(&distill_out)
        .arg("--cold-peer")
        .arg(&cold_peer_arg)
        .output()
        .unwrap();
    assert!(
        distill.status.success(),
        "distill-v2 failed: {}",
        String::from_utf8_lossy(&distill.stderr)
    );

    let summary: serde_json::Value = serde_json::from_slice(&distill.stdout).unwrap();
    assert_eq!(summary["files_distilled"], 2);
    assert_eq!(summary["collections_built"], 2); // core-prose-en-0001 + core-stem-en-0001

    // Verify generated thematic collection .torrent is pure BitTorrent v2 and can be seeded & downloaded!
    let stem_torrent_path = distill_out.join("torrents/core-stem-en-0001.torrent");
    assert!(stem_torrent_path.is_file());
    let stem_tbytes = fs::read(&stem_torrent_path).unwrap();
    let stem_meta = TorrentMeta::from_bytes(&stem_tbytes).unwrap();
    assert_eq!(stem_meta.version, TorrentVersion::V2);
    assert_eq!(stem_meta.files.len(), 1);

    // Seed the freshly packaged v2 collection in Session A and download it cleanly in Session B!
    let v2_seeder = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let v2_leecher = LibtorrentSession::new(&loopback_session_config()).unwrap();
    let collections_root = distill_out.join("collections");
    let leech_out = dir.path().join("v2_leech");
    fs::create_dir_all(&leech_out).unwrap();

    let sh = v2_seeder
        .add_torrent_bytes(&stem_tbytes, &collections_root, true, false, false)
        .unwrap();
    v2_seeder.wait_for_seeding(sh, Duration::from_secs(10)).unwrap();

    let lh = v2_leecher
        .add_torrent_bytes(&stem_tbytes, &leech_out, false, false, false)
        .unwrap();
    v2_leecher
        .connect_peer(lh, "127.0.0.1", v2_seeder.listen_port())
        .unwrap();
    v2_leecher.wait_for_seeding(lh, Duration::from_secs(15)).unwrap();
    // Explicitly drop sessions so libtorrent's async disk I/O threads flush and close files cleanly
    drop(v2_leecher);
    drop(v2_seeder);

    let downloaded_file = leech_out
        .join("core-stem-en-0001")
        .join(&stem_meta.files[0].path);
    assert_eq!(fs::read(&downloaded_file).unwrap(), stem_pdf);

    // 2. Also exercise `core-distiller fetch` CLI directly against the Cold Seeder!
    let cas_dir = dir.path().join("fetch_cas");
    let fetched_out = dir.path().join("fetched_verne.epub");
    let fetch = Command::new(bin)
        .args(["fetch", "--loopback", "--query", "Twenty Thousand"])
        .arg("--manifest")
        .arg(&manifest_path)
        .arg("--cas-dir")
        .arg(&cas_dir)
        .arg("--cold-peer")
        .arg(&cold_peer_arg)
        .arg("--output-file")
        .arg(&fetched_out)
        .output()
        .unwrap();
    assert!(
        fetch.status.success(),
        "fetch CLI failed: {}",
        String::from_utf8_lossy(&fetch.stderr)
    );
    let fetch_json: serde_json::Value = serde_json::from_slice(&fetch.stdout).unwrap();
    assert_eq!(fetch_json["tier"], "ColdSlicedAndPromoted");
    assert_eq!(fs::read(&fetched_out).unwrap(), prose_epub);
}

#[allow(clippy::type_complexity)]
fn write_fixture_core_manifest(
    path: &std::path::Path,
    rows: &[(
        &str,
        &str,
        &str,
        &str,
        &str,
        bool,
        Option<&str>,
        &archive_schema::ContainerOffsetRecord,
    )],
) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("work_cluster_id", DataType::Utf8, false),
        Field::new("title", DataType::Utf8, false),
        Field::new("author", DataType::Utf8, true),
        Field::new("language", DataType::Utf8, true),
        Field::new("format", DataType::Utf8, false),
        Field::new("filesize", DataType::Int64, false),
        Field::new("is_stem", DataType::Boolean, false),
        Field::new("oa_pdf_url", DataType::Utf8, true),
        Field::new("has_container_offset", DataType::Boolean, false),
        Field::new("file_sha256", DataType::Utf8, true),
        Field::new("file_md5", DataType::Utf8, true),
        Field::new("bt2_merkle_root", DataType::Utf8, true),
        Field::new("v1_infohash", DataType::Utf8, true),
        Field::new("v2_infohash", DataType::Utf8, true),
        Field::new("torrent_name", DataType::Utf8, true),
        Field::new("torrent_file_index", DataType::UInt32, true),
        Field::new("torrent_file_path", DataType::Utf8, true),
        Field::new("inner_path", DataType::Utf8, true),
        Field::new("container_type", DataType::UInt8, true),
        Field::new("piece_length", DataType::UInt32, true),
        Field::new("torrent_total_length", DataType::UInt64, true),
        Field::new("start_piece", DataType::UInt32, true),
        Field::new("end_piece", DataType::UInt32, true),
        Field::new("piece_sha1_blob", DataType::Binary, true),
        Field::new("global_byte_offset", DataType::UInt64, true),
        Field::new("intra_piece_offset", DataType::UInt32, true),
        Field::new("container_byte_offset", DataType::UInt64, true),
        Field::new("byte_length", DataType::UInt64, true),
        Field::new("uncompressed_length", DataType::UInt64, true),
        Field::new("compression_flag", DataType::UInt8, true),
        Field::new("raw_compression_method", DataType::UInt16, true),
        Field::new("crc32", DataType::UInt32, true),
    ]));

    let mut work_cluster_id = StringBuilder::new();
    let mut title = StringBuilder::new();
    let mut author = StringBuilder::new();
    let mut language = StringBuilder::new();
    let mut format = StringBuilder::new();
    let mut filesize = Int64Builder::new();
    let mut is_stem = BooleanBuilder::new();
    let mut oa_pdf_url = StringBuilder::new();
    let mut has_container_offset = BooleanBuilder::new();
    let mut file_sha256 = StringBuilder::new();
    let mut file_md5 = StringBuilder::new();
    let mut bt2_merkle_root = StringBuilder::new();
    let mut v1_infohash = StringBuilder::new();
    let mut v2_infohash = StringBuilder::new();
    let mut torrent_name = StringBuilder::new();
    let mut torrent_file_index = UInt32Builder::new();
    let mut torrent_file_path = StringBuilder::new();
    let mut inner_path = StringBuilder::new();
    let mut container_type = UInt8Builder::new();
    let mut piece_length = UInt32Builder::new();
    let mut torrent_total_length = UInt64Builder::new();
    let mut start_piece = UInt32Builder::new();
    let mut end_piece = UInt32Builder::new();
    let mut piece_sha1_blob = BinaryBuilder::new();
    let mut global_byte_offset = UInt64Builder::new();
    let mut intra_piece_offset = UInt32Builder::new();
    let mut container_byte_offset = UInt64Builder::new();
    let mut byte_length = UInt64Builder::new();
    let mut uncompressed_length = UInt64Builder::new();
    let mut compression_flag = UInt8Builder::new();
    let mut raw_compression_method = UInt16Builder::new();
    let mut crc32 = UInt32Builder::new();

    for &(wid, t, a, lang, fmt, stem, oa, rec) in rows {
        work_cluster_id.append_value(wid);
        title.append_value(t);
        author.append_value(a);
        language.append_value(lang);
        format.append_value(fmt);
        filesize.append_value(rec.uncompressed_length as i64);
        is_stem.append_value(stem);
        oa_pdf_url.append_option(oa);
        has_container_offset.append_value(true);
        file_sha256.append_option(rec.file_sha256.as_deref());
        file_md5.append_option(rec.file_md5.as_deref());
        bt2_merkle_root.append_option(rec.bt2_merkle_root.as_deref());
        v1_infohash.append_option(rec.v1_infohash.as_deref());
        v2_infohash.append_option(rec.v2_infohash.as_deref());
        torrent_name.append_value(&rec.torrent_name);
        torrent_file_index.append_value(rec.torrent_file_index);
        torrent_file_path.append_value(&rec.torrent_file_path);
        inner_path.append_option(rec.inner_path.as_deref());
        container_type.append_value(rec.container_type.as_u8());
        piece_length.append_value(rec.piece_length);
        torrent_total_length.append_value(rec.torrent_total_length);
        start_piece.append_value(rec.start_piece);
        end_piece.append_value(rec.end_piece);
        let mut blob = Vec::new();
        for h in &rec.piece_sha1_list {
            blob.extend_from_slice(h);
        }
        piece_sha1_blob.append_value(&blob);
        global_byte_offset.append_value(rec.global_byte_offset);
        intra_piece_offset.append_value(rec.intra_piece_offset);
        container_byte_offset.append_value(rec.container_byte_offset);
        byte_length.append_value(rec.byte_length);
        uncompressed_length.append_value(rec.uncompressed_length);
        compression_flag.append_value(rec.compression_flag.as_u8());
        raw_compression_method.append_value(rec.raw_compression_method);
        crc32.append_option(rec.crc32);
    }

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(work_cluster_id.finish()),
            Arc::new(title.finish()),
            Arc::new(author.finish()),
            Arc::new(language.finish()),
            Arc::new(format.finish()),
            Arc::new(filesize.finish()),
            Arc::new(is_stem.finish()),
            Arc::new(oa_pdf_url.finish()),
            Arc::new(has_container_offset.finish()),
            Arc::new(file_sha256.finish()),
            Arc::new(file_md5.finish()),
            Arc::new(bt2_merkle_root.finish()),
            Arc::new(v1_infohash.finish()),
            Arc::new(v2_infohash.finish()),
            Arc::new(torrent_name.finish()),
            Arc::new(torrent_file_index.finish()),
            Arc::new(torrent_file_path.finish()),
            Arc::new(inner_path.finish()),
            Arc::new(container_type.finish()),
            Arc::new(piece_length.finish()),
            Arc::new(torrent_total_length.finish()),
            Arc::new(start_piece.finish()),
            Arc::new(end_piece.finish()),
            Arc::new(piece_sha1_blob.finish()),
            Arc::new(global_byte_offset.finish()),
            Arc::new(intra_piece_offset.finish()),
            Arc::new(container_byte_offset.finish()),
            Arc::new(byte_length.finish()),
            Arc::new(uncompressed_length.finish()),
            Arc::new(compression_flag.finish()),
            Arc::new(raw_compression_method.finish()),
            Arc::new(crc32.finish()),
        ],
    )
    .unwrap();

    let file = fs::File::create(path).unwrap();
    let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
}
