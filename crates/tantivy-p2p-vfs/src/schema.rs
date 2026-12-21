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

/// Structured user search query supported identically by both Tantivy VFS and SQLite FTS5.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchQuery {
    /// Free-text query matched against title (boosted) and author.
    pub text: String,
    /// Optional exact canonical ISBN-13 filter.
    pub isbn13: Option<String>,
    /// Optional exact lowercase DOI filter.
    pub doi: Option<String>,
    /// Optional exact format filter (e.g. `"epub"`, `"pdf"`).
    pub format: Option<String>,
    /// Optional language filter (e.g. `"en"`).
    pub language: Option<String>,
    /// Optional inclusive publication year range.
    pub year_min: Option<i64>,
    pub year_max: Option<i64>,
    /// Optional STEM vs. prose filter.
    pub is_stem: Option<bool>,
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
