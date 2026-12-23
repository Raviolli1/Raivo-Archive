"""Unit & integration tests for the Public-Domain Starter Catalog & Existing-Torrent Importer."""

from __future__ import annotations

import hashlib
import io
import json
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq

from curation_pipeline.starter_catalog import (
    CATALOG_ARROW_SCHEMA,
    import_container_offsets_parquet,
    import_magnets_csv,
    import_torrents_dir,
    main,
    normalize_gutenberg_authors,
    parse_arxiv_atom_xml,
    parse_gutenberg_csv,
    parse_infohash_or_magnet,
)


def _bencode(obj: object) -> bytes:
    if isinstance(obj, int):
        return f"i{obj}e".encode("ascii")
    if isinstance(obj, bytes):
        return f"{len(obj)}:".encode("ascii") + obj
    if isinstance(obj, str):
        b = obj.encode("utf-8")
        return f"{len(b)}:".encode("ascii") + b
    if isinstance(obj, list):
        return b"l" + b"".join(_bencode(x) for x in obj) + b"e"
    if isinstance(obj, dict):
        items = sorted(
            ((k.encode("utf-8") if isinstance(k, str) else k, v) for k, v in obj.items()),
            key=lambda kv: kv[0],
        )
        return b"d" + b"".join(_bencode(k) + _bencode(v) for k, v in items) + b"e"
    raise TypeError(type(obj))


def test_gutenberg_csv_parsing_normalizes_authors_titles_and_stem() -> None:
    sample_csv = (
        "Text#,Type,Issued,Title,Language,Authors,Subjects,LoCC,Bookshelves\r\n"
        '1342,Text,1998-06-01,"Pride and Prejudice\nA Novel",en,"Austen, Jane, 1775-1817",'
        '"England -- Fiction",PR,"Best Books Ever Listings; Classics of Literature"\r\n'
        '21076,Text,2007-04-12,The Elements of Euclid,en,"Euclid, fl. 300 B.C.",'
        '"Geometry -- Early works to 1800",QA,"Mathematics"\r\n'
        '99999,Sound,2009-01-01,Audio Reading,en,"Reader, Audio",Audio,PR,\r\n'
    )
    rows = parse_gutenberg_csv(io.StringIO(sample_csv))
    assert len(rows) == 2

    pride = rows[0]
    assert pride["work_cluster_id"] == "pg:1342"
    assert pride["title"] == "Pride and Prejudice — A Novel"
    assert pride["author"] == "Jane Austen"
    assert pride["format"] == "epub"
    assert pride["year"] == 1998
    assert pride["is_stem"] is False
    assert pride["oa_pdf_url"] == "https://www.gutenberg.org/ebooks/1342.epub3.images"
    assert pride["demand_score"] > 90.0

    euclid = rows[1]
    assert euclid["work_cluster_id"] == "pg:21076"
    assert euclid["is_stem"] is True
    assert normalize_gutenberg_authors("Darwin, Charles, 1809-1882") == "Charles Darwin"


def test_arxiv_atom_xml_parsing_extracts_pdf_doi_and_authors() -> None:
    xml_bytes = b"""<?xml version='1.0' encoding='UTF-8'?>
    <feed xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns="http://www.w3.org/2005/Atom">
      <entry>
        <id>http://arxiv.org/abs/2612.29405v2</id>
        <title>Minimal Front-Door
          Adjustment Sets</title>
        <published>2026-12-17T18:54:10Z</published>
        <arxiv:doi>10.1000/ARXIV.2612</arxiv:doi>
        <arxiv:primary_category term="cs.AI"/>
        <link href="http://arxiv.org/pdf/2612.29405v2" title="pdf" type="application/pdf"/>
        <author><name>Ada Lovelace</name></author>
        <author><name>Alan Turing</name></author>
      </entry>
    </feed>"""

    rows = parse_arxiv_atom_xml(xml_bytes)
    assert len(rows) == 1
    r = rows[0]
    assert r["work_cluster_id"] == "arxiv:2612.29405"
    assert r["title"] == "Minimal Front-Door — Adjustment Sets"
    assert r["author"] == "Ada Lovelace, Alan Turing"
    assert r["year"] == 2026
    assert r["doi"] == "10.1000/arxiv.2612"
    assert r["is_stem"] is True
    assert r["format"] == "pdf"
    assert r["oa_pdf_url"] == "https://arxiv.org/pdf/2612.29405v2"


