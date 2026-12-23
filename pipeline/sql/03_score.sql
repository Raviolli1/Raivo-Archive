-- =============================================================================
-- Phase 1: Stage 2 — Binary Deduplication, Multi-Key Work Clustering,
-- Demand + Format Scoring, Budget Capping, and Container Offset Join
--
-- Expects DuckDB session variables (set by orchestrator or caller):
--   cfg_target_budget_bytes  (BIGINT, e.g. 20000000000000 for 20 TB)
--   cfg_max_files_per_work   (INTEGER, default 1)
--   cfg_min_filesize_bytes   (BIGINT, default 4096)
--   cfg_max_filesize_bytes   (BIGINT, default 524288000 = 500 MiB)
--   cfg_min_paper_citations  (BIGINT, default 10)
--   cfg_min_demand_score     (DOUBLE, default 0.0)
--   cfg_w_syllabus           (DOUBLE, default 5.0)
--   cfg_w_openalex           (DOUBLE, default 3.0)
--   cfg_w_openlibrary        (DOUBLE, default 2.5)
--   cfg_w_wikidata           (DOUBLE, default 2.0)
--   cfg_w_oa_bonus           (DOUBLE, default 0.5)
--   cfg_w_quality_tiebreak   (DOUBLE, default 0.15)
-- =============================================================================

-- 1. Rank container offsets so each file hash resolves to its cleanest container
--    (prefer LooseFile [0] -> Tar [1] -> Zip [2], smaller piece span, uncompressed).
CREATE OR REPLACE TEMP TABLE best_container_by_sha256 AS
SELECT * EXCLUDE (rn)
FROM (
    SELECT
        lower(file_sha256) AS file_sha256,
        lower(file_md5)    AS file_md5,
        lower(bt2_merkle_root) AS bt2_merkle_root,
        v1_infohash,
        v2_infohash,
        torrent_name,
        torrent_file_index,
        torrent_file_path,
        inner_path,
        container_type,
        piece_length,
        torrent_total_length,
        start_piece,
        end_piece,
        piece_sha1_blob,
        global_byte_offset,
        intra_piece_offset,
        container_byte_offset,
        byte_length,
        uncompressed_length,
        compression_flag,
        raw_compression_method,
        crc32,
        local_header_offset,
        row_number() OVER (
            PARTITION BY lower(file_sha256)
            ORDER BY container_type ASC, compression_flag ASC, CASE WHEN end_piece >= start_piece THEN CAST(end_piece AS BIGINT) - CAST(start_piece AS BIGINT) ELSE 9223372036854775807 END ASC, torrent_name ASC
        ) AS rn
    FROM raw_container_offsets
    WHERE file_sha256 IS NOT NULL
)
WHERE rn = 1;

CREATE OR REPLACE TEMP TABLE best_container_by_md5 AS
SELECT * EXCLUDE (rn)
FROM (
    SELECT
        lower(file_sha256) AS file_sha256,
        lower(file_md5)    AS file_md5,
        lower(bt2_merkle_root) AS bt2_merkle_root,
        v1_infohash,
        v2_infohash,
        torrent_name,
        torrent_file_index,
        torrent_file_path,
        inner_path,
        container_type,
        piece_length,
        torrent_total_length,
        start_piece,
        end_piece,
        piece_sha1_blob,
        global_byte_offset,
        intra_piece_offset,
        container_byte_offset,
        byte_length,
        uncompressed_length,
        compression_flag,
        raw_compression_method,
        crc32,
        local_header_offset,
        row_number() OVER (
            PARTITION BY lower(file_md5)
            ORDER BY container_type ASC, compression_flag ASC, CASE WHEN end_piece >= start_piece THEN CAST(end_piece AS BIGINT) - CAST(start_piece AS BIGINT) ELSE 9223372036854775807 END ASC, torrent_name ASC
        ) AS rn
    FROM raw_container_offsets
    WHERE file_md5 IS NOT NULL
)
WHERE rn = 1;

