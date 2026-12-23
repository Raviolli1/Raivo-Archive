//! Streaming BitTorrent v1/v2/hybrid + `.tar` + `.zip`/ZIP64 byte-offset indexer.

pub mod bencode;
pub mod indexer;
pub mod parquet_io;
pub mod rpk;
pub mod tar;
pub mod torrent;
pub mod verify;
pub mod zip;

pub use indexer::{build_zip_tail_records, index_torrent, IndexError, IndexOptions, IndexSummary};
pub use parquet_io::{
    container_offset_arrow_schema, read_records_parquet, write_records_jsonl,
    write_records_parquet, ContainerParquetWriter, ParquetIoError,
};
pub use rpk::{
    decode_rpk_frame_entry, decode_rpk_frame_entry_with_custom_codec,
    parse_rpk_dictionary_from_piece0, read_rpk_dictionary, scan_rpk, RpfFrameHeader, RpkBookEntry,
    RpkDecodedEntry, RpkError, RpkFooterIndex, RpkFrameMeta, RpkHeader, RpkPackStats, RpkTrailer,
    MAX_RPK_DICT_BYTES, MAX_RPK_FOOTER_COMPRESSED, MAX_RPK_FRAME_UNCOMPRESSED,
    MAX_RPK_FRAME_WIRE_LEN, RPF_HEADER_LEN, RPF_MAGIC, RPK_FLAG_EXTERNAL_CODEC_DICT,
    RPK_FLAG_EXTERNAL_NEURAL_MODEL, RPK_HEADER_LEN, RPK_MAGIC, RPK_TRAILER_LEN,
};
pub use torrent::{TorrentError, TorrentFileEntry, TorrentMeta, TorrentVersion};
pub use verify::{
    extract_and_verify_from_stream, extract_and_verify_from_stream_with_dict, VerifiedSlice,
    VerifyError, VirtualTorrentStream, MAX_SLICE_PIECE_LENGTH, MAX_SLICE_RAW_BYTES,
    MAX_SLICE_UNCOMPRESSED_BYTES,
};
pub use zip::{
    is_deferred_lfh_zip_record, locate_zip_central_directory_from_tail,
    parse_zip64_eocd_record, parse_zip_central_directory_bytes, resolve_lfh_payload_slice,
    ZipCdEntry, ZipScanError, ZipTailLocation, ZIP_TAIL_WINDOW_MAX,
};

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::bencode::OwnedBencode;
    use crate::tar::build_test_tar;
    use crate::zip::build_test_zip;
    use archive_schema::{CompressionFlag, ContainerType};
    use sha1::{Digest as _, Sha1};
    use std::fs;
    use tempfile::tempdir;

    /// Full round-trip test proving a multi-file BitTorrent v1 torrent containing:
    /// 1. an uncompressed `.tar` (with a PAX long filename spanning piece boundaries),
    /// 2. a `.zip` (with STORE and DEFLATE entries + mismatched LFH extra fields), and
    /// 3. a loose file separated by a BEP 47 pad file
    ///
    /// can be indexed -> saved to Parquet -> reloaded -> and every single logical file
    /// surgically extracted & cryptographically verified by fetching ONLY its 1-2 pieces!
    #[test]
    fn full_roundtrip_tar_zip_loose_parquet_and_surgical_piece_slice() {
        let dir = tempdir().unwrap();
        let data_root = dir.path().join("data");
        let torrent_dir = data_root.join("mixed_archive");
        fs::create_dir_all(&torrent_dir).unwrap();

        // Payloads spanning multiple 16 KiB pieces to exercise cross-piece slicing.
        let book_a: Vec<u8> = (0..22_000).map(|i| ((i * 17 + 3) % 251) as u8).collect();
        let book_b: Vec<u8> = b"Classic physics textbook PDF content ".repeat(700);
        let paper_c: Vec<u8> = b"Open-access paper raw stored payload ".repeat(150);
        let paper_d: Vec<u8> = b"Compressed academic journal article text ".repeat(900);
        let loose_e: Vec<u8> = b"Direct loose EPUB payload ".repeat(800);

        let long_tar_name = format!(
            "sub/{}/d41d8cd98f00b204e9800998ecf8427e.epub",
            "folder".repeat(20)
        );
        let tar_bytes = build_test_tar(&[("books/book_a.pdf", &book_a), (&long_tar_name, &book_b)]);
        let zip_bytes = build_test_zip(&[
            ("scimag/paper_c.pdf", &paper_c, false),
            ("scimag/paper_d.pdf", &paper_d, true),
        ]);

        fs::write(torrent_dir.join("batch_01.tar"), &tar_bytes).unwrap();
        fs::write(torrent_dir.join("papers_01.zip"), &zip_bytes).unwrap();
        fs::write(torrent_dir.join("loose_e.epub"), &loose_e).unwrap();

        // Build a valid v1 multi-file torrent with a BEP 47 pad file before loose_e.epub.
        let piece_len = 16_384u32;
        let pre_pad_len = tar_bytes.len() + zip_bytes.len();
        let pad_len = (piece_len as usize - (pre_pad_len % piece_len as usize)) % piece_len as usize;

        let mut full_stream = Vec::new();
        full_stream.extend_from_slice(&tar_bytes);
        full_stream.extend_from_slice(&zip_bytes);
        full_stream.resize(full_stream.len() + pad_len, 0);
        full_stream.extend_from_slice(&loose_e);

        let mut pieces = Vec::new();
        for chunk in full_stream.chunks(piece_len as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        let info = OwnedBencode::Dict(vec![
            (b"name".to_vec(), OwnedBencode::bytes("mixed_archive")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
            (
                b"files".to_vec(),
                OwnedBencode::List(vec![
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(tar_bytes.len() as i64)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![OwnedBencode::bytes("batch_01.tar")]),
                        ),
                    ]),
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(zip_bytes.len() as i64)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![OwnedBencode::bytes("papers_01.zip")]),
                        ),
                    ]),
                    OwnedBencode::Dict(vec![
                        (b"attr".to_vec(), OwnedBencode::bytes("p")),
                        (b"length".to_vec(), OwnedBencode::Int(pad_len as i64)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![
                                OwnedBencode::bytes(".pad"),
                                OwnedBencode::bytes(pad_len.to_string()),
                            ]),
                        ),
                    ]),
                    OwnedBencode::Dict(vec![
                        (b"length".to_vec(), OwnedBencode::Int(loose_e.len() as i64)),
                        (
                            b"path".to_vec(),
                            OwnedBencode::List(vec![OwnedBencode::bytes("loose_e.epub")]),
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
        let (records, summary) = index_torrent(&meta, Some(&data_root), &opts).unwrap();
        assert_eq!(summary.tar_records, 2);
        assert_eq!(summary.zip_records, 2);
        assert_eq!(summary.loose_records, 1);
        assert_eq!(records.len(), 5);

        // Round-trip through ZSTD Parquet on disk.
        let parquet_path = dir.path().join("container_offsets.parquet");
        let written = write_records_parquet(&parquet_path, &records).unwrap();
        assert_eq!(written, 5);
        let reloaded = read_records_parquet(&parquet_path).unwrap();
        assert_eq!(reloaded, records);

        // Surgically extract and verify every single record via VirtualTorrentStream!
        let mut vstream = VirtualTorrentStream::open(&meta, &data_root).unwrap();
        let total_len = vstream.total_len();
        let expected_payloads: [&[u8]; 5] = [&book_a, &book_b, &paper_c, &paper_d, &loose_e];

        for (rec, expected) in reloaded.iter().zip(expected_payloads.iter()) {
            let verified = extract_and_verify_from_stream(&mut vstream, total_len, rec).unwrap();
            assert_eq!(verified.bytes.as_slice(), *expected);
            assert!(verified.raw_piece_bytes_read < total_len);
        }

        // Spot-check container/compression types
        assert_eq!(reloaded[0].container_type, ContainerType::Tar);
        assert_eq!(reloaded[0].compression_flag, CompressionFlag::None);
        assert_eq!(reloaded[3].container_type, ContainerType::Zip);
        assert_eq!(reloaded[3].compression_flag, CompressionFlag::ZipDeflate);
        assert_eq!(reloaded[4].container_type, ContainerType::LooseFile);
        assert_eq!(reloaded[4].intra_piece_offset, 0); // aligned by BEP 47 pad file!
    }

    #[test]
    fn deferred_lfh_zip_tail_records_extract_and_verify_cleanly() {
        let dir = tempdir().unwrap();
        let data_root = dir.path().join("data");
        fs::create_dir_all(&data_root).unwrap();

        let p1 = b"Raw stored book inside remote ZIP archive ".repeat(500);
        let p2 = b"Deflate compressed monograph inside remote ZIP ".repeat(600);
        // `build_test_zip` deliberately adds a 4-byte LFH extra field absent from the CD!
        let zip_bytes = build_test_zip(&[
            ("books/stored_book.pdf", &p1, false),
            ("books/deflate_book.epub", &p2, true),
        ]);
        fs::write(data_root.join("remote.zip"), &zip_bytes).unwrap();

        let piece_len = 16_384u32;
        let mut pieces = Vec::new();
        for chunk in zip_bytes.chunks(piece_len as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let info = OwnedBencode::Dict(vec![
            (b"length".to_vec(), OwnedBencode::Int(zip_bytes.len() as i64)),
            (b"name".to_vec(), OwnedBencode::bytes("remote.zip")),
            (b"piece length".to_vec(), OwnedBencode::Int(piece_len as i64)),
            (b"pieces".to_vec(), OwnedBencode::Bytes(pieces)),
        ]);
        let torrent_bytes = OwnedBencode::Dict(vec![(b"info".to_vec(), info)]).encode();
        let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();

        // Simulate tail-only fetch (EOCD + CD only, never touching LFHs during indexing!)
        let file_len = zip_bytes.len() as u64;
        let tail_start = file_len.saturating_sub(ZIP_TAIL_WINDOW_MAX);
        let loc = locate_zip_central_directory_from_tail(
            &zip_bytes[tail_start as usize..],
            tail_start,
            file_len,
        )
        .unwrap();
        let (cd_offset, cd_size) = match loc {
            ZipTailLocation::CentralDirectory {
                cd_offset, cd_size, ..
            } => (cd_offset, cd_size),
            other => panic!("expected direct CentralDirectory, got {other:?}"),
        };
        let cd_entries = parse_zip_central_directory_bytes(
            &zip_bytes[cd_offset as usize..(cd_offset + cd_size) as usize],
            file_len,
        )
        .unwrap();
        assert_eq!(cd_entries.len(), 2);

        let records =
            build_zip_tail_records(&meta, &meta.files[0], &cd_entries, cd_offset, true).unwrap();
        assert!(records.iter().all(is_deferred_lfh_zip_record));

        let parquet_path = dir.path().join("tail_offsets.parquet");
        write_records_parquet(&parquet_path, &records).unwrap();
        let reloaded = read_records_parquet(&parquet_path).unwrap();
        assert_eq!(reloaded, records);

        let mut vstream = VirtualTorrentStream::open(&meta, &data_root).unwrap();
        let total_len = vstream.total_len();
        let v0 = extract_and_verify_from_stream(&mut vstream, total_len, &reloaded[0]).unwrap();
        let v1 = extract_and_verify_from_stream(&mut vstream, total_len, &reloaded[1]).unwrap();
        assert_eq!(v0.bytes, p1);
        assert_eq!(v1.bytes, p2);
    }
}