def test_existing_torrents_dir_and_magnets_csv_and_container_offsets(tmp_path: Path) -> None:
    # 1. Existing .torrent file -> verify exact SHA-1 v1_infohash computation
    info_dict = {
        "length": 524288,
        "name": "On_The_Origin_Of_Species.epub",
        "piece length": 16384,
        "pieces": b"\xab" * 20,
    }
    expected_v1 = hashlib.sha1(_bencode(info_dict)).hexdigest()
    torrent_bytes = _bencode({"announce": "http://tracker.invalid", "info": info_dict})
    torrents_dir = tmp_path / "torrents"
    torrents_dir.mkdir()
    (torrents_dir / "origin.torrent").write_bytes(torrent_bytes)

    t_rows = import_torrents_dir(torrents_dir)
    assert len(t_rows) == 1
    assert t_rows[0]["v1_infohash"] == expected_v1
    assert t_rows[0]["format"] == "epub"
    assert t_rows[0]["filesize"] == 524288
    assert "Origin Of Species" in t_rows[0]["title"]

    # 2. Existing magnets CSV -> v1 btih + v2 btmh parsing
    v1_hex = "a" * 40
    v2_hex = "b" * 64
    assert parse_infohash_or_magnet(f"magnet:?xt=urn:btih:{v1_hex}") == (v1_hex, None)
    assert parse_infohash_or_magnet(f"magnet:?xt=urn:btmh:1220{v2_hex}") == (None, v2_hex)

    magnets_csv = tmp_path / "magnets.csv"
    magnets_csv.write_text(
        "title,author,format,language,year,magnet_or_infohash,oa_url,is_stem,collection\n"
        f"Principia Mathematica,Isaac Newton,pdf,la,1687,magnet:?xt=urn:btih:{v1_hex},,true,classics-bt\n",
        encoding="utf-8",
    )
    m_rows = import_magnets_csv(magnets_csv)
    assert len(m_rows) == 1
    assert m_rows[0]["v1_infohash"] == v1_hex
    assert m_rows[0]["is_stem"] is True

    # 3. Cold-tier container_offsets.parquet import hook
    cold_parquet = tmp_path / "container_offsets.parquet"
    cold_table = pa.table(
        {
            "torrent_name": ["legacy_pack_001"],
            "torrent_file_index": pa.array([0], type=pa.uint32()),
            "v1_infohash": ["c" * 40],
            "v2_infohash": ["f" * 64],
            "torrent_file_path": ["pack.tar"],
            "inner_path": ["books/relativity.pdf"],
            "container_type": pa.array([1], type=pa.uint8()),
            "piece_length": pa.array([262144], type=pa.uint32()),
            "torrent_total_length": pa.array([1048576], type=pa.uint64()),
            "start_piece": pa.array([0], type=pa.uint32()),
            "end_piece": pa.array([1], type=pa.uint32()),
            "piece_sha1_blob": pa.array([b"\x11" * 40], type=pa.binary()),
            "global_byte_offset": pa.array([512], type=pa.uint64()),
            "intra_piece_offset": pa.array([512], type=pa.uint32()),
            "container_byte_offset": pa.array([0], type=pa.uint64()),
            "byte_length": pa.array([4096], type=pa.uint64()),
            "uncompressed_length": pa.array([4096], type=pa.uint64()),
            "compression_flag": pa.array([0], type=pa.uint8()),
            "raw_compression_method": pa.array([0], type=pa.uint16()),
            "crc32": pa.array([12345], type=pa.uint32()),
            "file_sha256": ["d" * 64],
            "file_md5": ["1" * 32],
            "bt2_merkle_root": ["e" * 64],
        }
    )
    pq.write_table(cold_table, cold_parquet)
    c_rows = import_container_offsets_parquet(cold_parquet)
    assert len(c_rows) == 1
    assert c_rows[0]["has_container_offset"] is True
    assert c_rows[0]["v1_infohash"] == "c" * 40
    assert c_rows[0]["v2_infohash"] == "f" * 64
    assert c_rows[0]["file_md5"] == "1" * 32
    assert c_rows[0]["torrent_file_index"] == 0
    assert c_rows[0]["container_byte_offset"] == 0
    assert c_rows[0]["piece_sha1_blob"] == b"\x11" * 40

    # 4. Full CLI run combining all sources -> canonical Parquet matching Rust index-compiler schema
    pg_csv = tmp_path / "pg.csv"
    pg_csv.write_text(
        "Text#,Type,Issued,Title,Language,Authors,Subjects,LoCC,Bookshelves\n"
        '84,Text,1993-10-01,Frankenstein,en,"Shelley, Mary Wollstonecraft, 1797-1851",Fiction,PR,Classics\n',
        encoding="utf-8",
    )
    out_parquet = tmp_path / "core_manifest.parquet"
    summary_json = tmp_path / "summary.json"
    rc = main(
        [
            "--output",
            str(out_parquet),
            "--summary-json",
            str(summary_json),
            "--gutenberg-csv",
            str(pg_csv),
            "--skip-arxiv",
            "--skip-internet-archive",
            "--skip-oapen",
            "--skip-standard-ebooks",
            "--torrents-dir",
            str(torrents_dir),
            "--magnets-csv",
            str(magnets_csv),
            "--container-offsets",
            str(cold_parquet),
        ]
    )
    assert rc == 0
    written = pq.read_table(out_parquet)
    assert written.schema.names == CATALOG_ARROW_SCHEMA.names
    assert written.schema.types == CATALOG_ARROW_SCHEMA.types
    assert written.schema.field("container_type").type == pa.uint8()
    assert written.schema.field("piece_length").type == pa.uint32()
    assert written.schema.field("torrent_file_index").type == pa.uint32()
    assert written.schema.field("container_byte_offset").type == pa.uint64()
    assert written.schema.field("compression_flag").type == pa.uint8()
    assert written.schema.field("raw_compression_method").type == pa.uint16()
    assert written.schema.field("crc32").type == pa.uint32()
    assert written.num_rows == 4
    stats = json.loads(summary_json.read_text(encoding="utf-8"))
    assert stats["total_documents"] == 4
    assert stats["imported_torrents"] == 1
    assert stats["imported_magnets"] == 1
    assert stats["imported_container_slices"] == 1