-- 2. Exact binary deduplication across duplicate catalog records.
--    Keep the richest metadata fields per unique file digest.
CREATE OR REPLACE TEMP TABLE deduped_files AS
WITH keyed AS (
    SELECT
        coalesce(
            'sha256:' || nullif(trim(file_sha256), ''),
            'md5:' || nullif(trim(file_md5), ''),
            'rec:' || nullif(trim(source_record_id), ''),
            'anon:' || CAST(row_number() OVER () AS VARCHAR)
        ) AS file_identity,
        *
    FROM staged_catalog
    WHERE filesize IS NOT NULL
      AND filesize >= getvariable('cfg_min_filesize_bytes')
      AND filesize <= getvariable('cfg_max_filesize_bytes')
)
SELECT
    file_identity,
    any_value(source_record_id)                             AS source_record_id,
    arg_max(collection, (isbn13 IS NOT NULL)::INT + (doi IS NOT NULL)::INT + (page_count IS NOT NULL)::INT) AS collection,
    max(file_sha256)                                        AS file_sha256,
    max(file_md5)                                           AS file_md5,
    max(isbn13)                                             AS isbn13,
    max(doi)                                                AS doi,
    max(ol_work_id)                                         AS ol_work_id,
    arg_max(title, length(coalesce(title, '')))             AS title,
    arg_max(author, length(coalesce(author, '')))           AS author,
    arg_max(title_key, length(coalesce(title_key, '')))     AS title_key,
    arg_max(author_key, length(coalesce(author_key, '')))   AS author_key,
    max(language)                                           AS language,
    min(year)                                               AS year,
    arg_max(format, CASE WHEN format <> 'unknown' THEN 1 ELSE 0 END) AS format,
    max(filesize)                                           AS filesize,
    max(page_count)                                         AS page_count,
    bytes_per_page(max(filesize), max(page_count))          AS bytes_per_page,
    max(doc_type)                                           AS doc_type,
    max(subjects)                                           AS subjects,
    bool_or(is_stem)                                        AS is_stem,
    max(source_oa_pdf_url)                                  AS source_oa_pdf_url,
    count(*)                                                AS duplicate_catalog_rows
FROM keyed
GROUP BY file_identity;

-- 3. Multi-key work clustering:
--    Pass 1: Resolve ISBN-13 -> OpenLibrary Work ID so multiple ISBN editions
--            (hardcover, paperback, international) collapse into ONE work.
--    Pass 2: Bridge ISBN-less uploads into unambiguous (title_key, author_key) works.
CREATE OR REPLACE TEMP TABLE isbn_to_ol_work AS
SELECT
    isbn13,
    min(ol_work_id) AS mapped_ol_work_id
FROM staged_openlibrary
WHERE isbn13 IS NOT NULL AND ol_work_id IS NOT NULL
GROUP BY isbn13;

CREATE OR REPLACE TEMP TABLE files_pass1 AS
SELECT
    f.*,
    coalesce(f.ol_work_id, m.mapped_ol_work_id) AS resolved_ol_work_id,
    CASE
        WHEN f.doi IS NOT NULL THEN 'doi:' || f.doi
        WHEN coalesce(f.ol_work_id, m.mapped_ol_work_id) IS NOT NULL
            THEN 'olw:' || coalesce(f.ol_work_id, m.mapped_ol_work_id)
        WHEN f.isbn13 IS NOT NULL THEN 'isbn:' || f.isbn13
        ELSE NULL
    END AS strong_work_id
FROM deduped_files f
LEFT JOIN isbn_to_ol_work m ON f.isbn13 = m.isbn13;

CREATE OR REPLACE TEMP TABLE unambiguous_ta_bridge AS
SELECT
    title_key,
    author_key,
    min(strong_work_id) AS bridged_work_id
FROM files_pass1
WHERE strong_work_id IS NOT NULL
  AND title_key IS NOT NULL
  AND length(title_key) >= 3
  AND author_key IS NOT NULL
GROUP BY title_key, author_key
HAVING count(DISTINCT strong_work_id) = 1;

CREATE OR REPLACE TEMP TABLE work_clustered AS
SELECT
    p.*,
    coalesce(
        p.strong_work_id,
        b.bridged_work_id,
        CASE
            WHEN p.title_key IS NOT NULL AND length(p.title_key) >= 3 AND p.author_key IS NOT NULL
                THEN 'ta:' || substr(sha256(p.title_key || '|' || p.author_key), 1, 16)
            ELSE 'file:' || substr(sha256(p.file_identity), 1, 16)
        END
    ) AS work_cluster_id
FROM files_pass1 p
LEFT JOIN unambiguous_ta_bridge b
  ON p.strong_work_id IS NULL
 AND p.title_key = b.title_key
 AND p.author_key = b.author_key;

