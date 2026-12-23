//! Canonical Tantivy schema, document model, and unified search query/hit types
//! shared by the static chunked Tantivy VFS and the offline SQLite FTS5 searcher.

use serde::{Deserialize, Serialize};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, FAST, INDEXED, STORED, STRING,
};

/// Canonical document record indexed into both Tantivy shards and offline SQLite FTS5.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogDocument {
    pub work_cluster_id: String,
    pub title: String,
    pub author: Option<String>,
    pub isbn13: Option<String>,
    pub doi: Option<String>,
    pub language: Option<String>,
    pub format: String,
    pub year: Option<i64>,
    pub is_stem: bool,
    pub filesize: u64,
    pub demand_score: f64,
    pub file_sha256: Option<String>,
    pub file_md5: Option<String>,
    pub bt2_merkle_root: Option<String>,
    pub v1_infohash: Option<String>,
    pub v2_infohash: Option<String>,
    pub collection_name: Option<String>,
    pub oa_pdf_url: Option<String>,
    /// Compact JSON payload holding full Phase 2 retrieval fields (`ContainerOffsetRecord`
    /// slice geometry or v2 collection relative path).
    pub retrieval_json: Option<String>,
}

impl CatalogDocument {
    /// Returns `true` when this work carries at least one decentralized BitTorrent P2P
    /// transport (Hot v2 infohash, legacy v1 infohash, or cold container slice geometry).
    pub fn has_p2p_swarm(&self) -> bool {
        self.v2_infohash
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .v1_infohash
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self
                .retrieval_json
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }
}

/// Sort mode supported across Tantivy VFS, offline SQLite FTS5, federated curator search,
/// and multi-source (OPDS + Nostr) merging.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    /// BM25 relevance score boosted by community demand (default).
    #[default]
    Relevance,
    /// Publication year descending (newest first; undated works sort last).
    YearDesc,
    /// Publication year ascending (oldest first; undated works sort last).
    YearAsc,
    /// File size ascending (smallest known files first; unknown `0` size sorts last).
    SizeAsc,
    /// File size descending (largest files first).
    SizeDesc,
    /// Community demand / popularity score descending.
    DemandDesc,
}

/// Total-order descending comparator for `f64` scores/demand metrics that satisfies strict weak
/// ordering for every `f64` value (finite values sorted descending with `-0.0 == 0.0`, non-finite
/// and `NaN` values placed last and treated as equal) so Rust 1.81+ driftsort never panics.
pub fn cmp_f64_desc(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_finite(), b.is_finite()) {
        (true, true) => {
            let na = if a == 0.0 { 0.0 } else { a };
            let nb = if b == 0.0 { 0.0 } else { b };
            nb.total_cmp(&na)
        }
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => std::cmp::Ordering::Equal,
    }
}

/// Compares two candidate catalog works according to `sort_by`, using `score` as primary
/// key for [`SearchSort::Relevance`] and secondary tie-breaker for all other sort modes.
pub fn compare_catalog_docs(
    a: &CatalogDocument,
    a_score: f64,
    b: &CatalogDocument,
    b_score: f64,
    sort_by: SearchSort,
) -> std::cmp::Ordering {
    let score_desc = || cmp_f64_desc(a_score, b_score);

    let primary = match sort_by {
        SearchSort::Relevance => score_desc(),
        SearchSort::YearDesc => match (a.year, b.year) {
            (Some(ya), Some(yb)) => yb.cmp(&ya),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        },
        SearchSort::YearAsc => match (a.year, b.year) {
            (Some(ya), Some(yb)) => ya.cmp(&yb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        },
        SearchSort::SizeAsc => match (a.filesize > 0, b.filesize > 0) {
            (true, true) => a.filesize.cmp(&b.filesize),
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => std::cmp::Ordering::Equal,
        },
        SearchSort::SizeDesc => b.filesize.cmp(&a.filesize),
        SearchSort::DemandDesc => cmp_f64_desc(a.demand_score, b.demand_score),
    };

    primary
        .then_with(score_desc)
        .then_with(|| a.work_cluster_id.cmp(&b.work_cluster_id))
}

/// Structured user search query supported identically by both Tantivy VFS and SQLite FTS5.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchQuery {
    /// Free-text query matched against title (boosted) and author.
    pub text: String,
    /// Optional exact canonical ISBN-13 filter.
    pub isbn13: Option<String>,
    /// Optional exact lowercase DOI filter.
    pub doi: Option<String>,
    /// Optional exact format filter (e.g. `"epub"`, `"pdf"`, `"fb2"`, `"cbz"`).
    pub format: Option<String>,
    /// Optional language filter (e.g. `"en"`).
    pub language: Option<String>,
    /// Optional inclusive publication year range.
    pub year_min: Option<i64>,
    pub year_max: Option<i64>,
    /// Optional STEM vs. prose filter.
    pub is_stem: Option<bool>,
    /// Optional inclusive file size bounds in bytes.
    #[serde(default)]
    pub min_filesize: Option<u64>,
    #[serde(default)]
    pub max_filesize: Option<u64>,
    /// Optional sort order (defaults to BM25 + demand relevance).
    #[serde(default)]
    pub sort_by: SearchSort,
    /// When `Some(true)`, restrict results to works with BitTorrent P2P swarm metadata.
    #[serde(default)]
    pub p2p_only: Option<bool>,
    /// Maximum hits to return (default 20).
    pub limit: usize,
    /// Pagination offset (default 0).
    pub offset: usize,
}