def test_internet_archive_oapen_and_standard_ebooks_parsers(tmp_path: Path) -> None:
    from curation_pipeline.starter_catalog import (
        parse_internet_archive_json,
        parse_oapen_csv,
        parse_standard_ebooks_atom,
    )

    # 1. Internet Archive JSON -> extracts live btih v1_infohash + archive.org WebSeed
    ia_payload = json.dumps(
        {
            "response": {
                "docs": [
                    {
                        "identifier": "b24884431",
                        "title": "The Key of Solomon the King",
                        "creator": [
                            "Solomon, King of Israel. n 80024516",
                            "Mathers, S. L. MacGregor, 1854-1918",
                        ],
                        "year": "1889",
                        "language": "eng",
                        "btih": "15aa5c1135ff660c485793b5e57a90459d0ea54b",
                        "item_size": 11832387,
                        "downloads": 422932,
                    },
                    {
                        "identifier": "missing_btih_item",
                        "title": "Should Be Skipped",
                        "btih": "not-a-hash",
                    },
                ]
            }
        }
    ).encode("utf-8")
    ia_rows = parse_internet_archive_json(ia_payload, default_format="epub")
    assert len(ia_rows) == 1
    ia = ia_rows[0]
    assert ia["work_cluster_id"] == "ia:b24884431"
    assert ia["v1_infohash"] == "15aa5c1135ff660c485793b5e57a90459d0ea54b"
    assert ia["oa_pdf_url"] == "https://archive.org/download/b24884431/b24884431.epub"
    assert ia["language"] == "en"
    assert ia["year"] == 1889
    assert "n 80024516" not in (ia["author"] or "")

    # 2. OAPEN CSV -> filters dc.type==book, skips .pdf.jpg covers, cleans ORCIDs & ISBN/DOI
    oapen_csv = (
        "id,dc.type,dc.title,dc.contributor.author,dc.date.issued,dc.language,"
        "dc.subject.classification,BITSTREAM Download URL,BITSTREAM Download URL_2,"
        "BITSTREAM ISBN,oapen.identifier.doi\r\n"
        'id-1,chapter,Chapter Only,Smith,2022,English[eng],,https://library.oapen.org/bitstream/1.pdf,,,\r\n'
        'id-2,book,Cover Only Book,Jones,2022,English[eng],,https://library.oapen.org/bitstream/cover.pdf.jpg,,,\r\n'
        'id-3,book,Quantum Algorithms Open Textbook,'
        '"Voigts, Gunda::0000-0002-5391-6683::600||Turing, Alan::0000-0001-0000-0000::600",'
        '2024,German[ger],"thema EDItEUR::P Mathematics and Science::PB Mathematics",'
        'https://library.oapen.org/bitstream/cover.pdf.jpg,'
        'https://library.oapen.org/bitstream/20.500.12657/60336/1/9783847408130.pdf,'
        '9783847408130,10.3224/84740813\r\n'
    )
    oa_rows = parse_oapen_csv(io.StringIO(oapen_csv), limit=100)
    assert len(oa_rows) == 1
    oa = oa_rows[0]
    assert oa["isbn13"] == "9783847408130"
    assert oa["doi"] == "10.3224/84740813"
    assert oa["author"] == "Gunda Voigts, Alan Turing"
    assert oa["language"] == "de"
    assert oa["is_stem"] is True
    assert oa["oa_pdf_url"].endswith("9783847408130.pdf")

    # 3. Standard Ebooks Atom XML -> extracts clean EPUB download link
    se_xml = b"""<?xml version="1.0" encoding="utf-8"?>
    <feed xmlns="http://www.w3.org/2005/Atom">
      <entry>
        <id>https://standardebooks.org/ebooks/mary-shelley/frankenstein</id>
        <title>Frankenstein</title>
        <author><name>Mary Shelley</name></author>
        <published>2025-10-31T00:00:00Z</published>
      </entry>
    </feed>"""
    se_rows = parse_standard_ebooks_atom(se_xml)
    assert len(se_rows) == 1
    assert se_rows[0]["work_cluster_id"] == "se:mary-shelley/frankenstein"
    assert se_rows[0]["oa_pdf_url"].endswith("mary-shelley_frankenstein.epub?source=download")

    # 4. Offline CLI run uniting IA + OAPEN + Standard Ebooks cleanly
    ia_file = tmp_path / "ia.json"
    ia_file.write_bytes(ia_payload)
    oapen_file = tmp_path / "oapen.csv"
    oapen_file.write_text(oapen_csv, encoding="utf-8")
    se_file = tmp_path / "se.xml"
    se_file.write_bytes(se_xml)
    out_pq = tmp_path / "expanded.parquet"
    sum_json = tmp_path / "expanded_summary.json"
    rc = main(
        [
            "--output",
            str(out_pq),
            "--summary-json",
            str(sum_json),
            "--skip-gutenberg",
            "--skip-arxiv",
            "--ia-json",
            str(ia_file),
            "--oapen-csv",
            str(oapen_file),
            "--standard-ebooks-xml",
            str(se_file),
        ]
    )
    assert rc == 0
    stats = json.loads(sum_json.read_text(encoding="utf-8"))
    assert stats["internet_archive_bt_books"] == 1
    assert stats["oapen_oa_books"] == 1
    assert stats["standard_ebooks"] == 1
    assert stats["total_documents"] == 3