-- 4. Aggregate external open demand signals cleanly by join key to avoid fan-out.
CREATE OR REPLACE TEMP TABLE ol_by_work AS
SELECT
    ol_work_id,
    max(want_to_read)     AS want_to_read,
    max(already_read)     AS already_read,
    max(edition_count)    AS edition_count,
    max(library_holdings) AS library_holdings
FROM staged_openlibrary
WHERE ol_work_id IS NOT NULL
GROUP BY ol_work_id;

CREATE OR REPLACE TEMP TABLE ol_by_isbn AS
SELECT
    isbn13,
    max(want_to_read)     AS want_to_read,
    max(already_read)     AS already_read,
    max(edition_count)    AS edition_count,
    max(library_holdings) AS library_holdings
FROM staged_openlibrary
WHERE isbn13 IS NOT NULL
GROUP BY isbn13;

CREATE OR REPLACE TEMP TABLE syl_by_isbn AS
SELECT
    isbn13,
    max(syllabus_count) AS syllabus_count,
    max(syllabus_score) AS syllabus_score
FROM staged_opensyllabus
WHERE isbn13 IS NOT NULL
GROUP BY isbn13;

CREATE OR REPLACE TEMP TABLE syl_by_ta AS
SELECT
    title_key,
    author_key,
    max(syllabus_count) AS syllabus_count,
    max(syllabus_score) AS syllabus_score
FROM staged_opensyllabus
WHERE title_key IS NOT NULL AND author_key IS NOT NULL
GROUP BY title_key, author_key;

CREATE OR REPLACE TEMP TABLE wiki_by_isbn AS
SELECT
    isbn13,
    max(wiki_citation_count) AS wiki_citation_count,
    max(sitelinks_count)     AS sitelinks_count
FROM staged_wikidata
WHERE isbn13 IS NOT NULL
GROUP BY isbn13;

CREATE OR REPLACE TEMP TABLE wiki_by_doi AS
SELECT
    doi,
    max(wiki_citation_count) AS wiki_citation_count,
    max(sitelinks_count)     AS sitelinks_count
FROM staged_wikidata
WHERE doi IS NOT NULL
GROUP BY doi;

CREATE OR REPLACE TEMP TABLE oa_by_doi AS
SELECT
    doi,
    max(citation_count) AS citation_count,
    bool_or(is_oa)      AS is_oa,
    max(oa_pdf_url)     AS oa_pdf_url,
    max(fwci)           AS fwci
FROM staged_openalex
GROUP BY doi;

-- Join demand onto each file, then propagate max work-level demand across all editions
-- in the same work_cluster_id so clean ISBN-less EPUBs inherit the work's demand!
CREATE OR REPLACE TEMP TABLE file_signals AS
SELECT
    w.*,
    greatest(coalesce(ow.want_to_read, 0), coalesce(oi.want_to_read, 0))         AS want_to_read,
    greatest(coalesce(ow.already_read, 0), coalesce(oi.already_read, 0))         AS already_read,
    greatest(coalesce(ow.edition_count, 0), coalesce(oi.edition_count, 0))       AS edition_count,
    greatest(coalesce(ow.library_holdings, 0), coalesce(oi.library_holdings, 0)) AS library_holdings,
    greatest(coalesce(si.syllabus_count, 0), coalesce(st.syllabus_count, 0))     AS syllabus_count,
    greatest(coalesce(si.syllabus_score, 0.0), coalesce(st.syllabus_score, 0.0)) AS syllabus_score,
    greatest(coalesce(wi.wiki_citation_count, 0), coalesce(wd.wiki_citation_count, 0)) AS wiki_citation_count,
    greatest(coalesce(wi.sitelinks_count, 0), coalesce(wd.sitelinks_count, 0))   AS sitelinks_count,
    coalesce(oa.citation_count, 0)                                               AS citation_count,
    coalesce(oa.is_oa, FALSE)                                                    AS is_oa,
    coalesce(oa.oa_pdf_url, w.source_oa_pdf_url)                                 AS oa_pdf_url,
    coalesce(oa.fwci, 0.0)                                                       AS fwci
