"""Reproducible Public-Domain Starter Catalog & Existing-Torrent Importer.

Builds a canonical `core_manifest.parquet` consumable directly by `search-index compile`
(and signable by `curator-cli sign`) from:

1. Full Project Gutenberg catalog (`pg_catalog.csv.gz`, ~75,000 public-domain EPUBs)
2. Curated arXiv open-access STEM papers (Atom API, direct PDF links)
3. Existing torrents via three drop-in hooks:
   - `--container-offsets <parquet>` (output of `container-indexer` for legacy v1 TAR/ZIP packs)
   - `--torrents-dir <dir>` (walks existing `.torrent` files and computes exact v1/v2 infohashes)
   - `--magnets-csv <csv>` (imports existing `magnet:?` / infohash / open-access lists)
"""

from __future__ import annotations

import argparse
import csv
import gzip
import hashlib
import io
import json
import math
import re
import sys
import time
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable, Sequence

import pyarrow as pa
import pyarrow.parquet as pq

GUTENBERG_CATALOG_URL = "https://www.gutenberg.org/cache/epub/feeds/pg_catalog.csv.gz"
ARXIV_API_URL = "https://export.arxiv.org/api/query"
INTERNET_ARCHIVE_SEARCH_URL = "https://archive.org/advancedsearch.php"
OAPEN_CSV_URL = "https://library.oapen.org/download-export?format=csv"
STANDARD_EBOOKS_ATOM_URL = "https://standardebooks.org/feeds/atom/new-releases"
USER_AGENT = "raivo-archive-catalog-builder/0.5 (+https://github.com/Raviolli1/Raivo-Archive)"

DEFAULT_ARXIV_CATEGORIES: tuple[str, ...] = (
    "cs.AI",
    "cs.DS",
    "cs.LG",
    "cs.CR",
    "math.NT",
    "math.CO",
    "quant-ph",
    "astro-ph",
    "cond-mat",
    "q-bio",
)

STEM_LOCC_PREFIXES: tuple[str, ...] = ("Q", "R", "S", "T")
BOOK_EXTENSIONS: set[str] = {"epub", "pdf", "djvu", "mobi", "azw3", "fb2", "cbz", "cbr", "txt"}

_ISO_LANG_MAP: dict[str, str] = {
    "eng": "en",
    "english": "en",
    "ger": "de",
    "deu": "de",
    "german": "de",
    "fre": "fr",
    "fra": "fr",
    "french": "fr",
    "spa": "es",
    "spanish": "es",
    "ita": "it",
    "italian": "it",
    "por": "pt",
    "portuguese": "pt",
    "dut": "nl",
    "nld": "nl",
    "dutch": "nl",
    "rus": "ru",
    "russian": "ru",
    "lat": "la",
    "latin": "la",
    "grc": "el",
    "gre": "el",
    "ell": "el",
    "zho": "zh",
    "chi": "zh",
    "jpn": "ja",
}

_DATE_SUFFIX_RE = re.compile(
    r",?\s*(?:(?:ca\.|c\.|fl\.|b\.|d\.)\s*)?\d{3,4}\??\s*-\s*(?:\d{0,4}\??)?\s*$"
)
_BARE_YEAR_RE = re.compile(r"\b(1[4-9]\d{2}|20[0-2]\d)\b")
_BTIH_RE = re.compile(r"xt=urn:btih:([0-9a-fA-F]{40})", re.IGNORECASE)
_BTMH_RE = re.compile(r"xt=urn:btmh:1220([0-9a-fA-F]{64})", re.IGNORECASE)
_HEX40_RE = re.compile(r"^[0-9a-fA-F]{40}$")
_ISBN13_RE = re.compile(r"(97[89][\d\-]{10,16})")
_DOI_RE = re.compile(r"(10\.\d{4,9}/[^\s;,\]]+)", re.IGNORECASE)
_LOC_AUTH_SUFFIX_RE = re.compile(r"\.\s*[a-z]{1,3}\s+\d{6,10}\s*$", re.IGNORECASE)

CATALOG_ARROW_SCHEMA = pa.schema(
    [
        ("work_cluster_id", pa.string()),
        ("title", pa.string()),
        ("author", pa.string()),
        ("isbn13", pa.string()),
        ("doi", pa.string()),
        ("language", pa.string()),
        ("format", pa.string()),
        ("year", pa.int64()),
        ("is_stem", pa.bool_()),
        ("filesize", pa.uint64()),
        ("demand_score", pa.float64()),
        ("file_sha256", pa.string()),
        ("file_md5", pa.string()),
        ("bt2_merkle_root", pa.string()),
        ("v1_infohash", pa.string()),
        ("v2_infohash", pa.string()),
        ("collection", pa.string()),
        ("oa_pdf_url", pa.string()),
        ("has_container_offset", pa.bool_()),
        ("torrent_name", pa.string()),
        ("torrent_file_index", pa.uint32()),
        ("torrent_file_path", pa.string()),
        ("inner_path", pa.string()),
        ("container_type", pa.uint8()),
        ("piece_length", pa.uint32()),
        ("torrent_total_length", pa.uint64()),
        ("start_piece", pa.uint32()),
        ("end_piece", pa.uint32()),
        ("piece_sha1_blob", pa.binary()),
        ("global_byte_offset", pa.uint64()),
        ("intra_piece_offset", pa.uint32()),
        ("container_byte_offset", pa.uint64()),
        ("byte_length", pa.uint64()),
        ("uncompressed_length", pa.uint64()),
        ("compression_flag", pa.uint8()),
        ("raw_compression_method", pa.uint16()),
        ("crc32", pa.uint32()),
    ]
)


def _blank_row(
    *,
    work_cluster_id: str,
    title: str,
    format_name: str,
    author: str | None = None,
    isbn13: str | None = None,
    doi: str | None = None,
    language: str | None = "en",
    year: int | None = None,
    is_stem: bool = False,
    filesize: int = 0,
    demand_score: float = 10.0,
    file_sha256: str | None = None,
    file_md5: str | None = None,
    bt2_merkle_root: str | None = None,
    v1_infohash: str | None = None,
    v2_infohash: str | None = None,
    collection: str | None = None,
    oa_pdf_url: str | None = None,
) -> dict[str, Any]:
    return {
        "work_cluster_id": work_cluster_id,
        "title": title,
        "author": author,
        "isbn13": isbn13,
        "doi": doi,
        "language": language,
        "format": format_name.lower(),
        "year": year,
        "is_stem": bool(is_stem),
        "filesize": max(0, int(filesize)),
        "demand_score": float(demand_score),
        "file_sha256": file_sha256,
        "file_md5": file_md5,
        "bt2_merkle_root": bt2_merkle_root,
        "v1_infohash": v1_infohash,
        "v2_infohash": v2_infohash,
        "collection": collection,
        "oa_pdf_url": oa_pdf_url,
        "has_container_offset": False,
        "torrent_name": None,
        "torrent_file_index": None,
        "torrent_file_path": None,
        "inner_path": None,
        "container_type": None,
        "piece_length": None,
        "torrent_total_length": None,
        "start_piece": None,
        "end_piece": None,
        "piece_sha1_blob": None,
        "global_byte_offset": None,
        "intra_piece_offset": None,
        "container_byte_offset": None,
        "byte_length": None,
        "uncompressed_length": None,
        "compression_flag": None,
        "raw_compression_method": None,
        "crc32": None,
    }


