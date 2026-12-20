//! Multi-shard Tantivy searcher over Base + Incremental Delta shards with
//! tombstone filtering, work deduplication (newer delta wins), and demand-boosted BM25.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tantivy::collector::TopDocs;
use tantivy::query::{AllQuery, BooleanQuery, Occur, Query, QueryParser, RangeQuery, TermQuery};
use tantivy::schema::{IndexRecordOption, Value};
use tantivy::{Index, IndexReader, ReloadPolicy, TantivyDocument, Term};
use thiserror::Error;

use crate::schema::{
    CatalogDocument, CatalogSchema, SearchHit, SearchQuery, SearchResponse, TelemetrySnapshot,
};
use crate::vfs::{ChunkedVfsDirectory, VfsTelemetry};

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("Tantivy search error: {0}")]
    Tantivy(#[from] tantivy::TantivyError),
    #[error("query parse error: {0}")]
    QueryParse(#[from] tantivy::query::QueryParserError),
    #[error("no shards configured in MultiShardSearcher")]
    NoShards,
}

struct OpenedShard {
    shard_id: String,
    priority_order: usize, // higher = newer delta
    reader: IndexReader,
    telemetry: Arc<VfsTelemetry>,
    tombstones: Vec<String>,
}

/// Searches across an immutable Base Tantivy shard plus zero or more incremental
/// Delta shards backed by [`ChunkedVfsDirectory`].
pub struct MultiShardSearcher {
    fields: CatalogSchema,
    shards: Vec<OpenedShard>,
    tombstones: HashSet<String>,
}

impl MultiShardSearcher {
    /// Opens `base` plus `deltas` (ordered oldest -> newest).
    pub fn open(
        base: ChunkedVfsDirectory,
        deltas: Vec<ChunkedVfsDirectory>,
    ) -> Result<Self, SearchError> {
        let fields = CatalogSchema::build();
        let mut shards = Vec::with_capacity(1 + deltas.len());
        let mut tombstones = HashSet::new();

        for (order, dir) in std::iter::once(base).chain(deltas).enumerate() {
            let shard_id = dir.manifest().shard_id.clone();
            let shard_tombstones = dir.manifest().tombstones.clone();
            for t in &shard_tombstones {
                tombstones.insert(t.clone());
            }
            let telemetry = dir.telemetry();
            let index = Index::open(dir)?;
            let reader = index
                .reader_builder()
                .reload_policy(ReloadPolicy::Manual)
                .try_into()?;
            shards.push(OpenedShard {
                shard_id,
                priority_order: order,
                reader,
                telemetry,
                tombstones: shard_tombstones,
            });
        }

        if shards.is_empty() {
            return Err(SearchError::NoShards);
        }

        Ok(Self {
            fields,
            shards,
            tombstones,
        })
    }

    /// Executes a structured + full-text search across all shards, fetching ONLY
    /// the `128 KiB` index chunks touched by this query.
    pub fn search(&self, q: &SearchQuery) -> Result<SearchResponse, SearchError> {
        let limit = q.effective_limit();
        let per_shard_fetch = (limit + q.offset).saturating_mul(2).max(50);

        // Track best hit per `work_cluster_id`: newer delta supersedes older base/delta.
        let mut merged: HashMap<String, (usize, SearchHit)> = HashMap::new();
        let mut total_candidates = 0usize;

        for shard in &self.shards {
            let searcher = shard.reader.searcher();
            let tantivy_query = self.build_query(searcher.index(), q)?;
            let top_docs = searcher.search(
                &tantivy_query,
                &TopDocs::with_limit(per_shard_fetch).order_by_score(),
            )?;
            total_candidates += top_docs.len();

            for (bm25_score, doc_addr) in top_docs {
                let retrieved: TantivyDocument = searcher.doc(doc_addr)?;
                let doc = self.extract_doc(&retrieved);

                // If a newer shard tombstoned this work or file hash, skip older shard entry!
                let is_tombstoned_by_newer = self.shards.iter().any(|later| {
                    later.priority_order > shard.priority_order
                        && (later.tombstones.iter().any(|t| t == &doc.work_cluster_id)
                            || doc
                                .file_sha256
                                .as_deref()
                                .map(|s| later.tombstones.iter().any(|t| t == s))
                                .unwrap_or(false))
                });
                if is_tombstoned_by_newer {
                    continue;
                }
                // Also honor self-shard tombstones for non-replacement deletions.
                if shard.priority_order == 0
                    && self.tombstones.contains(&doc.work_cluster_id)
                    && !self
                        .shards
                        .iter()
                        .any(|later| later.priority_order > 0 && !later.tombstones.is_empty())
                {
                    continue;
                }

                let demand_boost = 1.0 + 0.08 * (1.0 + doc.demand_score.max(0.0)).ln();
                let final_score = (bm25_score as f64) * demand_boost;

                let hit = SearchHit {
                    score: final_score,
                    shard_id: shard.shard_id.clone(),
                    doc,
                };

                let key = hit.doc.work_cluster_id.clone();
                match merged.get(&key) {
                    Some((prev_order, prev_hit)) => {
                        if shard.priority_order > *prev_order
                            || (shard.priority_order == *prev_order && hit.score > prev_hit.score)
                        {
                            merged.insert(key, (shard.priority_order, hit));
                        }
                    }
                    None => {
                        merged.insert(key, (shard.priority_order, hit));
                    }
                }
            }
        }

        let mut ranked: Vec<SearchHit> = merged.into_values().map(|(_, hit)| hit).collect();
        ranked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.doc.work_cluster_id.cmp(&b.doc.work_cluster_id))
        });

        let hits = ranked
            .into_iter()
            .skip(q.offset)
            .take(limit)
            .collect();

        Ok(SearchResponse {
            hits,
            total_candidates_matched: total_candidates,
            telemetry: self.combined_telemetry(),
        })
    }

    pub fn combined_telemetry(&self) -> TelemetrySnapshot {
        let mut agg = TelemetrySnapshot::default();
        for shard in &self.shards {
            let snap = shard.telemetry.snapshot();
            agg.chunks_requested += snap.chunks_requested;
            agg.mem_cache_hits += snap.mem_cache_hits;
            agg.disk_cache_hits += snap.disk_cache_hits;
            agg.remote_fetches += snap.remote_fetches;
            agg.remote_bytes_fetched += snap.remote_bytes_fetched;
            agg.total_index_bytes += snap.total_index_bytes;
        }
        agg
    }

    fn build_query(&self, index: &Index, q: &SearchQuery) -> Result<Box<dyn Query>, SearchError> {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        let trimmed = q.text.trim();
        if !trimmed.is_empty() {
            let mut parser = QueryParser::for_index(index, vec![self.fields.title, self.fields.author]);
            parser.set_field_boost(self.fields.title, 3.0);
            parser.set_field_boost(self.fields.author, 2.0);
            let parsed = parser.parse_query(trimmed)?;
            clauses.push((Occur::Must, parsed));
        }

        if let Some(ref isbn) = q.isbn13 {
            let term = Term::from_field_text(self.fields.isbn13, isbn);
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
            ));
        }
        if let Some(ref doi) = q.doi {
            let term = Term::from_field_text(self.fields.doi, &doi.to_ascii_lowercase());
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
            ));
        }
        if let Some(ref fmt) = q.format {
            let term = Term::from_field_text(self.fields.format, &fmt.to_ascii_lowercase());
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
            ));
        }
        if let Some(ref lang) = q.language {
            let term = Term::from_field_text(self.fields.language, &lang.to_ascii_lowercase());
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
            ));
        }
        if let Some(stem) = q.is_stem {
            let term = Term::from_field_bool(self.fields.is_stem, stem);
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
            ));
        }
        if q.year_min.is_some() || q.year_max.is_some() {
            let lower = q
                .year_min
                .map(|y| std::ops::Bound::Included(Term::from_field_i64(self.fields.year, y)))
                .unwrap_or(std::ops::Bound::Unbounded);
            let upper = q
                .year_max
                .map(|y| std::ops::Bound::Included(Term::from_field_i64(self.fields.year, y)))
                .unwrap_or(std::ops::Bound::Unbounded);
            clauses.push((Occur::Must, Box::new(RangeQuery::new(lower, upper))));
        }

        if clauses.is_empty() {
            Ok(Box::new(AllQuery))
        } else {
            Ok(Box::new(BooleanQuery::new(clauses)))
        }
    }

    fn extract_doc(&self, doc: &TantivyDocument) -> CatalogDocument {
        let get_str = |f| {
            doc.get_first(f)
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        };
        CatalogDocument {
            work_cluster_id: get_str(self.fields.work_cluster_id).unwrap_or_default(),
            title: get_str(self.fields.title).unwrap_or_default(),
            author: get_str(self.fields.author),
            isbn13: get_str(self.fields.isbn13),
            doi: get_str(self.fields.doi),
            language: get_str(self.fields.language),
            format: get_str(self.fields.format).unwrap_or_default(),
            year: doc.get_first(self.fields.year).and_then(|v| v.as_i64()),
            is_stem: doc
                .get_first(self.fields.is_stem)
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            filesize: doc
                .get_first(self.fields.filesize)
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            demand_score: doc
                .get_first(self.fields.demand_score)
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0),
            file_sha256: get_str(self.fields.file_sha256),
            file_md5: get_str(self.fields.file_md5),
            bt2_merkle_root: get_str(self.fields.bt2_merkle_root),
            v1_infohash: get_str(self.fields.v1_infohash),
            v2_infohash: get_str(self.fields.v2_infohash),
            collection_name: get_str(self.fields.collection_name),
            oa_pdf_url: get_str(self.fields.oa_pdf_url),
            retrieval_json: get_str(self.fields.retrieval_json),
        }
    }
}