FROM work_clustered w
LEFT JOIN ol_by_work ow   ON w.resolved_ol_work_id = ow.ol_work_id
LEFT JOIN ol_by_isbn oi   ON w.isbn13 = oi.isbn13
LEFT JOIN syl_by_isbn si  ON w.isbn13 = si.isbn13
LEFT JOIN syl_by_ta st    ON w.title_key = st.title_key AND w.author_key = st.author_key
LEFT JOIN wiki_by_isbn wi ON w.isbn13 = wi.isbn13
LEFT JOIN wiki_by_doi wd  ON w.doi = wd.doi
LEFT JOIN oa_by_doi oa    ON w.doi = oa.doi;

CREATE OR REPLACE TEMP TABLE work_demand_rollup AS
SELECT
    work_cluster_id,
    bool_or(is_stem)              AS work_is_stem,
    max(want_to_read)             AS work_want_to_read,
    max(already_read)             AS work_already_read,
    max(edition_count)            AS work_edition_count,
    max(library_holdings)         AS work_library_holdings,
    max(syllabus_count)           AS work_syllabus_count,
    max(syllabus_score)           AS work_syllabus_score,
    max(wiki_citation_count)      AS work_wiki_citation_count,
    max(sitelinks_count)          AS work_sitelinks_count,
    max(citation_count)           AS work_citation_count,
    bool_or(is_oa)                AS work_is_oa,
    max(oa_pdf_url)               AS work_oa_pdf_url,
    count(*)                      AS candidate_file_count
FROM file_signals
GROUP BY work_cluster_id;