def normalize_whitespace(text: str | None) -> str:
    if not text:
        return ""
    lines = [part.strip() for part in text.replace("\r\n", "\n").split("\n") if part.strip()]
    if not lines:
        return ""
    return re.sub(r"\s+", " ", " — ".join(lines)).strip()


def normalize_gutenberg_authors(raw: str | None) -> str | None:
    if not raw or not raw.strip():
        return None
    cleaned: list[str] = []
    for entry in raw.split(";"):
        person = entry.strip()
        if not person:
            continue
        # Strip role brackets like "[Illustrator]" or "[Translator]"
        person = re.sub(r"\s*\[[^\]]+\]\s*", " ", person).strip()
        person = _DATE_SUFFIX_RE.sub("", person).strip(" ,")
        if not person:
            continue
        # Convert "Austen, Jane" -> "Jane Austen" when single surname/given-name pair
        parts = [p.strip() for p in person.split(",") if p.strip()]
        if len(parts) == 2 and not any(tok in parts[1].lower() for tok in ("jr", "sr", "iii", "iv")):
            person = f"{parts[1]} {parts[0]}"
        elif len(parts) > 2:
            person = f"{parts[1]} {parts[0]}"
        if person and person not in cleaned:
            cleaned.append(person)
    if not cleaned:
        return None
    if len(cleaned) > 4:
        return ", ".join(cleaned[:4]) + " et al."
    return ", ".join(cleaned)


def is_gutenberg_stem(locc: str | None, subjects: str | None, bookshelves: str | None) -> bool:
    if locc:
        for code in locc.split(";"):
            tok = code.strip().upper()
            if tok and tok[0] in STEM_LOCC_PREFIXES:
                return True
    combined = f"{subjects or ''} {bookshelves or ''}".lower()
    for kw in (
        "mathematics",
        "physics",
        "chemistry",
        "astronomy",
        "biology",
        "engineering",
        "geometry",
        "calculus",
        "medicine",
    ):
        if kw in combined:
            return True
    return False


def parse_gutenberg_csv(csv_stream: io.TextIOBase, limit: int = 0) -> list[dict[str, Any]]:
    """Parses Project Gutenberg's `pg_catalog.csv` stream into canonical catalog rows."""
    rows: list[dict[str, Any]] = []
    reader = csv.DictReader(csv_stream)
    for rec in reader:
        if (rec.get("Type") or "").strip() != "Text":
            continue
        raw_id = (rec.get("Text#") or "").strip()
        if not raw_id.isdigit():
            continue
        ebook_id = int(raw_id)
        title = normalize_whitespace(rec.get("Title"))
        if not title:
            continue

        author = normalize_gutenberg_authors(rec.get("Authors"))
        lang_raw = (rec.get("Language") or "").strip().lower()
        language = lang_raw.split(";")[0].strip() if lang_raw else None
        if language and len(language) > 8:
            language = language[:8]

        issued = (rec.get("Issued") or "").strip()
        year: int | None = None
        if len(issued) >= 4 and issued[:4].isdigit():
            year = int(issued[:4])
        else:
            m = _BARE_YEAR_RE.search(title)
            if m:
                year = int(m.group(1))

        locc = rec.get("LoCC")
        subjects = rec.get("Subjects")
        bookshelves = rec.get("Bookshelves")
        stem = is_gutenberg_stem(locc, subjects, bookshelves)

        # Boost iconic classics & curated bookshelves so default discovery surfaces great works
        score = 40.0
        if ebook_id <= 2000:
            score += 35.0
        elif ebook_id <= 10000:
            score += 20.0
        elif ebook_id <= 30000:
            score += 10.0
        if bookshelves and "best books ever" in bookshelves.lower():
            score += 25.0
        elif bookshelves and "classics of literature" in bookshelves.lower():
            score += 15.0
        if stem:
            score += 5.0

        rows.append(
            _blank_row(
                work_cluster_id=f"pg:{ebook_id}",
                title=title,
                author=author,
                language=language or "en",
                format_name="epub",
                year=year,
                is_stem=stem,
                filesize=450_000,
                demand_score=score,
                collection="project-gutenberg",
                oa_pdf_url=f"https://www.gutenberg.org/ebooks/{ebook_id}.epub3.images",
            )
        )
        if limit > 0 and len(rows) >= limit:
            break
    return rows


