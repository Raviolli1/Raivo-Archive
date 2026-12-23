//! Offline SQLite FTS5 catalog searcher providing 100% air-gapped instant search
//! through the exact same [`SearchQuery`] / [`SearchResponse`] interface as the
//! chunked P2P Tantivy VFS, with matching multilingual tokenization and dynamic facets.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, OpenFlags};
use thiserror::Error;

use crate::schema::{
    compare_catalog_docs, CatalogDocument, FacetBucket, SearchHit, SearchQuery, SearchResponse,
    SearchSort, TelemetrySnapshot,
};
use crate::searcher::sort_facet_buckets;
use crate::tokenizer::{language_code_variants, normalize_language_code, tokenize_multilingual};

#[derive(Debug, Error)]
pub enum SqliteSearchError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Read-only searcher over an offline SQLite FTS5 catalog (`core_catalog.sqlite`).
pub struct OfflineSqliteSearcher {
    conn: Connection,
}

impl OfflineSqliteSearcher {
    pub fn open(path: &Path) -> Result<Self, SqliteSearchError> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(Self { conn })
    }

    pub fn search(&self, q: &SearchQuery) -> Result<SearchResponse, SqliteSearchError> {
        let limit = q.effective_limit();
        let offset = q.effective_offset();
        let (base_from, where_sql, mut params, use_fts) = build_sqlite_filter_clause(q, true, true);

        // FTS5 `bm25(catalog_fts, 3.0, 2.0, 1.0, 1.0)` returns more-negative scores for better matches.
        // Fetch raw BM25 (or demand_score) from SQLite and apply the exact log-demand boost in Rust
        // for 100% parity with MultiShardSearcher without depending on SQLITE_ENABLE_MATH_FUNCTIONS.
        let score_expr = if use_fts {
            "-bm25(catalog_fts, 3.0, 2.0, 1.0, 1.0)"
        } else {
            "d.demand_score"
        };
        let order_sql = match q.sort_by {
            SearchSort::Relevance => "raw_score DESC, d.work_cluster_id ASC",
            SearchSort::YearDesc => "(d.year IS NULL) ASC, d.year DESC, raw_score DESC, d.work_cluster_id ASC",
            SearchSort::YearAsc => "(d.year IS NULL) ASC, d.year ASC, raw_score DESC, d.work_cluster_id ASC",
            SearchSort::SizeAsc => "(d.filesize <= 0) ASC, d.filesize ASC, raw_score DESC, d.work_cluster_id ASC",
            SearchSort::SizeDesc => "d.filesize DESC, raw_score DESC, d.work_cluster_id ASC",
            SearchSort::DemandDesc => "d.demand_score DESC, raw_score DESC, d.work_cluster_id ASC",
        };
        let fetch_limit = (limit + offset + 1).saturating_mul(2).max(50);

        let sql = format!(
            "SELECT
                {score_expr} AS raw_score,
                d.work_cluster_id, d.title, d.author, d.isbn13, d.doi,
                d.language, d.format, d.year, d.is_stem, d.filesize, d.demand_score,
                d.file_sha256, d.file_md5, d.bt2_merkle_root, d.v1_infohash, d.v2_infohash,
                d.collection_name, d.oa_pdf_url, d.retrieval_json
             {base_from}
             {where_sql}
             ORDER BY {order_sql}
             LIMIT ?"
        );
        params.push(SqlValue::Integer(fetch_limit as i64));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            let raw_score: f64 = row.get(0)?;
            let raw_demand: f64 = row.get(11)?;
            let demand_score = if raw_demand.is_finite() { raw_demand } else { 0.0 };
            let raw_final = if use_fts {
                raw_score * (1.0 + 0.08 * (1.0 + demand_score.max(0.0)).ln())
            } else {
                demand_score
            };
            let final_score = if raw_final.is_finite() { raw_final } else { 0.0 };
            Ok(SearchHit {
                score: final_score,
                shard_id: "offline-sqlite-fts5".to_string(),
                doc: CatalogDocument {
                    work_cluster_id: row.get(1)?,
                    title: row.get(2)?,
                    author: row.get(3)?,
                    isbn13: row.get(4)?,
                    doi: row.get(5)?,
                    language: row.get(6)?,
                    format: row.get(7)?,
                    year: row.get(8)?,
                    is_stem: row.get::<_, i64>(9)? != 0,
                    filesize: row.get::<_, i64>(10)?.max(0) as u64,
                    demand_score,
                    file_sha256: row.get(12)?,
                    file_md5: row.get(13)?,
                    bt2_merkle_root: row.get(14)?,
                    v1_infohash: row.get(15)?,
                    v2_infohash: row.get(16)?,
                    collection_name: row.get(17)?,
                    oa_pdf_url: row.get(18)?,
                    retrieval_json: row.get(19)?,
                },
            })
        })?;

        let mut hits = Vec::new();
        for r in rows {
            hits.push(r?);
        }
        hits.sort_by(|a, b| compare_catalog_docs(&a.doc, a.score, &b.doc, b.score, q.sort_by));

        let total_candidates_matched = self.count_matches(q).unwrap_or(hits.len());
        let language_facets = self.query_language_facets(q).unwrap_or_default();
        let format_facets = self.query_format_facets(q).unwrap_or_default();

        let has_more = total_candidates_matched > offset + limit || hits.len() > offset + limit;
        let paged_hits = hits.into_iter().skip(offset).take(limit).collect();
        Ok(SearchResponse {
            hits: paged_hits,
            total_candidates_matched,
            has_more,
            telemetry: TelemetrySnapshot::default(),
            language_facets,
            format_facets,
        })
    }

    fn count_matches(&self, q: &SearchQuery) -> Result<usize, SqliteSearchError> {
        let (base_from, where_sql, params, _) = build_sqlite_filter_clause(q, true, true);
        let sql = format!("SELECT COUNT(*) {base_from} {where_sql}");
        let count: i64 = self
            .conn
            .query_row(&sql, params_from_iter(params.iter()), |row| row.get(0))?;
        Ok(count.max(0) as usize)
    }

    fn query_language_facets(&self, q: &SearchQuery) -> Result<Vec<FacetBucket>, SqliteSearchError> {
        let (base_from, where_sql, params, _) = build_sqlite_filter_clause(q, false, true);
        let sql = format!(
            "SELECT d.language, COUNT(*) AS cnt
             {base_from}
             {where_sql}
             GROUP BY d.language"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut counts: HashMap<String, u64> = HashMap::new();
        for row in rows {
            let (lang_opt, cnt) = row?;
            if let Some(raw) = lang_opt {
                if let Some(norm) = normalize_language_code(&raw) {
                    *counts.entry(norm).or_insert(0) += cnt.max(0) as u64;
                }
            }
        }
        Ok(sort_facet_buckets(counts, 64))
    }

    fn query_format_facets(&self, q: &SearchQuery) -> Result<Vec<FacetBucket>, SqliteSearchError> {
        let (base_from, where_sql, params, _) = build_sqlite_filter_clause(q, true, false);
        let sql = format!(
            "SELECT LOWER(d.format), COUNT(*) AS cnt
             {base_from}
             {where_sql}
             GROUP BY LOWER(d.format)"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut counts: HashMap<String, u64> = HashMap::new();
        for row in rows {
            let (fmt, cnt) = row?;
            let norm = fmt.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                *counts.entry(norm).or_insert(0) += cnt.max(0) as u64;
            }
        }
        Ok(sort_facet_buckets(counts, 32))
    }
}