-- 5. Compute work-level demand score + file-level format/quality score,
--    and join container byte-offset pointers.
CREATE OR REPLACE TEMP TABLE scored_candidates AS
WITH joined AS (
    SELECT
        f.*,
        r.work_is_stem,
        r.work_want_to_read,
        r.work_already_read,
        r.work_edition_count,
        r.work_library_holdings,
        r.work_syllabus_count,
        r.work_syllabus_score,
        r.work_wiki_citation_count,
        r.work_sitelinks_count,
        r.work_citation_count,
        r.work_is_oa,
        r.work_oa_pdf_url,
        r.candidate_file_count,
        coalesce(cs.bt2_merkle_root, cm.bt2_merkle_root)                 AS bt2_merkle_root,
        coalesce(cs.v1_infohash, cm.v1_infohash)                         AS v1_infohash,
        coalesce(cs.v2_infohash, cm.v2_infohash)                         AS v2_infohash,
        coalesce(cs.torrent_name, cm.torrent_name)                       AS torrent_name,
        coalesce(cs.torrent_file_index, cm.torrent_file_index)           AS torrent_file_index,
        coalesce(cs.torrent_file_path, cm.torrent_file_path)             AS torrent_file_path,
        coalesce(cs.inner_path, cm.inner_path)                           AS inner_path,
        coalesce(cs.container_type, cm.container_type)                   AS container_type,
        coalesce(cs.piece_length, cm.piece_length)                       AS piece_length,
        coalesce(cs.torrent_total_length, cm.torrent_total_length)       AS torrent_total_length,
        coalesce(cs.start_piece, cm.start_piece)                         AS start_piece,
        coalesce(cs.end_piece, cm.end_piece)                             AS end_piece,
        coalesce(cs.piece_sha1_blob, cm.piece_sha1_blob)                 AS piece_sha1_blob,
        coalesce(cs.global_byte_offset, cm.global_byte_offset)           AS global_byte_offset,
        coalesce(cs.intra_piece_offset, cm.intra_piece_offset)           AS intra_piece_offset,
        coalesce(cs.container_byte_offset, cm.container_byte_offset)     AS container_byte_offset,
        coalesce(cs.byte_length, cm.byte_length)                         AS container_byte_length,
        coalesce(cs.uncompressed_length, cm.uncompressed_length)         AS uncompressed_length,
        coalesce(cs.compression_flag, cm.compression_flag)               AS compression_flag,
        coalesce(cs.raw_compression_method, cm.raw_compression_method)   AS raw_compression_method,
        coalesce(cs.crc32, cm.crc32)                                     AS crc32,
        (coalesce(cs.v1_infohash, cm.v1_infohash, cs.v2_infohash, cm.v2_infohash) IS NOT NULL)
                                                                         AS has_container_offset
    FROM file_signals f
    JOIN work_demand_rollup r ON f.work_cluster_id = r.work_cluster_id
    LEFT JOIN best_container_by_sha256 cs ON f.file_sha256 IS NOT NULL AND f.file_sha256 = cs.file_sha256
    LEFT JOIN best_container_by_md5 cm    ON cs.file_sha256 IS NULL AND f.file_md5 IS NOT NULL AND f.file_md5 = cm.file_md5
)
SELECT
    *,
    -- Work-level demand score combining Open Syllabus, OpenAlex, OpenLibrary, Wikidata, and OA WebSeed bonus.
    (
        getvariable('cfg_w_syllabus') * ln(1.0 + work_syllabus_count + work_syllabus_score)
        + getvariable('cfg_w_openalex') * ln(1.0 + work_citation_count)
        + getvariable('cfg_w_openlibrary') * ln(
            1.0 + work_want_to_read + 0.5 * work_already_read + 2.0 * work_library_holdings
        )
        + getvariable('cfg_w_wikidata') * ln(1.0 + work_wiki_citation_count + 0.25 * work_sitelinks_count)
        + CASE WHEN work_oa_pdf_url IS NOT NULL THEN getvariable('cfg_w_oa_bonus') ELSE 0.0 END
    ) AS demand_score,

    -- File-level format & quality score: splits prose (favor EPUB) vs STEM/academic (favor vector PDF).
    (
        CASE
            WHEN NOT work_is_stem THEN
                CASE
                    WHEN format = 'epub' AND filesize BETWEEN 200000 AND 5242880 THEN 115.0
                    WHEN format = 'epub' AND filesize BETWEEN 20000 AND 20971520 THEN 100.0
                    WHEN format = 'epub' THEN 75.0
                    WHEN format IN ('azw3', 'mobi', 'fb2') AND filesize <= 20971520 THEN 65.0
                    WHEN format = 'pdf' AND bytes_per_page IS NOT NULL AND bytes_per_page BETWEEN 15000 AND 153600 THEN 55.0
                    WHEN format = 'pdf' AND bytes_per_page IS NOT NULL AND bytes_per_page > 512000 THEN -40.0
                    WHEN format = 'pdf' AND filesize <= 26214400 THEN 35.0
                    WHEN format = 'pdf' AND filesize > 83886080 THEN -40.0
                    WHEN format = 'djvu' AND bytes_per_page IS NOT NULL AND bytes_per_page <= 204800 THEN 20.0
                    WHEN format = 'djvu' THEN -25.0
                    WHEN format IN ('txt', 'html', 'rtf') THEN 15.0
                    ELSE 0.0
                END
            ELSE
                -- STEM / academic / layout-heavy works: born-digital vector PDFs win decisively.
                CASE
                    WHEN format = 'pdf' AND bytes_per_page IS NOT NULL AND bytes_per_page BETWEEN 15000 AND 153600 THEN 115.0
                    WHEN format = 'pdf' AND bytes_per_page IS NOT NULL AND bytes_per_page > 153600 AND bytes_per_page <= 358400 THEN 85.0
                    WHEN format = 'pdf' AND bytes_per_page IS NOT NULL AND bytes_per_page > 512000 THEN -30.0
                    WHEN format = 'pdf' AND bytes_per_page IS NULL AND filesize BETWEEN 50000 AND 41943040 THEN 65.0
                    WHEN format = 'pdf' AND filesize > 157286400 THEN -35.0
                    WHEN format = 'pdf' THEN 40.0
                    WHEN format = 'epub' AND filesize BETWEEN 50000 AND 26214400 THEN 60.0
                    WHEN format = 'djvu' AND bytes_per_page IS NOT NULL AND bytes_per_page <= 204800 THEN 45.0
                    WHEN format = 'djvu' THEN -20.0
                    ELSE 5.0
                END
        END
        -- Metadata completeness & cryptographic verification bonuses.
        + CASE WHEN file_sha256 IS NOT NULL THEN 8.0 ELSE 0.0 END
        + CASE WHEN isbn13 IS NOT NULL OR doi IS NOT NULL THEN 5.0 ELSE 0.0 END
        + CASE WHEN has_container_offset THEN 10.0 ELSE 0.0 END
        -- Slight byte-efficiency penalty for excessively large files when smaller equivalents exist.
        - ln(1.0 + (CAST(filesize AS DOUBLE) / 1048576.0)) * 1.5
    ) AS quality_score
