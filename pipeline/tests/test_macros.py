"""Unit tests for pure DuckDB SQL normalization macros (`01_macros.sql`)."""

from __future__ import annotations

from pathlib import Path

import duckdb
import pytest

SQL_MACROS = Path(__file__).resolve().parents[1] / "sql" / "01_macros.sql"


@pytest.fixture(scope="module")
def con() -> duckdb.DuckDBPyConnection:
    c = duckdb.connect(":memory:")
    c.execute(SQL_MACROS.read_text(encoding="utf-8"))
    yield c
    c.close()


@pytest.mark.parametrize(
    ("raw", "expected"),
    [
        # Valid ISBN-10 -> ISBN-13 (with hyphens and check digit X)
        ("0-201-89683-4", "9780201896831"),  # Knuth TAOCP Vol 1
        ("0-8044-2957-X", "9780804429573"),  # Check digit X
        ("080442957x", "9780804429573"),     # Lowercase x
        # Valid ISBN-13 preserved
        ("978-0-262-03384-8", "9780262033848"),  # CLRS
        ("979-10-90636-07-1", "9791090636071"),  # 979 prefix
        # Invalid checksums / malformed rejected as NULL
        ("0-201-89683-5", None),
        ("978-0-262-03384-9", None),
        ("1234567890", None),
        ("not-an-isbn", None),
        (None, None),
    ],
)
def test_normalize_isbn13(con: duckdb.DuckDBPyConnection, raw: str | None, expected: str | None) -> None:
    actual = con.execute("SELECT normalize_isbn13(?)", [raw]).fetchone()[0]
    assert actual == expected


@pytest.mark.parametrize(
    ("raw", "expected"),
    [
        ("https://doi.org/10.1002/j.1538-7305.1948.tb01338.x", "10.1002/j.1538-7305.1948.tb01338.x"),
        ("http://dx.doi.org/10.1145/320544.320545.", "10.1145/320544.320545"),
        ("DOI: 10.48550/arXiv.1706.03762;", "10.48550/arxiv.1706.03762"),
        ("10.1038/s41586-020-2649-2", "10.1038/s41586-020-2649-2"),
        ("not-a-doi", None),
        ("10.12/too-short-registrant", None),
        (None, None),
    ],
)
def test_normalize_doi(con: duckdb.DuckDBPyConnection, raw: str | None, expected: str | None) -> None:
    actual = con.execute("SELECT normalize_doi(?)", [raw]).fetchone()[0]
    assert actual == expected


def test_normalize_text_and_author_keys(con: duckdb.DuckDBPyConnection) -> None:
    assert (
        con.execute("SELECT normalize_text_key('Über-ﬁction: Æther & Cœur!')").fetchone()[0]
        == "uber fiction aether coeur"
    )
    # Different author formatting conventions converge to the same primary surname key.
    for variant in [
        "Knuth, Donald E.",
        "Donald E. Knuth",
        "Donald Knuth; Oren Patashnik",
        "Donald Knuth and Ronald Graham",
    ]:
        assert con.execute("SELECT normalize_author_key(?)", [variant]).fetchone()[0] == "knuth"


def test_is_stem_work_and_bytes_per_page(con: duckdb.DuckDBPyConnection) -> None:
    assert con.execute("SELECT is_stem_work('book', 'Fiction, Science Fiction', NULL, 'zlib')").fetchone()[0] is False
    assert con.execute("SELECT is_stem_work('textbook', 'Linear Algebra', NULL, 'libgen')").fetchone()[0] is True
    assert con.execute("SELECT is_stem_work('book', NULL, '10.1000/xyz', 'scimag')").fetchone()[0] is True
    assert con.execute("SELECT bytes_per_page(5000000, 100)").fetchone()[0] == pytest.approx(50000.0)
    assert con.execute("SELECT bytes_per_page(5000000, 0)").fetchone()[0] is None


def test_normalize_unicode_and_cjk_keys(con: duckdb.DuckDBPyConnection) -> None:
    # DuckDB's strip_accents applies NFD combining-mark removal across scripts (folding й -> и),
    # while keeping Cyrillic letters intact instead of erasing them to NULL.
    assert con.execute("SELECT normalize_text_key('Война и мир')").fetchone()[0] == "воина и мир"
    assert con.execute("SELECT normalize_text_key('三体：地球往事')").fetchone()[0] == "三体 地球往事"
    assert con.execute("SELECT normalize_text_key('مقدمة ابن خلدون')").fetchone()[0] == "مقدمة ابن خلدون"
    assert con.execute("SELECT normalize_text_key('Οδύσσεια')").fetchone()[0] == "οδυσσεια"
    assert con.execute("SELECT normalize_text_key('Latviešu ābece')").fetchone()[0] == "latviesu abece"
    assert con.execute("SELECT normalize_author_key('刘慈欣，陈楸帆')").fetchone()[0] == "刘慈欣"
    assert con.execute("SELECT normalize_author_key('刘慈欣；王晋康')").fetchone()[0] == "刘慈欣"
    assert con.execute("SELECT normalize_author_key('夏目漱石、芥川龍之介')").fetchone()[0] == "夏目漱石"