fn build_sqlite_filter_clause(
    q: &SearchQuery,
    include_language: bool,
    include_format: bool,
) -> (&'static str, String, Vec<SqlValue>, bool) {
    let mut where_clauses: Vec<String> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();

    let trimmed = q.text.trim();
    let fts_tokens = tokenize_multilingual(trimmed);
    let use_fts = !fts_tokens.is_empty();

    let base_from = if use_fts {
        let fts_expr = build_fts5_match_expr(&fts_tokens);
        params.push(SqlValue::Text(fts_expr));
        where_clauses.push("catalog_fts MATCH ?".to_string());
        "FROM catalog_fts f JOIN catalog_docs d ON d.rowid = f.rowid"
    } else {
        "FROM catalog_docs d"
    };

    if let Some(ref isbn) = q.isbn13 {
        let digits: String = isbn.chars().filter(char::is_ascii_digit).collect();
        let cleaned = if digits.len() == 13 {
            digits
        } else {
            isbn.trim().to_owned()
        };
        if !cleaned.is_empty() {
            where_clauses.push("d.isbn13 = ?".to_string());
            params.push(SqlValue::Text(cleaned));
        }
    }
    if let Some(ref doi) = q.doi {
        let cleaned = doi.trim().to_ascii_lowercase();
        if !cleaned.is_empty() {
            where_clauses.push("LOWER(d.doi) = ?".to_string());
            params.push(SqlValue::Text(cleaned));
        }
    }
    if include_format {
        if let Some(ref fmt) = q.format {
            let cleaned = fmt.trim().to_ascii_lowercase();
            if !cleaned.is_empty() {
                where_clauses.push("LOWER(d.format) = ?".to_string());
                params.push(SqlValue::Text(cleaned));
            }
        }
    }
    if include_language {
        if let Some(ref lang) = q.language {
            let variants = language_code_variants(lang);
            if variants.len() == 1 {
                where_clauses.push("LOWER(d.language) = ?".to_string());
                params.push(SqlValue::Text(variants[0].clone()));
            } else if variants.len() > 1 {
                let placeholders = vec!["?"; variants.len()].join(", ");
                where_clauses.push(format!("LOWER(d.language) IN ({placeholders})"));
                for v in variants {
                    params.push(SqlValue::Text(v));
                }
            }
        }
    }
    if let Some(stem) = q.is_stem {
        where_clauses.push("d.is_stem = ?".to_string());
        params.push(SqlValue::Integer(if stem { 1 } else { 0 }));
    }
    if let Some(ymin) = q.year_min {
        where_clauses.push("d.year >= ?".to_string());
        params.push(SqlValue::Integer(ymin));
    }
    if let Some(ymax) = q.year_max {
        where_clauses.push("d.year <= ?".to_string());
        params.push(SqlValue::Integer(ymax));
    }
    if let Some(min_sz) = q.min_filesize {
        where_clauses.push("d.filesize >= ?".to_string());
        params.push(SqlValue::Integer(min_sz.min(i64::MAX as u64) as i64));
    }
    if let Some(max_sz) = q.max_filesize {
        where_clauses.push("d.filesize <= ?".to_string());
        params.push(SqlValue::Integer(max_sz.min(i64::MAX as u64) as i64));
    }
    if q.p2p_only == Some(true) {
        where_clauses.push(
            "(COALESCE(TRIM(d.v2_infohash), '') != '' OR COALESCE(TRIM(d.v1_infohash), '') != '' OR COALESCE(TRIM(d.retrieval_json), '') != '')"
                .to_string(),
        );
    }

    let where_sql = if where_clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };

    (base_from, where_sql, params, use_fts)
}

fn build_fts5_match_expr(tokens: &[String]) -> String {
    let quoted: Vec<String> = tokens
        .iter()
        .map(|tok| tok.replace('"', ""))
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{tok}\""))
        .collect();
    if quoted.is_empty() {
        "\"\"".to_string()
    } else {
        quoted.join(" AND ")
    }
}
