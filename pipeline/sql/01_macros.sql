-- =============================================================================
-- Phase 1: Deterministic Bibliographic Normalization & Classification Macros
-- Target Engine: DuckDB >= 1.1 (tested on DuckDB 2.0)
-- =============================================================================

-- Strip hyphens, whitespace, and noise from raw ISBN strings; uppercase X.
CREATE OR REPLACE MACRO clean_isbn_raw(raw) AS (
    CASE
        WHEN raw IS NULL THEN NULL
        ELSE regexp_replace(upper(trim(CAST(raw AS VARCHAR))), '[^0-9X]', '', 'g')
    END
);

-- Exact Mod-11 check-digit verification for a 10-character cleaned ISBN-10.
CREATE OR REPLACE MACRO is_valid_isbn10(s) AS (
    s IS NOT NULL
    AND length(s) = 10
    AND regexp_matches(s, '^[0-9]{9}[0-9X]$')
    AND (
        (
            CAST(substr(s, 1, 1) AS INTEGER) * 10
            + CAST(substr(s, 2, 1) AS INTEGER) * 9
            + CAST(substr(s, 3, 1) AS INTEGER) * 8
            + CAST(substr(s, 4, 1) AS INTEGER) * 7
            + CAST(substr(s, 5, 1) AS INTEGER) * 6
            + CAST(substr(s, 6, 1) AS INTEGER) * 5
            + CAST(substr(s, 7, 1) AS INTEGER) * 4
            + CAST(substr(s, 8, 1) AS INTEGER) * 3
            + CAST(substr(s, 9, 1) AS INTEGER) * 2
            + CASE
                WHEN substr(s, 10, 1) = 'X' THEN 10
                ELSE CAST(substr(s, 10, 1) AS INTEGER)
              END
        ) % 11
    ) = 0
);

-- Exact EAN-13 Mod-10 check-digit verification for a 13-character cleaned ISBN-13.
CREATE OR REPLACE MACRO is_valid_isbn13(s) AS (
    s IS NOT NULL
    AND length(s) = 13
    AND regexp_matches(s, '^(978|979)[0-9]{10}$')
    AND (
        (
            CAST(substr(s, 1, 1) AS INTEGER)
            + CAST(substr(s, 2, 1) AS INTEGER) * 3
            + CAST(substr(s, 3, 1) AS INTEGER)
            + CAST(substr(s, 4, 1) AS INTEGER) * 3
            + CAST(substr(s, 5, 1) AS INTEGER)
            + CAST(substr(s, 6, 1) AS INTEGER) * 3
            + CAST(substr(s, 7, 1) AS INTEGER)
            + CAST(substr(s, 8, 1) AS INTEGER) * 3
            + CAST(substr(s, 9, 1) AS INTEGER)
            + CAST(substr(s, 10, 1) AS INTEGER) * 3
            + CAST(substr(s, 11, 1) AS INTEGER)
            + CAST(substr(s, 12, 1) AS INTEGER) * 3
            + CAST(substr(s, 13, 1) AS INTEGER)
        ) % 10
    ) = 0
);

-- Convert a validated 10-character ISBN-10 into its canonical 978-prefixed ISBN-13.
CREATE OR REPLACE MACRO isbn10_to_isbn13(s) AS (
    '978'
    || substr(s, 1, 9)
    || CAST(
        (
            10 - (
                (
                    9 * 1 + 7 * 3 + 8 * 1
                    + CAST(substr(s, 1, 1) AS INTEGER) * 3
                    + CAST(substr(s, 2, 1) AS INTEGER) * 1
                    + CAST(substr(s, 3, 1) AS INTEGER) * 3
                    + CAST(substr(s, 4, 1) AS INTEGER) * 1
                    + CAST(substr(s, 5, 1) AS INTEGER) * 3
                    + CAST(substr(s, 6, 1) AS INTEGER) * 1
                    + CAST(substr(s, 7, 1) AS INTEGER) * 3
                    + CAST(substr(s, 8, 1) AS INTEGER) * 1
                    + CAST(substr(s, 9, 1) AS INTEGER) * 3
                ) % 10
            )
        ) % 10 AS VARCHAR
    )
);