def fetch_gutenberg_rows(
    local_csv: Path | None = None,
    limit: int = 0,
    timeout: int = 60,
) -> list[dict[str, Any]]:
    if local_csv is not None:
        if local_csv.suffix == ".gz":
            with gzip.open(local_csv, "rt", encoding="utf-8", errors="replace", newline="") as f:
                return parse_gutenberg_csv(f, limit=limit)
        with local_csv.open("r", encoding="utf-8", errors="replace", newline="") as f:
            return parse_gutenberg_csv(f, limit=limit)

    req = urllib.request.Request(GUTENBERG_CATALOG_URL, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        gz_bytes = resp.read()
    with gzip.GzipFile(fileobj=io.BytesIO(gz_bytes)) as gz:
        text_stream = io.TextIOWrapper(gz, encoding="utf-8", errors="replace", newline="")
        return parse_gutenberg_csv(text_stream, limit=limit)


def parse_arxiv_atom_xml(xml_bytes: bytes) -> list[dict[str, Any]]:
    """Parses an arXiv Atom 1.0 API response into canonical open-access STEM PDF rows."""
    ns = {
        "atom": "http://www.w3.org/2005/Atom",
        "arxiv": "http://arxiv.org/schemas/atom",
    }
    root = ET.fromstring(xml_bytes)
    rows: list[dict[str, Any]] = []
    for entry in root.findall("atom:entry", ns):
        id_text = (entry.findtext("atom:id", default="", namespaces=ns) or "").strip()
        if "/abs/" not in id_text:
            continue
        versioned_id = id_text.rsplit("/abs/", 1)[1].strip()
        if not versioned_id:
            continue
        canonical_id = re.sub(r"v\d+$", "", versioned_id)

        title = normalize_whitespace(entry.findtext("atom:title", default="", namespaces=ns))
        if not title:
            continue

        authors: list[str] = []
        for auth_el in entry.findall("atom:author", ns):
            name = normalize_whitespace(auth_el.findtext("atom:name", default="", namespaces=ns))
            if name:
                authors.append(name)
        if not authors:
            author_str = None
        elif len(authors) > 4:
            author_str = ", ".join(authors[:4]) + " et al."
        else:
            author_str = ", ".join(authors)

        published = (entry.findtext("atom:published", default="", namespaces=ns) or "").strip()
        year = int(published[:4]) if len(published) >= 4 and published[:4].isdigit() else None

        doi_raw = (entry.findtext("arxiv:doi", default="", namespaces=ns) or "").strip().lower()
        doi = doi_raw or None

        prim_el = entry.find("arxiv:primary_category", ns)
        primary_cat = prim_el.attrib.get("term", "stem") if prim_el is not None else "stem"

        pdf_url = f"https://arxiv.org/pdf/{canonical_id}.pdf"
        for link in entry.findall("atom:link", ns):
            if link.attrib.get("title") == "pdf" and link.attrib.get("href"):
                href = link.attrib["href"].strip()
                if href.startswith("http://"):
                    href = "https://" + href[len("http://") :]
                pdf_url = href
                break

        rows.append(
            _blank_row(
                work_cluster_id=f"arxiv:{canonical_id}",
                title=title,
                author=author_str,
                doi=doi,
                language="en",
                format_name="pdf",
                year=year,
                is_stem=True,
                filesize=1_800_000,
                demand_score=85.0 if doi else 72.0,
                collection=f"arxiv:{primary_cat}",
                oa_pdf_url=pdf_url,
            )
        )
    return rows


def fetch_arxiv_rows(
    categories: Sequence[str] = DEFAULT_ARXIV_CATEGORIES,
    per_category: int = 300,
    xml_dir: Path | None = None,
    delay_secs: float = 3.1,
    timeout: int = 45,
) -> list[dict[str, Any]]:
    dedup: dict[str, dict[str, Any]] = {}

    if xml_dir is not None:
        for xml_path in sorted(xml_dir.glob("*.xml")):
            for row in parse_arxiv_atom_xml(xml_path.read_bytes()):
                dedup.setdefault(row["work_cluster_id"], row)
        return list(dedup.values())

    if per_category <= 0:
        return []

    for idx, cat in enumerate(categories):
        if idx > 0 and delay_secs > 0:
            time.sleep(delay_secs)
        query = urllib.parse.urlencode(
            {
                "search_query": f"cat:{cat}",
                "start": 0,
                "max_results": per_category,
                "sortBy": "submittedDate",
                "sortOrder": "descending",
            }
        )
        url = f"{ARXIV_API_URL}?{query}"
        req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                xml_bytes = resp.read()
            parsed = parse_arxiv_atom_xml(xml_bytes)
            for row in parsed:
                dedup.setdefault(row["work_cluster_id"], row)
            print(f"[arxiv] {cat}: +{len(parsed)} entries (unique total={len(dedup)})", file=sys.stderr)
        except Exception as exc:
            print(f"[arxiv] warning: category {cat} failed ({exc}); continuing", file=sys.stderr)
    return list(dedup.values())


# ----------------------------------------------------------------------------
# Pure-Python Minimal Bencode Decoder (for --torrents-dir Existing Torrent Hook)
# ----------------------------------------------------------------------------


@dataclass
class _BencodeSpan:
    value: Any
    start: int
    end: int


def _bdecode_at(buf: bytes, pos: int) -> _BencodeSpan:
    if pos >= len(buf):
        raise ValueError("unexpected EOF in bencode stream")
    ch = buf[pos : pos + 1]
    if ch == b"i":
        end = buf.index(b"e", pos + 1)
        return _BencodeSpan(int(buf[pos + 1 : end]), pos, end + 1)
    if ch == b"l":
        cur = pos + 1
        items = []
        while buf[cur : cur + 1] != b"e":
            item = _bdecode_at(buf, cur)
            items.append(item.value)
            cur = item.end
        return _BencodeSpan(items, pos, cur + 1)
    if ch == b"d":
        cur = pos + 1
        out: dict[bytes, _BencodeSpan] = {}
        while buf[cur : cur + 1] != b"e":
            k_span = _bdecode_at(buf, cur)
            if not isinstance(k_span.value, bytes):
                raise ValueError("bencode dict key must be bytes")
            v_span = _bdecode_at(buf, k_span.end)
            out[k_span.value] = v_span
            cur = v_span.end
        return _BencodeSpan(out, pos, cur + 1)
    if ch.isdigit():
        colon = buf.index(b":", pos)
        length = int(buf[pos:colon])
        start_val = colon + 1
        end_val = start_val + length
        if end_val > len(buf):
            raise ValueError("truncated bencode byte string")
        return _BencodeSpan(buf[start_val:end_val], pos, end_val)
    raise ValueError(f"invalid bencode token {ch!r} at offset {pos}")


def _unwrap_bencode(val: Any) -> Any:
    if isinstance(val, _BencodeSpan):
        return _unwrap_bencode(val.value)
    if isinstance(val, dict):
        return {k: _unwrap_bencode(v) for k, v in val.items()}
    if isinstance(val, list):
        return [_unwrap_bencode(x) for x in val]
    return val


def parse_torrent_file_to_row(torrent_path: Path) -> dict[str, Any] | None:
    """Extracts canonical catalog metadata + exact v1/v2 infohashes from an existing `.torrent`."""
    raw = torrent_path.read_bytes()
    root_span = _bdecode_at(raw, 0)
    if not isinstance(root_span.value, dict) or b"info" not in root_span.value:
        return None

    info_span: _BencodeSpan = root_span.value[b"info"]
    info_raw_bytes = raw[info_span.start : info_span.end]
    info_dict = _unwrap_bencode(info_span)
    if not isinstance(info_dict, dict):
        return None

    has_v1 = b"pieces" in info_dict
    has_v2 = info_dict.get(b"meta version") == 2 or b"file tree" in info_dict
    v1_infohash = hashlib.sha1(info_raw_bytes).hexdigest() if has_v1 else None
    v2_infohash = hashlib.sha256(info_raw_bytes).hexdigest() if has_v2 else None
    if not v1_infohash and not v2_infohash:
        v1_infohash = hashlib.sha1(info_raw_bytes).hexdigest()

    raw_name = info_dict.get(b"name", torrent_path.stem.encode("utf-8"))
    name_str = raw_name.decode("utf-8", errors="replace") if isinstance(raw_name, bytes) else str(raw_name)

    filesize = 0
    detected_ext = ""
    if isinstance(info_dict.get(b"length"), int):
        filesize = int(info_dict[b"length"])
        ext = Path(name_str).suffix.lstrip(".").lower()
        if ext in BOOK_EXTENSIONS:
            detected_ext = ext
    elif isinstance(info_dict.get(b"files"), list):
        best_len = 0
        for fentry in info_dict[b"files"]:
            if not isinstance(fentry, dict):
                continue
            flen = int(fentry.get(b"length", 0))
            filesize += flen
            parts = fentry.get(b"path") or []
            if parts:
                last = parts[-1].decode("utf-8", errors="replace") if isinstance(parts[-1], bytes) else str(parts[-1])
                ext = Path(last).suffix.lstrip(".").lower()
                if ext in BOOK_EXTENSIONS and flen >= best_len:
                    best_len = flen
                    detected_ext = ext

    fmt = detected_ext or "epub"
    title = Path(name_str).stem.replace("_", " ").replace(".", " ").strip() or name_str
    title = re.sub(r"\s+", " ", title)

    oa_url: str | None = None
    url_list = _unwrap_bencode(root_span.value.get(b"url-list")) if b"url-list" in root_span.value else None
    if isinstance(url_list, bytes):
        oa_url = url_list.decode("utf-8", errors="ignore").strip() or None
    elif isinstance(url_list, list) and url_list and isinstance(url_list[0], bytes):
        oa_url = url_list[0].decode("utf-8", errors="ignore").strip() or None

    wid = f"bt2:{v2_infohash[:24]}" if v2_infohash else f"bt1:{v1_infohash}"
    return _blank_row(
        work_cluster_id=wid,
        title=title,
        format_name=fmt,
        language="en",
        filesize=filesize,
        demand_score=75.0,
        v1_infohash=v1_infohash,
        v2_infohash=v2_infohash,
        collection="imported-torrents",
        oa_pdf_url=oa_url,
    )


def import_torrents_dir(torrents_dir: Path) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for p in sorted(torrents_dir.rglob("*.torrent")):
        try:
            row = parse_torrent_file_to_row(p)
            if row is not None:
                rows.append(row)
        except Exception as exc:
            print(f"[torrents-dir] warning: skipping {p.name} ({exc})", file=sys.stderr)
    return rows


def parse_infohash_or_magnet(raw: str | None) -> tuple[str | None, str | None]:
    """Extracts `(v1_infohash, v2_infohash)` from a magnet URI or bare v1/v2 hex hash."""
    if not raw or not raw.strip():
        return None, None
    s = raw.strip()
    v1 = None
    v2 = None
    m1 = _BTIH_RE.search(s)
    if m1:
        v1 = m1.group(1).lower()
    m2 = _BTMH_RE.search(s)
    if m2:
        v2 = m2.group(1).lower()
    if v1 or v2:
        return v1, v2

    stripped = s.removeprefix("urn:btmh:1220").removeprefix("btmh:1220").removeprefix("urn:btih:").removeprefix("btih:")
    if len(stripped) == 64 and all(c in "0123456789abcdefABCDEF" for c in stripped):
        return None, stripped.lower()
    if len(stripped) == 40 and all(c in "0123456789abcdefABCDEF" for c in stripped):
        return stripped.lower(), None
    return None, None


def import_magnets_csv(csv_path: Path) -> list[dict[str, Any]]:
    """Imports existing magnets/infohashes/open-access URLs from a simple CSV file.

    Supported columns:
    `title,author,format,language,year,magnet_or_infohash,oa_url,file_sha256,is_stem,collection,filesize,isbn13,doi`
    """
    rows: list[dict[str, Any]] = []
    with csv_path.open("r", encoding="utf-8", errors="replace", newline="") as f:
        reader = csv.DictReader(f)
        for idx, rec in enumerate(reader, start=1):
            title = normalize_whitespace(rec.get("title"))
            if not title:
                continue
            v1, v2 = parse_infohash_or_magnet(
                rec.get("magnet_or_infohash") or rec.get("magnet") or rec.get("infohash")
            )
            oa_url = (rec.get("oa_url") or rec.get("oa_pdf_url") or "").strip() or None
            sha = (rec.get("file_sha256") or "").strip().lower() or None
            if not (v1 or v2 or oa_url):
                continue

            year_str = (rec.get("year") or "").strip()
            year = int(year_str) if year_str.isdigit() else None
            fsize_str = (rec.get("filesize") or "").strip()
            filesize = int(fsize_str) if fsize_str.isdigit() else 0
            stem_str = (rec.get("is_stem") or "").strip().lower()
            is_stem = stem_str in {"1", "true", "yes", "y"}

            wid_seed = sha or v2 or v1 or f"csv-{idx}-{title}"
            wid = f"ext:{hashlib.sha256(wid_seed.encode('utf-8')).hexdigest()[:20]}"
            rows.append(
                _blank_row(
                    work_cluster_id=wid,
                    title=title,
                    author=normalize_whitespace(rec.get("author")) or None,
                    isbn13=(rec.get("isbn13") or "").strip() or None,
                    doi=(rec.get("doi") or "").strip().lower() or None,
                    language=(rec.get("language") or "en").strip().lower() or "en",
                    format_name=(rec.get("format") or "epub").strip().lower() or "epub",
                    year=year,
                    is_stem=is_stem,
                    filesize=filesize,
                    demand_score=80.0,
                    file_sha256=sha,
                    v1_infohash=v1,
                    v2_infohash=v2,
                    collection=(rec.get("collection") or "community-magnets").strip(),
                    oa_pdf_url=oa_url,
                )
            )
    return rows


def import_container_offsets_parquet(parquet_path: Path) -> list[dict[str, Any]]:
    """Imports Cold-tier surgical piece-slice records produced by `container-indexer`."""
    table = pq.read_table(parquet_path)
    py_rows = table.to_pylist()
    out: list[dict[str, Any]] = []
    for idx, rec in enumerate(py_rows):
        inner = str(rec.get("inner_path") or rec.get("torrent_file_path") or f"item-{idx}")
        stem_name = Path(inner).stem.replace("_", " ").strip() or inner
        ext = Path(inner).suffix.lstrip(".").lower() or "bin"
        file_sha = rec.get("file_sha256")
        if isinstance(file_sha, bytes):
            file_sha = file_sha.hex()
        bt2_root = rec.get("bt2_merkle_root")
        if isinstance(bt2_root, bytes):
            bt2_root = bt2_root.hex()
        v1_ih = rec.get("v1_infohash")
        if isinstance(v1_ih, bytes):
            v1_ih = v1_ih.hex()
        v2_ih = rec.get("v2_infohash")
        if isinstance(v2_ih, bytes):
            v2_ih = v2_ih.hex()
        file_md5 = rec.get("file_md5")
        if isinstance(file_md5, bytes):
            file_md5 = file_md5.hex()

        row = _blank_row(
            work_cluster_id=f"cold:{file_sha[:20]}" if file_sha else f"cold:{v1_ih or idx}:{idx}",
            title=str(rec.get("title") or stem_name),
            author=rec.get("author"),
            language=rec.get("language") or "en",
            format_name=ext,
            filesize=int(rec.get("uncompressed_length") or rec.get("byte_length") or 0),
            demand_score=65.0,
            file_sha256=file_sha,
            file_md5=file_md5,
            bt2_merkle_root=bt2_root,
            v1_infohash=v1_ih,
            v2_infohash=v2_ih,
            collection=str(rec.get("torrent_name") or "legacy-v1-containers"),
        )
        row.update(
            {
                "has_container_offset": True,
                "torrent_name": rec.get("torrent_name"),
                "torrent_file_index": rec.get("torrent_file_index"),
                "torrent_file_path": rec.get("torrent_file_path"),
                "inner_path": rec.get("inner_path"),
                "container_type": rec.get("container_type"),
                "piece_length": rec.get("piece_length"),
                "torrent_total_length": rec.get("torrent_total_length"),
                "start_piece": rec.get("start_piece"),
                "end_piece": rec.get("end_piece"),
                "piece_sha1_blob": rec.get("piece_sha1_blob"),
                "global_byte_offset": rec.get("global_byte_offset"),
                "intra_piece_offset": rec.get("intra_piece_offset"),
                "container_byte_offset": rec.get("container_byte_offset"),
                "byte_length": rec.get("byte_length"),
                "uncompressed_length": rec.get("uncompressed_length"),
                "compression_flag": rec.get("compression_flag"),
                "raw_compression_method": rec.get("raw_compression_method"),
                "crc32": rec.get("crc32"),
            }
        )
        out.append(row)
    return out


# ----------------------------------------------------------------------------
# Internet Archive Public-Domain Books with Live BitTorrent Swarms (`btih`)
# ----------------------------------------------------------------------------


def normalize_iso_language(raw: Any) -> str:
    if isinstance(raw, list):
        raw = raw[0] if raw else ""
    text = str(raw or "").strip()
    if not text:
        return "en"
    # Handle OAPEN "English[eng]" or "German[ger]"
    if "[" in text and "]" in text:
        bracketed = text.split("[", 1)[1].split("]", 1)[0].strip().lower()
        if bracketed:
            return _ISO_LANG_MAP.get(bracketed, bracketed[:8])
    token = re.split(r"[\s;,_\-/]+", text.lower())[0]
    if not token:
        return "en"
    return _ISO_LANG_MAP.get(token, token[:8])


def normalize_ia_creator(raw: Any) -> str | None:
    items = raw if isinstance(raw, list) else ([raw] if raw else [])
    cleaned: list[str] = []
    for item in items:
        s = normalize_whitespace(str(item or ""))
        if not s:
            continue
        s = _LOC_AUTH_SUFFIX_RE.sub("", s).strip(" ,.")
        s = _DATE_SUFFIX_RE.sub("", s).strip(" ,.")
        if s and s not in cleaned:
            cleaned.append(s)
    if not cleaned:
        return None
    if len(cleaned) > 3:
        return ", ".join(cleaned[:3]) + " et al."
    return ", ".join(cleaned)


def parse_internet_archive_json(
    payload_bytes: bytes,
    default_format: str = "epub",
) -> list[dict[str, Any]]:
    """Parses Internet Archive `advancedsearch.php` JSON into canonical rows carrying BOTH
    live BitTorrent v1 infohashes (`btih`) and direct `archive.org/download/` WebSeed URLs."""
    data = json.loads(payload_bytes.decode("utf-8", errors="replace"))
    docs = data.get("response", {}).get("docs", [])
    rows: list[dict[str, Any]] = []
    fmt = default_format.lower().strip() or "epub"

    for doc in docs:
        if not isinstance(doc, dict):
            continue
        ident = str(doc.get("identifier") or "").strip()
        if not ident or "/" in ident or " " in ident:
            continue
        raw_title = doc.get("title")
        if isinstance(raw_title, list):
            raw_title = raw_title[0] if raw_title else ""
        title = normalize_whitespace(str(raw_title or ""))
        if not title:
            continue

        btih_raw = doc.get("btih")
        if isinstance(btih_raw, list):
            btih_raw = btih_raw[0] if btih_raw else ""
        btih_str = str(btih_raw or "").strip().lower()
        v1_infohash = btih_str if _HEX40_RE.match(btih_str) else None
        if not v1_infohash:
            continue

        author = normalize_ia_creator(doc.get("creator"))
        lang = normalize_iso_language(doc.get("language"))

        year: int | None = None
        for yfield in ("year", "date"):
            yval = doc.get(yfield)
            if isinstance(yval, list):
                yval = yval[0] if yval else None
            if yval is not None:
                m = _BARE_YEAR_RE.search(str(yval))
                if m:
                    year = int(m.group(1))
                    break

        try:
            downloads = max(0, int(doc.get("downloads") or 0))
        except (TypeError, ValueError):
            downloads = 0
        try:
            item_size = max(0, int(doc.get("item_size") or 0))
        except (TypeError, ValueError):
            item_size = 0

        subj = doc.get("subject")
        subj_str = " ".join(subj) if isinstance(subj, list) else str(subj or "")
        stem = is_gutenberg_stem(None, f"{subj_str} {title}", None)

        # Download-popularity demand score (62..108) boosted by live BitTorrent availability
        score = 62.0 + min(42.0, math.log10(downloads + 1.0) * 7.5)
        if fmt == "epub":
            score += 4.0

        oa_url = f"https://archive.org/download/{ident}/{ident}.{fmt}"
        rows.append(
            _blank_row(
                work_cluster_id=f"ia:{ident}",
                title=title,
                author=author,
                language=lang,
                format_name=fmt,
                year=year,
                is_stem=stem,
                filesize=item_size,
                demand_score=round(score, 2),
                v1_infohash=v1_infohash,
                collection="internet-archive-pd-bt",
                oa_pdf_url=oa_url,
            )
        )
    return rows


def fetch_internet_archive_pd_rows(
    limit: int = 15000,
    local_json: Path | None = None,
    timeout: int = 45,
) -> list[dict[str, Any]]:
    if local_json is not None:
        rows = parse_internet_archive_json(local_json.read_bytes(), default_format="epub")
        return rows[:limit] if limit > 0 else rows

    if limit <= 0:
        return []

    dedup: dict[str, dict[str, Any]] = {}
    epub_target = max(1, limit // 2)
    pdf_target = max(0, limit - epub_target)

    queries: list[tuple[str, str, int]] = [
        (
            'mediatype:texts AND rights:"Public Domain" AND -collection:gutenberg AND format:EPUB AND btih:*',
            "epub",
            epub_target,
        ),
        (
            'mediatype:texts AND rights:"Public Domain" AND -collection:gutenberg AND format:"Text PDF" AND -format:EPUB AND btih:*',
            "pdf",
            pdf_target,
        ),
    ]

    page_size = 1000
    for q_str, fmt, target in queries:
        if target <= 0:
            continue
        collected_for_fmt = 0
        pages = (target + page_size - 1) // page_size
        for page in range(1, pages + 1):
            remaining = target - collected_for_fmt
            if remaining <= 0:
                break
            rows_n = min(page_size, remaining)
            params = urllib.parse.urlencode(
                [
                    ("q", q_str),
                    ("fl[]", "identifier"),
                    ("fl[]", "title"),
                    ("fl[]", "creator"),
                    ("fl[]", "year"),
                    ("fl[]", "date"),
                    ("fl[]", "language"),
                    ("fl[]", "subject"),
                    ("fl[]", "btih"),
                    ("fl[]", "item_size"),
                    ("fl[]", "downloads"),
                    ("sort[]", "downloads desc"),
                    ("rows", str(rows_n)),
                    ("page", str(page)),
                    ("output", "json"),
                ]
            )
            url = f"{INTERNET_ARCHIVE_SEARCH_URL}?{params}"
            req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
            try:
                with urllib.request.urlopen(req, timeout=timeout) as resp:
                    batch = parse_internet_archive_json(resp.read(), default_format=fmt)
                if not batch:
                    break
                for row in batch:
                    wid = row["work_cluster_id"]
                    if wid not in dedup:
                        dedup[wid] = row
                        collected_for_fmt += 1
                print(
                    f"[internet-archive:{fmt}] page {page}: +{len(batch)} (unique total={len(dedup)})",
                    file=sys.stderr,
                )
            except Exception as exc:
                print(
                    f"[internet-archive:{fmt}] warning: page {page} failed ({exc}); continuing",
                    file=sys.stderr,
                )
                break
            time.sleep(0.4)

    return list(dedup.values())


# ----------------------------------------------------------------------------
# OAPEN / DOAB Peer-Reviewed Open-Access Academic Books (Streaming CSV)
# ----------------------------------------------------------------------------


def normalize_oapen_authors(raw: str | None) -> str | None:
    if not raw or not raw.strip():
        return None
    cleaned: list[str] = []
    for entry in raw.split("||"):
        # Strip DSpace ORCID / authority suffix: "Voigts, Gunda::0000-0002-5391-6683::600"
        name = entry.split("::", 1)[0].strip()
        if not name:
            continue
        parts = [p.strip() for p in name.split(",") if p.strip()]
        if len(parts) == 2 and not any(tok in parts[1].lower() for tok in ("jr", "sr", "iii")):
            name = f"{parts[1]} {parts[0]}"
        name = normalize_whitespace(name)
        if name and name not in cleaned:
            cleaned.append(name)
    if not cleaned:
        return None
    if len(cleaned) > 4:
        return ", ".join(cleaned[:4]) + " et al."
    return ", ".join(cleaned)


def _pick_oapen_bitstream(rec: dict[str, Any]) -> tuple[str | None, str]:
    """Picks the best direct `.epub` or `.pdf` bitstream URL from OAPEN/DOAB CSV columns,
    strictly skipping image covers (`.jpg`, `.png`, `.tif`) and metadata XML files."""
    candidates: list[tuple[int, str, str]] = []
    for key, val in rec.items():
        if not key or "BITSTREAM Download URL" not in key or not val:
            continue
        for raw_u in str(val).split("||"):
            u = raw_u.strip()
            if not u.startswith(("http://", "https://")):
                continue
            low = u.split("?", 1)[0].lower()
            if low.endswith((".jpg", ".jpeg", ".png", ".gif", ".tif", ".tiff", ".xml", ".txt", ".html")):
                continue
            if low.endswith(".epub"):
                candidates.append((0, u, "epub"))
            elif low.endswith(".pdf"):
                candidates.append((1, u, "pdf"))
            elif "/bitstream/" in low and ".jpg" not in low and ".png" not in low:
                candidates.append((2, u, "pdf"))
    if not candidates:
        return None, "pdf"
    candidates.sort(key=lambda item: item[0])
    _, best_url, best_fmt = candidates[0]
    return best_url, best_fmt


def _extract_isbn13_from_fields(*values: Any) -> str | None:
    for val in values:
        if not val:
            continue
        for m in _ISBN13_RE.finditer(str(val)):
            digits = "".join(ch for ch in m.group(1) if ch.isdigit())
            if len(digits) == 13 and digits.startswith(("978", "979")):
                return digits
    return None


def _extract_doi_from_fields(*values: Any) -> str | None:
    for val in values:
        if not val:
            continue
        m = _DOI_RE.search(str(val))
        if m:
            return m.group(1).rstrip(".").lower()
    return None


def _is_oapen_stem(classification: str | None, bisac: str | None, title: str) -> bool:
    combined = f"{classification or ''} {bisac or ''}"
    for marker in ("::P ", "::T ", "::U ", "::M ", "MATHEMATICS", "SCIENCE", "COMPUTERS", "TECHNOLOGY", "MEDICAL"):
        if marker in combined:
            return True
    return is_gutenberg_stem(None, f"{combined} {title}", None)


def parse_oapen_csv(
    csv_stream: io.TextIOBase,
    limit: int = 25000,
    collection_name: str = "oapen-open-access",
) -> list[dict[str, Any]]:
    """Streams an OAPEN or DOAB DSpace CSV export into canonical open-access book rows."""
    csv.field_size_limit(min(sys.maxsize, 16 * 1024 * 1024))
    reader = csv.DictReader(csv_stream)
    rows: list[dict[str, Any]] = []
    seen_ids: set[str] = set()

    for rec in reader:
        dc_type = (rec.get("dc.type") or "").strip().lower()
        if dc_type and dc_type != "book":
            continue

        title = normalize_whitespace(rec.get("dc.title"))
        if not title:
            continue

        url, fmt = _pick_oapen_bitstream(rec)
        if not url:
            continue

        item_id = (rec.get("id") or "").strip()
        isbn13 = _extract_isbn13_from_fields(
            rec.get("BITSTREAM ISBN"),
            rec.get("dc.identifier.isbn"),
            rec.get("oapen.identifier.isbn"),
            rec.get("dc.identifier"),
        )
        doi = _extract_doi_from_fields(
            rec.get("oapen.identifier.doi"),
            rec.get("oapen.autodoi"),
            rec.get("dc.identifier.uri"),
        )
        wid = f"oapen:{isbn13}" if isbn13 else f"oapen:{item_id or hashlib.sha256(url.encode()).hexdigest()[:16]}"
        if wid in seen_ids:
            continue
        seen_ids.add(wid)

        author = normalize_oapen_authors(
            rec.get("dc.contributor.author") or rec.get("dc.contributor.editor")
        )
        lang = normalize_iso_language(rec.get("dc.language"))
        year: int | None = None
        issued = (rec.get("dc.date.issued") or "").strip()
        m_year = _BARE_YEAR_RE.search(issued)
        if m_year:
            year = int(m_year.group(1))

        stem = _is_oapen_stem(
            rec.get("dc.subject.classification"),
            rec.get("dc.subject.bisac"),
            title,
        )
        score = 78.0 + (6.0 if doi else 0.0) + (4.0 if isbn13 else 0.0) + (4.0 if fmt == "epub" else 0.0)

        rows.append(
            _blank_row(
                work_cluster_id=wid,
                title=title,
                author=author,
                isbn13=isbn13,
                doi=doi,
                language=lang,
                format_name=fmt,
                year=year,
                is_stem=stem,
                filesize=3_500_000 if fmt == "pdf" else 1_200_000,
                demand_score=score,
                collection=collection_name,
                oa_pdf_url=url,
            )
        )
        if limit > 0 and len(rows) >= limit:
            break

    return rows


def fetch_oapen_rows(
    local_csv: Path | None = None,
    limit: int = 25000,
    timeout: int = 90,
) -> list[dict[str, Any]]:
    if local_csv is not None:
        if local_csv.suffix == ".gz":
            with gzip.open(local_csv, "rt", encoding="utf-8", errors="replace", newline="") as f:
                return parse_oapen_csv(f, limit=limit)
        with local_csv.open("r", encoding="utf-8", errors="replace", newline="") as f:
            return parse_oapen_csv(f, limit=limit)

    if limit < 0:
        return []

    req = urllib.request.Request(OAPEN_CSV_URL, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            stream = io.TextIOWrapper(resp, encoding="utf-8", errors="replace", newline="")
            return parse_oapen_csv(stream, limit=limit)
    except Exception as exc:
        print(f"[oapen] warning: OAPEN CSV fetch failed ({exc}); continuing", file=sys.stderr)
        return []


# ----------------------------------------------------------------------------
# Standard Ebooks Public Atom Feed
# ----------------------------------------------------------------------------


def parse_standard_ebooks_atom(xml_bytes: bytes) -> list[dict[str, Any]]:
    """Parses a Standard Ebooks Atom XML feed into public-domain EPUB rows."""
    ns = {"atom": "http://www.w3.org/2005/Atom"}
    root = ET.fromstring(xml_bytes)
    rows: list[dict[str, Any]] = []

    for entry in root.findall("atom:entry", ns):
        entry_id = (entry.findtext("atom:id", default="", namespaces=ns) or "").strip()
        title = normalize_whitespace(entry.findtext("atom:title", default="", namespaces=ns))
        if not title or not entry_id:
            continue

        authors = [
            normalize_whitespace(a.findtext("atom:name", default="", namespaces=ns))
            for a in entry.findall("atom:author", ns)
        ]
        authors = [a for a in authors if a]
        author_str = ", ".join(authors[:4]) if authors else None

        published = (entry.findtext("atom:published", default="", namespaces=ns) or "").strip()
        year = int(published[:4]) if len(published) >= 4 and published[:4].isdigit() else None

        epub_url: str | None = None
        for link in entry.findall("atom:link", ns):
            href = (link.attrib.get("href") or "").strip()
            ltype = (link.attrib.get("type") or "").lower()
            if href and ("epub" in ltype or href.lower().endswith(".epub")):
                epub_url = href
                break

        # Deterministic Standard Ebooks compatible EPUB URL from canonical `/ebooks/<author>/<slug>`
        if not epub_url and "/ebooks/" in entry_id:
            rel_slug = entry_id.split("/ebooks/", 1)[1].strip("/")
            if rel_slug:
                file_stem = rel_slug.replace("/", "_")
                epub_url = f"https://standardebooks.org/ebooks/{rel_slug}/downloads/{file_stem}.epub?source=download"
        if not epub_url:
            continue

        slug_id = entry_id.rsplit("/ebooks/", 1)[-1].strip("/")
        rows.append(
            _blank_row(
                work_cluster_id=f"se:{slug_id}",
                title=title,
                author=author_str,
                language="en",
                format_name="epub",
                year=year,
                is_stem=False,
                filesize=650_000,
                demand_score=94.0,
                collection="standard-ebooks",
                oa_pdf_url=epub_url,
            )
        )
    return rows


def fetch_standard_ebooks_rows(
    local_xml: Path | None = None,
    timeout: int = 30,
) -> list[dict[str, Any]]:
    if local_xml is not None:
        return parse_standard_ebooks_atom(local_xml.read_bytes())

    req = urllib.request.Request(STANDARD_EBOOKS_ATOM_URL, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return parse_standard_ebooks_atom(resp.read())
    except Exception as exc:
        print(f"[standard-ebooks] warning: Atom fetch failed ({exc}); continuing", file=sys.stderr)
        return []


def write_catalog_parquet(rows: Sequence[dict[str, Any]], output_path: Path) -> int:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    columns: dict[str, list[Any]] = {field.name: [] for field in CATALOG_ARROW_SCHEMA}
    for row in rows:
        for field in CATALOG_ARROW_SCHEMA:
            columns[field.name].append(row.get(field.name))
    table = pa.table(columns, schema=CATALOG_ARROW_SCHEMA)
    pq.write_table(table, output_path, compression="zstd")
    return len(rows)


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="build-starter-catalog",
        description=(
            "Build a canonical core_manifest.parquet from Project Gutenberg, Internet Archive "
            "Public-Domain BitTorrent swarms, OAPEN/DOAB open-access academic books, arXiv STEM "
            "papers, Standard Ebooks, and/or existing torrents."
        ),
    )
    p.add_argument("--output", type=Path, required=True, help="Output core_manifest.parquet path")
    p.add_argument("--summary-json", type=Path, default=None, help="Optional JSON build stats path")
    p.add_argument("--skip-gutenberg", action="store_true", help="Skip Project Gutenberg ingestion")
    p.add_argument("--gutenberg-csv", type=Path, default=None, help="Local pg_catalog.csv(.gz) path")
    p.add_argument(
        "--gutenberg-limit",
        type=int,
        default=0,
        help="Optional cap on Project Gutenberg books (0 = full ~75,000 catalog)",
    )
    p.add_argument(
        "--skip-internet-archive",
        action="store_true",
        help="Skip Internet Archive Public-Domain BitTorrent swarm ingestion",
    )
    p.add_argument(
        "--ia-json",
        type=Path,
        default=None,
        help="Offline Internet Archive advancedsearch JSON response file",
    )
    p.add_argument(
        "--ia-limit",
        type=int,
        default=15000,
        help="Internet Archive Public-Domain books with live btih infohashes to index (default 15000)",
    )
    p.add_argument(
        "--skip-oapen",
        action="store_true",
        help="Skip OAPEN open-access academic books CSV ingestion",
    )
    p.add_argument(
        "--oapen-csv",
        type=Path,
        default=None,
        help="Offline OAPEN or DOAB DSpace CSV(.gz) export path",
    )
    p.add_argument(
        "--oapen-limit",
        type=int,
        default=25000,
        help="Maximum OAPEN open-access academic books to index (0 = all; default 25000)",
    )
    p.add_argument(
        "--skip-standard-ebooks",
        action="store_true",
        help="Skip Standard Ebooks public Atom feed ingestion",
    )
    p.add_argument(
        "--standard-ebooks-xml",
        type=Path,
        default=None,
        help="Offline Standard Ebooks Atom XML file",
    )
    p.add_argument("--skip-arxiv", action="store_true", help="Skip arXiv open-access STEM ingestion")
    p.add_argument("--arxiv-xml-dir", type=Path, default=None, help="Offline directory of arXiv Atom XML files")
    p.add_argument(
        "--arxiv-per-category",
        type=int,
        default=300,
        help="arXiv STEM papers to fetch per category (default 300 x 10 categories ~= 3,000 papers)",
    )
    p.add_argument(
        "--arxiv-categories",
        type=str,
        default=",".join(DEFAULT_ARXIV_CATEGORIES),
        help="Comma-separated arXiv subject categories",
    )
    p.add_argument(
        "--torrents-dir",
        type=Path,
        default=None,
        help="Optional directory of existing .torrent files to index by v1/v2 infohash",
    )
    p.add_argument(
        "--magnets-csv",
        type=Path,
        default=None,
        help="Optional CSV of existing magnets/infohashes/open-access URLs",
    )
    p.add_argument(
        "--container-offsets",
        type=Path,
        default=None,
        help="Optional container_offsets.parquet from `container-indexer` for legacy v1 TAR/ZIP slicing",
    )
    return p


def main(argv: Sequence[str] | None = None) -> int:
    args = build_arg_parser().parse_args(argv)
    all_rows: list[dict[str, Any]] = []
    stats: dict[str, int] = {
        "gutenberg_books": 0,
        "internet_archive_bt_books": 0,
        "oapen_oa_books": 0,
        "arxiv_papers": 0,
        "standard_ebooks": 0,
        "imported_torrents": 0,
        "imported_magnets": 0,
        "imported_container_slices": 0,
    }

    if not args.skip_gutenberg:
        pg_rows = fetch_gutenberg_rows(local_csv=args.gutenberg_csv, limit=args.gutenberg_limit)
        stats["gutenberg_books"] = len(pg_rows)
        all_rows.extend(pg_rows)
        print(f"[gutenberg] indexed {len(pg_rows)} public-domain books", file=sys.stderr)

    if not args.skip_internet_archive:
        ia_rows = fetch_internet_archive_pd_rows(limit=args.ia_limit, local_json=args.ia_json)
        stats["internet_archive_bt_books"] = len(ia_rows)
        all_rows.extend(ia_rows)
        print(
            f"[internet-archive] indexed {len(ia_rows)} public-domain works with live BitTorrent swarms",
            file=sys.stderr,
        )

    if not args.skip_oapen:
        oa_rows = fetch_oapen_rows(local_csv=args.oapen_csv, limit=args.oapen_limit)
        stats["oapen_oa_books"] = len(oa_rows)
        all_rows.extend(oa_rows)
        print(f"[oapen] indexed {len(oa_rows)} open-access academic books", file=sys.stderr)

    if not args.skip_arxiv:
        cats = [c.strip() for c in args.arxiv_categories.split(",") if c.strip()]
        ax_rows = fetch_arxiv_rows(
            categories=cats,
            per_category=args.arxiv_per_category,
            xml_dir=args.arxiv_xml_dir,
        )
        stats["arxiv_papers"] = len(ax_rows)
        all_rows.extend(ax_rows)
        print(f"[arxiv] indexed {len(ax_rows)} open-access STEM papers", file=sys.stderr)

    if not args.skip_standard_ebooks:
        se_rows = fetch_standard_ebooks_rows(local_xml=args.standard_ebooks_xml)
        stats["standard_ebooks"] = len(se_rows)
        all_rows.extend(se_rows)
        print(f"[standard-ebooks] indexed {len(se_rows)} public-domain EPUBs", file=sys.stderr)

    if args.torrents_dir is not None:
        t_rows = import_torrents_dir(args.torrents_dir)
        stats["imported_torrents"] = len(t_rows)
        all_rows.extend(t_rows)
        print(f"[torrents-dir] indexed {len(t_rows)} existing .torrent files", file=sys.stderr)

    if args.magnets_csv is not None:
        m_rows = import_magnets_csv(args.magnets_csv)
        stats["imported_magnets"] = len(m_rows)
        all_rows.extend(m_rows)
        print(f"[magnets-csv] indexed {len(m_rows)} magnet/open-access entries", file=sys.stderr)

    if args.container_offsets is not None:
        c_rows = import_container_offsets_parquet(args.container_offsets)
        stats["imported_container_slices"] = len(c_rows)
        all_rows.extend(c_rows)
        print(f"[container-offsets] indexed {len(c_rows)} Cold-tier slice records", file=sys.stderr)

    if not all_rows:
        print("error: no catalog records produced; enable at least one source", file=sys.stderr)
        return 1

    # Deduplicate by work_cluster_id while preserving deterministic order
    seen: set[str] = set()
    deduped: list[dict[str, Any]] = []
    for row in all_rows:
        wid = row["work_cluster_id"]
        if wid not in seen:
            seen.add(wid)
            deduped.append(row)

    total = write_catalog_parquet(deduped, args.output)
    stats["total_documents"] = total
    print(f"[starter-catalog] wrote {total} canonical documents to {args.output}", file=sys.stderr)
    if args.summary_json is not None:
        args.summary_json.parent.mkdir(parents=True, exist_ok=True)
        args.summary_json.write_text(json.dumps(stats, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
