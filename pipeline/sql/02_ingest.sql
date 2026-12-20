-- =============================================================================
-- Phase 1: Stage 1 — Schema Normalization & Collection Pre-Filtering
-- Expects the following input views/tables to be registered in DuckDB:
--   - raw_catalog          (required: source bibliographic catalog)
--   - excluded_collections (required: single-column `collection` denylist table)
--   - raw_openlibrary      (optional: empty typed view if not provided)
--   - raw_opensyllabus     (optional: empty typed view if not provided)
--   - raw_wikidata         (optional: empty typed view if not provided)
--   - raw_openalex         (optional: empty typed view if not provided)
-- =============================================================================

CREATE OR REPLACE TABLE staged_catalog AS
SELECT
    CAST(source_record_id AS VARCHAR)                       AS source_record_id,
    lower(trim(coalesce(CAST(collection AS VARCHAR), 'unknown'))) AS collection,
    normalize_hex_digest(file_sha256, 64)                   AS file_sha256,
    normalize_hex_digest(file_md5, 32)                      AS file_md5,
    normalize_isbn13(isbn)                                  AS isbn13,
    normalize_doi(doi)                                      AS doi,
    normalize_ol_work_id(ol_work_id)                        AS ol_work_id,
    trim(CAST(title AS VARCHAR))                            AS title,
    trim(CAST(author AS VARCHAR))                           AS author,
    normalize_text_key(title)                               AS title_key,
    normalize_author_key(author)                            AS author_key,
    lower(nullif(trim(CAST(language AS VARCHAR)), ''))      AS language,
    CASE
        WHEN TRY_CAST(year AS INTEGER) BETWEEN 1000 AND 2100
        THEN TRY_CAST(year AS INTEGER)
        ELSE NULL
    END                                                     AS year,
    normalize_format(format)                                AS format,
    CASE
        WHEN TRY_CAST(filesize AS BIGINT) > 0 THEN TRY_CAST(filesize AS BIGINT)
        ELSE NULL
    END                                                     AS filesize,
    CASE
        WHEN TRY_CAST(page_count AS INTEGER) > 0 THEN TRY_CAST(page_count AS INTEGER)
        ELSE NULL
    END                                                     AS page_count,
    bytes_per_page(TRY_CAST(filesize AS BIGINT), TRY_CAST(page_count AS INTEGER))
                                                            AS bytes_per_page,
    lower(nullif(trim(CAST(doc_type AS VARCHAR)), ''))      AS doc_type,
    CAST(subjects AS VARCHAR)                               AS subjects,
    is_stem_work(
        CAST(doc_type AS VARCHAR),
        CAST(subjects AS VARCHAR),
        normalize_doi(doi),
        CAST(collection AS VARCHAR)
    )                                                       AS is_stem,
    nullif(trim(CAST(oa_pdf_url AS VARCHAR)), '')           AS source_oa_pdf_url
FROM raw_catalog
WHERE lower(trim(coalesce(CAST(collection AS VARCHAR), 'unknown'))) NOT IN (
    SELECT lower(trim(collection)) FROM excluded_collections
);

CREATE OR REPLACE TABLE staged_openlibrary AS
SELECT
    normalize_isbn13(isbn)                                  AS isbn13,
    normalize_ol_work_id(ol_work_id)                        AS ol_work_id,
    greatest(coalesce(TRY_CAST(want_to_read AS BIGINT), 0), 0)       AS want_to_read,
    greatest(coalesce(TRY_CAST(already_read AS BIGINT), 0), 0)       AS already_read,
    greatest(coalesce(TRY_CAST(edition_count AS BIGINT), 0), 0)      AS edition_count,
    greatest(coalesce(TRY_CAST(library_holdings AS BIGINT), 0), 0)   AS library_holdings
FROM raw_openlibrary
WHERE normalize_isbn13(isbn) IS NOT NULL
   OR normalize_ol_work_id(ol_work_id) IS NOT NULL;

CREATE OR REPLACE TABLE staged_opensyllabus AS
SELECT
    normalize_isbn13(isbn)                                  AS isbn13,
    normalize_text_key(title)                               AS title_key,
    normalize_author_key(author)                            AS author_key,
    greatest(coalesce(TRY_CAST(syllabus_count AS BIGINT), 0), 0)     AS syllabus_count,
    greatest(coalesce(TRY_CAST(syllabus_score AS DOUBLE), 0.0), 0.0) AS syllabus_score
FROM raw_opensyllabus
WHERE normalize_isbn13(isbn) IS NOT NULL
   OR (normalize_text_key(title) IS NOT NULL AND normalize_author_key(author) IS NOT NULL);

CREATE OR REPLACE TABLE staged_wikidata AS
SELECT
    normalize_isbn13(isbn)                                  AS isbn13,
    normalize_doi(doi)                                      AS doi,
    greatest(coalesce(TRY_CAST(wiki_citation_count AS BIGINT), 0), 0) AS wiki_citation_count,
    greatest(coalesce(TRY_CAST(sitelinks_count AS BIGINT), 0), 0)     AS sitelinks_count
FROM raw_wikidata
WHERE normalize_isbn13(isbn) IS NOT NULL
   OR normalize_doi(doi) IS NOT NULL;

CREATE OR REPLACE TABLE staged_openalex AS
SELECT
    normalize_doi(doi)                                      AS doi,
    greatest(coalesce(TRY_CAST(citation_count AS BIGINT), 0), 0) AS citation_count,
    coalesce(TRY_CAST(is_oa AS BOOLEAN), FALSE)             AS is_oa,
    nullif(trim(CAST(oa_pdf_url AS VARCHAR)), '')           AS oa_pdf_url,
    coalesce(TRY_CAST(fwci AS DOUBLE), 0.0)                 AS fwci
FROM raw_openalex
WHERE normalize_doi(doi) IS NOT NULL;