-- Canonicalize any raw ISBN-10 or ISBN-13 string to validated ISBN-13 (or NULL if invalid).
CREATE OR REPLACE MACRO normalize_isbn13(raw) AS (
    CASE
        WHEN is_valid_isbn13(clean_isbn_raw(raw)) THEN clean_isbn_raw(raw)
        WHEN is_valid_isbn10(clean_isbn_raw(raw)) THEN isbn10_to_isbn13(clean_isbn_raw(raw))
        ELSE NULL
    END
);

-- Canonicalize raw DOI URLs / prefixes into lowercase `10.<registrant>/<suffix>`.
CREATE OR REPLACE MACRO normalize_doi(raw) AS (
    CASE
        WHEN raw IS NULL THEN NULL
        ELSE (
            CASE
                WHEN regexp_matches(
                    regexp_replace(
                        regexp_replace(
                            lower(trim(CAST(raw AS VARCHAR))),
                            '^(https?://(dx\.)?doi\.org/|doi:\s*)',
                            ''
                        ),
                        '[\.,;\)\]]+$',
                        ''
                    ),
                    '^10\.[0-9]{4,9}/[^\s]+$'
                )
                THEN regexp_replace(
                    regexp_replace(
                        lower(trim(CAST(raw AS VARCHAR))),
                        '^(https?://(dx\.)?doi\.org/|doi:\s*)',
                        ''
                    ),
                    '[\.,;\)\]]+$',
                    ''
                )
                ELSE NULL
            END
        )
    END
);

-- Extract canonical OpenLibrary Work ID (e.g. `/works/OL82563W` -> `OL82563W`).
CREATE OR REPLACE MACRO normalize_ol_work_id(raw) AS (
    CASE
        WHEN raw IS NULL THEN NULL
        WHEN regexp_matches(upper(trim(CAST(raw AS VARCHAR))), 'OL[0-9]+W')
        THEN regexp_extract(upper(trim(CAST(raw AS VARCHAR))), '(OL[0-9]+W)', 1)
        ELSE NULL
    END
);

-- Validate and lowercase fixed-length hexadecimal cryptographic digests.
CREATE OR REPLACE MACRO normalize_hex_digest(raw, expected_len) AS (
    CASE
        WHEN raw IS NULL THEN NULL
        WHEN length(trim(CAST(raw AS VARCHAR))) = expected_len
             AND regexp_matches(lower(trim(CAST(raw AS VARCHAR))), '^[0-9a-f]+$')
        THEN lower(trim(CAST(raw AS VARCHAR)))
        ELSE NULL
    END
);

-- Deterministic Unicode NFC + accent-stripped + ligature-folded alphanumeric key.
CREATE OR REPLACE MACRO normalize_text_key(raw) AS (
    CASE
        WHEN raw IS NULL OR trim(CAST(raw AS VARCHAR)) = '' THEN NULL
        ELSE nullif(
            trim(
                regexp_replace(
                    regexp_replace(
                        replace(
                            replace(
                                replace(
                                    replace(
                                        replace(
                                            replace(
                                                replace(
                                                    replace(
                                                        lower(strip_accents(nfc_normalize(CAST(raw AS VARCHAR)))),
                                                        'ﬁ', 'fi'
                                                    ),
                                                    'ﬂ', 'fl'
                                                ),
                                                'ﬀ', 'ff'
                                            ),
                                            'ﬃ', 'ffi'
                                        ),
                                        'ﬄ', 'ffl'
                                    ),
                                    'œ', 'oe'
                                ),
                                'æ', 'ae'
                            ),
                            'ß', 'ss'
                        ),
                        '[^\p{L}\p{N}]+',
                        ' ',
                        'g'
                    ),
                    '\s+',
                    ' ',
                    'g'
                )
            ),
            ''
        )
    END
);