impl SearchQuery {
    pub fn text(query: impl Into<String>) -> Self {
        Self {
            text: query.into(),
            limit: 20,
            ..Default::default()
        }
    }

    pub fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            20
        } else {
            self.limit.min(500)
        }
    }

    pub fn effective_offset(&self) -> usize {
        self.offset.min(2_000)
    }
}

/// Single ranked search result returned to desktop/mobile clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub score: f64,
    pub shard_id: String,
    pub doc: CatalogDocument,
}

/// Snapshot of chunk-level I/O telemetry proving sub-index range fetching.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub chunks_requested: u64,
    pub mem_cache_hits: u64,
    pub disk_cache_hits: u64,
    pub remote_fetches: u64,
    pub remote_bytes_fetched: u64,
    pub total_index_bytes: u64,
}

use crate::tokenizer::MULTILINGUAL_TOKENIZER_NAME;

/// Count of matching works for a facet value (e.g. language `"es"` or format `"epub"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetBucket {
    pub value: String,
    pub count: u64,
}

/// Full response returned by both `MultiShardSearcher` and `OfflineSqliteSearcher`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub total_candidates_matched: usize,
    #[serde(default)]
    pub has_more: bool,
    pub telemetry: TelemetrySnapshot,
    #[serde(default)]
    pub language_facets: Vec<FacetBucket>,
    #[serde(default)]
    pub format_facets: Vec<FacetBucket>,
}

/// Handle to every Tantivy field in the canonical catalog schema.
#[derive(Debug, Clone)]
pub struct CatalogSchema {
    pub schema: Schema,
    pub work_cluster_id: Field,
    pub title: Field,
    pub author: Field,
    pub isbn13: Field,
    pub doi: Field,
    pub language: Field,
    pub format: Field,
    pub year: Field,
    pub is_stem: Field,
    pub filesize: Field,
    pub demand_score: Field,
    pub file_sha256: Field,
    pub file_md5: Field,
    pub bt2_merkle_root: Field,
    pub v1_infohash: Field,
    pub v2_infohash: Field,
    pub collection_name: Field,
    pub oa_pdf_url: Field,
    pub retrieval_json: Field,
}

impl CatalogSchema {
    /// Constructs the canonical Tantivy schema for bibliographic search shards.
    pub fn build() -> Self {
        let mut builder = Schema::builder();

        let text_indexed_stored = TextOptions::default()
            .set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer(MULTILINGUAL_TOKENIZER_NAME)
                    .set_index_option(IndexRecordOption::WithFreqsAndPositions),
            )
            .set_stored();

        let work_cluster_id = builder.add_text_field("work_cluster_id", STRING | STORED);
        let title = builder.add_text_field("title", text_indexed_stored.clone());
        let author = builder.add_text_field("author", text_indexed_stored);
        let isbn13 = builder.add_text_field("isbn13", STRING | STORED);
        let doi = builder.add_text_field("doi", STRING | STORED);
        let language = builder.add_text_field("language", STRING | STORED | FAST);
        let format = builder.add_text_field("format", STRING | STORED | FAST);
        let year = builder.add_i64_field("year", INDEXED | STORED | FAST);
        let is_stem = builder.add_bool_field("is_stem", INDEXED | STORED | FAST);
        let filesize = builder.add_u64_field("filesize", INDEXED | STORED | FAST);
        let demand_score = builder.add_f64_field("demand_score", STORED | FAST);
        let file_sha256 = builder.add_text_field("file_sha256", STRING | STORED);
        let file_md5 = builder.add_text_field("file_md5", STRING | STORED);
        let bt2_merkle_root = builder.add_text_field("bt2_merkle_root", STRING | STORED);
        let v1_infohash = builder.add_text_field("v1_infohash", STRING | STORED);
        let v2_infohash = builder.add_text_field("v2_infohash", STRING | STORED);
        let collection_name = builder.add_text_field("collection_name", STRING | STORED);
        let oa_pdf_url = builder.add_text_field("oa_pdf_url", STORED);
        let retrieval_json = builder.add_text_field("retrieval_json", STORED);

        let schema = builder.build();
        Self {
            schema,
            work_cluster_id,
            title,
            author,
            isbn13,
            doi,
            language,
            format,
            year,
            is_stem,
            filesize,
            demand_score,
            file_sha256,
            file_md5,
            bt2_merkle_root,
            v1_infohash,
            v2_infohash,
            collection_name,
            oa_pdf_url,
            retrieval_json,
        }
    }
}