FROM joined;

-- 6. Apply pure-academic citation gate + demand floor, select top files per work,
--    and enforce global byte-budget cap ordered by descending work priority.
CREATE OR REPLACE TEMP TABLE per_work_winners AS
WITH eligible AS (
    SELECT
        *,
        (demand_score + getvariable('cfg_w_quality_tiebreak') * quality_score) AS work_priority_score
    FROM scored_candidates
    WHERE demand_score >= getvariable('cfg_min_demand_score')
      AND (
          -- Keep non-DOI books regardless of citation gate; for pure DOI papers,
          -- enforce min_paper_citations unless backed by syllabus, library, wiki, or OA.
          doi IS NULL
          OR work_citation_count >= getvariable('cfg_min_paper_citations')
          OR work_syllabus_count > 0
          OR work_library_holdings > 0
          OR work_wiki_citation_count > 0
          OR work_is_oa
      )
),
ranked AS (
    SELECT
        *,
        row_number() OVER (
            PARTITION BY work_cluster_id
            ORDER BY
                quality_score DESC,
                has_container_offset DESC,
                filesize ASC,
                file_identity ASC
        ) AS work_file_rank
    FROM eligible
)
SELECT *
FROM ranked
WHERE work_file_rank <= getvariable('cfg_max_files_per_work');

CREATE OR REPLACE TABLE core_manifest AS
WITH budgeted AS (
    SELECT
        *,
        row_number() OVER (
            ORDER BY work_priority_score DESC, demand_score DESC, quality_score DESC, work_cluster_id ASC, work_file_rank ASC
        ) AS global_rank,
        sum(filesize) OVER (
            ORDER BY work_priority_score DESC, demand_score DESC, quality_score DESC, work_cluster_id ASC, work_file_rank ASC
            ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
        ) AS cumulative_bytes
    FROM per_work_winners
)
SELECT
    global_rank,
    work_cluster_id,
    work_file_rank,
    file_identity,
    file_sha256,
    file_md5,
    bt2_merkle_root,
    isbn13,
    doi,
    resolved_ol_work_id     AS ol_work_id,
    title,
    author,
    language,
    year,
    format,
    filesize,
    page_count,
    bytes_per_page,
    work_is_stem            AS is_stem,
    collection,
    work_priority_score,
    demand_score,
    quality_score,
    work_syllabus_count     AS syllabus_count,
    work_citation_count     AS citation_count,
    work_want_to_read       AS want_to_read,
    work_library_holdings   AS library_holdings,
    work_wiki_citation_count AS wiki_citation_count,
    work_is_oa              AS is_oa,
    work_oa_pdf_url         AS oa_pdf_url,
    candidate_file_count,
    has_container_offset,
    v1_infohash,
    v2_infohash,
    torrent_name,
    torrent_file_index,
    torrent_file_path,
    inner_path,
    container_type,
    piece_length,
    torrent_total_length,
    start_piece,
    end_piece,
    piece_sha1_blob,
    global_byte_offset,
    intra_piece_offset,
    container_byte_offset,
    container_byte_length   AS byte_length,
    uncompressed_length,
    compression_flag,
    raw_compression_method,
    crc32,
    cumulative_bytes
FROM budgeted
WHERE cumulative_bytes <= getvariable('cfg_target_budget_bytes')
ORDER BY global_rank ASC;

CREATE OR REPLACE TABLE work_clusters AS
SELECT
    work_cluster_id,
    arg_max(title, quality_score)                 AS canonical_title,
    arg_max(author, quality_score)                AS canonical_author,
    max(isbn13)                                   AS canonical_isbn13,
    max(doi)                                      AS canonical_doi,
    max(resolved_ol_work_id)                      AS ol_work_id,
    bool_or(work_is_stem)                         AS is_stem,
    max(demand_score)                             AS demand_score,
    max(quality_score)                            AS best_quality_score,
    count(*)                                      AS candidate_count,
    arg_max(file_identity, quality_score)         AS winning_file_identity,
    arg_max(format, quality_score)                AS winning_format,
    arg_max(filesize, quality_score)              AS winning_filesize,
    (work_cluster_id IN (SELECT work_cluster_id FROM core_manifest)) AS selected_in_core
FROM scored_candidates
GROUP BY work_cluster_id
ORDER BY demand_score DESC, work_cluster_id ASC;