-- Extract a normalized primary-author surname key handling both
-- "Last, First" and "First Middle Last" plus multi-author lists (`;`, ` and `, `&`, and CJK separators).
CREATE OR REPLACE MACRO normalize_author_key(raw) AS (
    CASE
        WHEN raw IS NULL OR trim(CAST(raw AS VARCHAR)) = '' THEN NULL
        ELSE (
            CASE
                WHEN strpos(
                    split_part(
                        regexp_replace(
                            replace(replace(replace(trim(CAST(raw AS VARCHAR)), '，', ','), '；', ';'), '、', ';'),
                            '\s+(and|&)\s+',
                            ';',
                            'i'
                        ),
                        ';',
                        1
                    ),
                    ','
                ) > 0
                THEN normalize_text_key(
                    split_part(
                        split_part(
                            regexp_replace(
                                replace(replace(replace(trim(CAST(raw AS VARCHAR)), '，', ','), '；', ';'), '、', ';'),
                                '\s+(and|&)\s+',
                                ';',
                                'i'
                            ),
                            ';',
                            1
                        ),
                        ',',
                        1
                    )
                )
                ELSE normalize_text_key(
                    list_last(
                        string_split(
                            normalize_text_key(
                                split_part(
                                    regexp_replace(
                                        replace(replace(replace(trim(CAST(raw AS VARCHAR)), '，', ','), '；', ';'), '、', ';'),
                                        '\s+(and|&)\s+',
                                        ';',
                                        'i'
                                    ),
                                    ';',
                                    1
                                )
                            ),
                            ' '
                        )
                    )
                )
            END
        )
    END
);

-- Canonicalize file extensions / formats.
CREATE OR REPLACE MACRO normalize_format(ext) AS (
    CASE
        WHEN ext IS NULL OR trim(CAST(ext AS VARCHAR)) = '' THEN 'unknown'
        ELSE (
            CASE ltrim(lower(trim(CAST(ext AS VARCHAR))), '.')
                WHEN 'fb2.zip' THEN 'fb2'
                WHEN 'htm' THEN 'html'
                WHEN 'xhtml' THEN 'html'
                WHEN 'azw' THEN 'azw3'
                WHEN 'prc' THEN 'mobi'
                WHEN 'djv' THEN 'djvu'
                ELSE ltrim(lower(trim(CAST(ext AS VARCHAR))), '.')
            END
        )
    END
);

-- Safe bytes-per-page density computation for distinguishing born-digital
-- vector PDFs (~20-150 KB/page) from raw camera scans (>500 KB/page).
CREATE OR REPLACE MACRO bytes_per_page(filesize, page_count) AS (
    CASE
        WHEN filesize IS NULL OR filesize <= 0 OR page_count IS NULL OR page_count <= 0 THEN NULL
        ELSE CAST(filesize AS DOUBLE) / CAST(page_count AS DOUBLE)
    END
);

-- Classify whether a work is STEM / layout-heavy / academic (where crisp vector PDFs
-- beat EPUBs) versus general prose (where clean EPUBs beat PDFs).
CREATE OR REPLACE MACRO is_stem_work(doc_type, subjects, doi, collection) AS (
    doi IS NOT NULL
    OR lower(coalesce(doc_type, '')) IN (
        'paper', 'article', 'journal', 'journal-article', 'textbook',
        'proceedings', 'conference', 'manual', 'thesis', 'preprint', 'reference'
    )
    OR lower(coalesce(collection, '')) IN (
        'scimag', 'scihub', 'arxiv', 'pmc', 'pubmed', 'openalex', 'ieee', 'springer_papers'
    )
    OR regexp_matches(
        lower(coalesce(subjects, '')),
        '(mathematics|calculus|algebra|topology|physics|quantum|thermodynamics|chemistry|computer science|algorithms|programming|engineering|statistics|machine learning|medicine|anatomy|biology|economics|econometrics|textbook|architecture)'
    )
);
