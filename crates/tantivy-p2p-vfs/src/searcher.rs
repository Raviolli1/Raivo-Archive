//! Multi-shard Tantivy searcher over Base + Incremental Delta shards with
//! tombstone filtering, work deduplication (newer delta wins), demand-boosted BM25,
//! multilingual query parsing with automatic typo-tolerant fallback, and zero-allocation
//! dynamic language/format facet aggregation.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tantivy::collector::{Collector, SegmentCollector, TopDocs};
use tantivy::columnar::StrColumn;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, FuzzyTermQuery, Occur, Query, QueryParser, RangeQuery,
    TermQuery,
};
use tantivy::schema::{IndexRecordOption, Value};
use tantivy::{
    DocAddress, DocId, Index, IndexReader, ReloadPolicy, Score, SegmentOrdinal, SegmentReader,
    TantivyDocument, Term,
};
use thiserror::Error;

use crate::schema::{
    compare_catalog_docs, CatalogDocument, CatalogSchema, FacetBucket, SearchHit, SearchQuery,
    SearchResponse, SearchSort, TelemetrySnapshot,
};
use crate::tokenizer::{
    contains_cjk, language_code_variants, normalize_language_code, register_multilingual_tokenizer,
    tokenize_multilingual,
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

/// Aggregated fast-field facet counts + exact matched document count from a shard query.
#[derive(Debug, Default, Clone)]
struct ShardFacetTotals {
    matched_docs: u64,
    languages: HashMap<String, u64>,
    formats: HashMap<String, u64>,
}

/// Zero-allocation-per-doc Tantivy collector counting fast-field `language` and/or `format`
/// term ordinals directly over [`StrColumn`]s, resolving ordinal strings once per segment.
struct FastFacetCollector {
    collect_language: bool,
    collect_format: bool,
}

impl FastFacetCollector {
    fn language_only() -> Self {
        Self {
            collect_language: true,
            collect_format: false,
        }
    }

    fn format_only() -> Self {
        Self {
            collect_language: false,
            collect_format: true,
        }
    }
}

struct FastFacetSegmentCollector {
    matched_docs: u64,
    lang_col: Option<StrColumn>,
    lang_counts: Vec<u64>,
    fmt_col: Option<StrColumn>,
    fmt_counts: Vec<u64>,
}

impl Collector for FastFacetCollector {
    type Fruit = ShardFacetTotals;
    type Child = FastFacetSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let lang_col = if self.collect_language {
            segment.fast_fields().str("language")?
        } else {
            None
        };
        let lang_len = lang_col.as_ref().map(|c| c.num_terms()).unwrap_or(0);

        let fmt_col = if self.collect_format {
            segment.fast_fields().str("format")?
        } else {
            None
        };
        let fmt_len = fmt_col.as_ref().map(|c| c.num_terms()).unwrap_or(0);

        Ok(FastFacetSegmentCollector {
            matched_docs: 0,
            lang_col,
            lang_counts: vec![0u64; lang_len],
            fmt_col,
            fmt_counts: vec![0u64; fmt_len],
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, segment_fruits: Vec<Self::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut merged = ShardFacetTotals::default();
        for f in segment_fruits {
            merged.matched_docs += f.matched_docs;
            for (k, v) in f.languages {
                *merged.languages.entry(k).or_insert(0) += v;
            }
            for (k, v) in f.formats {
                *merged.formats.entry(k).or_insert(0) += v;
            }
        }
        Ok(merged)
    }
}

impl SegmentCollector for FastFacetSegmentCollector {
    type Fruit = ShardFacetTotals;

    fn collect(&mut self, doc: DocId, _score: Score) {
        self.matched_docs += 1;
        if let Some(ref col) = self.lang_col {
            if let Some(ord) = col.ords().first(doc) {
                let idx = ord as usize;
                if idx < self.lang_counts.len() {
                    self.lang_counts[idx] += 1;
                }
            }
        }
        if let Some(ref col) = self.fmt_col {
            if let Some(ord) = col.ords().first(doc) {
                let idx = ord as usize;
                if idx < self.fmt_counts.len() {
                    self.fmt_counts[idx] += 1;
                }
            }
        }
    }

    fn harvest(self) -> Self::Fruit {
        let mut out = ShardFacetTotals {
            matched_docs: self.matched_docs,
            languages: HashMap::new(),
            formats: HashMap::new(),
        };

        if let Some(col) = self.lang_col {
            let mut buf = String::new();
            for (ord, count) in self.lang_counts.into_iter().enumerate() {
                if count == 0 {
                    continue;
                }
                buf.clear();
                if col.ord_to_str(ord as u64, &mut buf).unwrap_or(false) {
                    if let Some(norm) = normalize_language_code(&buf) {
                        *out.languages.entry(norm).or_insert(0) += count;
                    }
                }
            }
        }

        if let Some(col) = self.fmt_col {
            let mut buf = String::new();
            for (ord, count) in self.fmt_counts.into_iter().enumerate() {
                if count == 0 {
                    continue;
                }
                buf.clear();
                if col.ord_to_str(ord as u64, &mut buf).unwrap_or(false) {
                    let norm = buf.trim().to_ascii_lowercase();
                    if !norm.is_empty() {
                        *out.formats.entry(norm).or_insert(0) += count;
                    }
                }
            }
        }

        out
    }
}

/// Converts a raw facet count map into sorted [`FacetBucket`]s (descending by count,
/// tie-broken alphabetically by value).
pub fn sort_facet_buckets(counts: HashMap<String, u64>, max_buckets: usize) -> Vec<FacetBucket> {
    let mut out: Vec<FacetBucket> = counts
        .into_iter()
        .filter(|(k, v)| !k.trim().is_empty() && *v > 0)
        .map(|(value, count)| FacetBucket { value, count })
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
    out.truncate(max_buckets);
    out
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
            register_multilingual_tokenizer(&index);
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

    /// Executes a structured + multilingual full-text search across all shards, fetching
    /// ONLY the `128 KiB` index chunks touched by this query. Automatically falls back to
    /// edit-distance-1 typo-tolerant fuzzy matching when an exact text query finds no hits,
    /// and returns live disjunctive language & format facet counts.
    pub fn search(&self, q: &SearchQuery) -> Result<SearchResponse, SearchError> {
        let mut resp = self.execute_search(q, false)?;

        // Automatic typo / transliteration rescue: only incur fuzzy FST expansion when
        // the exact query matched zero hits on a non-empty free-text query!
        if resp.hits.is_empty() && !q.text.trim().is_empty() {
            let fuzzy_resp = self.execute_search(q, true)?;
            if !fuzzy_resp.hits.is_empty() {
                resp = fuzzy_resp;
            }
        }

        Ok(resp)
    }

    fn execute_search(
        &self,
        q: &SearchQuery,
        fuzzy_fallback: bool,
    ) -> Result<SearchResponse, SearchError> {
        let limit = q.effective_limit();
        let offset = q.effective_offset();
        let need = offset + limit + 1;
        let base_fetch = need.saturating_mul(2).max(50);
        let p2p_only = q.p2p_only == Some(true);
        let per_shard_fetch = if p2p_only {
            base_fetch.saturating_mul(3).max(200)
        } else {
            base_fetch
        };

        let has_lang_filter = q
            .language
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_fmt_filter = q.format.as_deref().is_some_and(|s| !s.trim().is_empty());

        // Track best hit per `work_cluster_id`: newer delta supersedes older base/delta.
        let mut merged: HashMap<String, (usize, SearchHit)> = HashMap::new();
        let mut total_candidates = 0usize;
        let mut any_shard_truncated = false;
        let mut combined_lang_facets: HashMap<String, u64> = HashMap::new();
        let mut combined_fmt_facets: HashMap<String, u64> = HashMap::new();

        for shard in &self.shards {
            let searcher = shard.reader.searcher();
            let index = searcher.index();
            let tantivy_query = self.build_query(index, q, true, true, fuzzy_fallback)?;

            // Collect TopDocs + whichever facets are NOT filtered on the main pass in ONE sweep!
            let primary_facets_collector = FastFacetCollector {
                collect_language: !has_lang_filter,
                collect_format: !has_fmt_filter,
            };

            let (top_docs, primary_facets) = collect_shard_top_docs_and_facets(
                &searcher,
                &*tantivy_query,
                q.sort_by,
                per_shard_fetch,
                primary_facets_collector,
            )?;
            if top_docs.len() >= per_shard_fetch
                && (primary_facets.matched_docs as usize) > per_shard_fetch
            {
                any_shard_truncated = true;
            }
            total_candidates += primary_facets.matched_docs as usize;

            for (lang, cnt) in primary_facets.languages {
                *combined_lang_facets.entry(lang).or_insert(0) += cnt;
            }
            for (fmt, cnt) in primary_facets.formats {
                *combined_fmt_facets.entry(fmt).or_insert(0) += cnt;
            }

            // Disjunctive sibling language facets: keep all sibling language counts visible
            // even while the user is filtering by a specific language!
            if has_lang_filter {
                let lang_query = self.build_query(index, q, false, true, fuzzy_fallback)?;
                let lang_facets =
                    searcher.search(&lang_query, &FastFacetCollector::language_only())?;
                for (lang, cnt) in lang_facets.languages {
                    *combined_lang_facets.entry(lang).or_insert(0) += cnt;
                }
            }

            // Disjunctive sibling format facets: keep all sibling format counts visible
            // while filtering by a specific format.
            if has_fmt_filter {
                let fmt_query = self.build_query(index, q, true, false, fuzzy_fallback)?;
                let fmt_facets =
                    searcher.search(&fmt_query, &FastFacetCollector::format_only())?;
                for (fmt, cnt) in fmt_facets.formats {
                    *combined_fmt_facets.entry(fmt).or_insert(0) += cnt;
                }
            }

            for (bm25_score, doc_addr) in top_docs {
                let retrieved: TantivyDocument = searcher.doc(doc_addr)?;
                let doc = self.extract_doc(&retrieved);

                if p2p_only && !doc.has_p2p_swarm() {
                    continue;
                }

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
        ranked.sort_by(|a, b| compare_catalog_docs(&a.doc, a.score, &b.doc, b.score, q.sort_by));

        let effective_total = if !any_shard_truncated || p2p_only {
            ranked.len()
        } else {
            total_candidates.max(ranked.len())
        };
        let has_more = ranked.len() > offset + limit
            || (any_shard_truncated && !p2p_only && total_candidates > offset + limit);

        let hits = ranked.into_iter().skip(offset).take(limit).collect();

        Ok(SearchResponse {
            hits,
            total_candidates_matched: effective_total,
            has_more,
            telemetry: self.combined_telemetry(),
            language_facets: sort_facet_buckets(combined_lang_facets, 64),
            format_facets: sort_facet_buckets(combined_fmt_facets, 32),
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

    fn build_query(
        &self,
        index: &Index,
        q: &SearchQuery,
        include_language: bool,
        include_format: bool,
        fuzzy_fallback: bool,
    ) -> Result<Box<dyn Query>, SearchError> {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        let trimmed = q.text.trim();
        if !trimmed.is_empty() {
            if fuzzy_fallback {
                if let Some(fuzzy_q) = self.build_fuzzy_text_query(trimmed) {
                    clauses.push((Occur::Must, fuzzy_q));
                } else {
                    let mut parser =
                        QueryParser::for_index(index, vec![self.fields.title, self.fields.author]);
                    parser.set_field_boost(self.fields.title, 3.0);
                    parser.set_field_boost(self.fields.author, 2.0);
                    let (parsed, _errs) = parser.parse_query_lenient(trimmed);
                    clauses.push((Occur::Must, parsed));
                }
            } else {
                let mut parser =
                    QueryParser::for_index(index, vec![self.fields.title, self.fields.author]);
                parser.set_field_boost(self.fields.title, 3.0);
                parser.set_field_boost(self.fields.author, 2.0);
                let (parsed, _errs) = parser.parse_query_lenient(trimmed);
                clauses.push((Occur::Must, parsed));
            }
        }

        if let Some(ref isbn) = q.isbn13 {
            let digits: String = isbn.chars().filter(char::is_ascii_digit).collect();
            let cleaned = if digits.len() == 13 {
                digits
            } else {
                isbn.trim().to_owned()
            };
            if !cleaned.is_empty() {
                let term = Term::from_field_text(self.fields.isbn13, &cleaned);
                clauses.push((
                    Occur::Must,
                    Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                ));
            }
        }
        if let Some(ref doi) = q.doi {
            let cleaned = doi.trim().to_ascii_lowercase();
            if !cleaned.is_empty() {
                let term = Term::from_field_text(self.fields.doi, &cleaned);
                clauses.push((
                    Occur::Must,
                    Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                ));
            }
        }
        if include_format {
            if let Some(ref fmt) = q.format {
                let cleaned = fmt.trim().to_ascii_lowercase();
                if !cleaned.is_empty() {
                    let term = Term::from_field_text(self.fields.format, &cleaned);
                    clauses.push((
                        Occur::Must,
                        Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                    ));
                }
            }
        }
        if include_language {
            if let Some(ref lang) = q.language {
                let variants = language_code_variants(lang);
                if variants.len() == 1 {
                    let term = Term::from_field_text(self.fields.language, &variants[0]);
                    clauses.push((
                        Occur::Must,
                        Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                    ));
                } else if variants.len() > 1 {
                    let sub: Vec<(Occur, Box<dyn Query>)> = variants
                        .into_iter()
                        .map(|v| {
                            let term = Term::from_field_text(self.fields.language, &v);
                            (
                                Occur::Should,
                                Box::new(TermQuery::new(term, IndexRecordOption::Basic))
                                    as Box<dyn Query>,
                            )
                        })
                        .collect();
                    clauses.push((Occur::Must, Box::new(BooleanQuery::new(sub))));
                }
            }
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
        if q.min_filesize.is_some() || q.max_filesize.is_some() {
            let lower = q
                .min_filesize
                .map(|sz| std::ops::Bound::Included(Term::from_field_u64(self.fields.filesize, sz)))
                .unwrap_or(std::ops::Bound::Unbounded);
            let upper = q
                .max_filesize
                .map(|sz| std::ops::Bound::Included(Term::from_field_u64(self.fields.filesize, sz)))
                .unwrap_or(std::ops::Bound::Unbounded);
            clauses.push((Occur::Must, Box::new(RangeQuery::new(lower, upper))));
        }

        if clauses.is_empty() {
            Ok(Box::new(AllQuery))
        } else {
            Ok(Box::new(BooleanQuery::new(clauses)))
        }
    }

    /// Builds a bounded edit-distance-1 fuzzy + prefix fallback query for misspelled words
    /// and international author transliterations (e.g. `Dostoyevsky` ↔ `Dostoevsky`,
    /// `Feyman` ↔ `Feynman`, `Qantum` ↔ `Quantum`).
    fn build_fuzzy_text_query(&self, raw: &str) -> Option<Box<dyn Query>> {
        let tokens = tokenize_multilingual(raw);
        let mut term_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let mut seen = HashSet::new();

        for tok in tokens {
            if !seen.insert(tok.clone()) {
                continue;
            }
            let char_len = tok.chars().count();
            let dist: u8 = if contains_cjk(&tok) || char_len < 4 {
                0
            } else {
                1
            };

            let title_term = Term::from_field_text(self.fields.title, &tok);
            let author_term = Term::from_field_text(self.fields.author, &tok);

            if dist > 0 {
                let title_q: Box<dyn Query> = Box::new(BoostQuery::new(
                    Box::new(FuzzyTermQuery::new(title_term, dist, true)),
                    3.0,
                ));
                let author_q: Box<dyn Query> = Box::new(BoostQuery::new(
                    Box::new(FuzzyTermQuery::new(author_term, dist, true)),
                    2.0,
                ));
                term_clauses.push((Occur::Should, title_q));
                term_clauses.push((Occur::Should, author_q));
            } else {
                let title_q: Box<dyn Query> = Box::new(BoostQuery::new(
                    Box::new(TermQuery::new(title_term, IndexRecordOption::Basic)),
                    3.0,
                ));
                let author_q: Box<dyn Query> = Box::new(BoostQuery::new(
                    Box::new(TermQuery::new(author_term, IndexRecordOption::Basic)),
                    2.0,
                ));
                term_clauses.push((Occur::Should, title_q));
                term_clauses.push((Occur::Should, author_q));
            }

            if seen.len() >= 6 {
                break;
            }
        }

        if term_clauses.is_empty() {
            None
        } else {
            Some(Box::new(BooleanQuery::new(term_clauses)))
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

fn collect_shard_top_docs_and_facets(
    searcher: &tantivy::Searcher,
    query: &dyn Query,
    sort_by: SearchSort,
    limit: usize,
    facets_collector: FastFacetCollector,
) -> Result<(Vec<(Score, DocAddress)>, ShardFacetTotals), SearchError> {
    match sort_by {
        SearchSort::Relevance => {
            let (top_docs, facets) = searcher.search(
                query,
                &(TopDocs::with_limit(limit).order_by_score(), facets_collector),
            )?;
            Ok((top_docs, facets))
        }
        SearchSort::YearDesc => {
            let collector = TopDocs::with_limit(limit).tweak_score(
                move |segment_reader: &SegmentReader| {
                    let col = segment_reader.fast_fields().i64("year").ok();
                    move |doc: DocId, score: Score| -> (u8, i64, Score) {
                        match col.as_ref().and_then(|c| c.first(doc)) {
                            Some(y) => (1u8, y, score),
                            None => (0u8, i64::MIN, score),
                        }
                    }
                },
            );
            let (rows, facets) = searcher.search(query, &(collector, facets_collector))?;
            let top_docs = rows
                .into_iter()
                .map(|((_, _, score), addr)| (score, addr))
                .collect();
            Ok((top_docs, facets))
        }
        SearchSort::YearAsc => {
            let collector = TopDocs::with_limit(limit).tweak_score(
                move |segment_reader: &SegmentReader| {
                    let col = segment_reader.fast_fields().i64("year").ok();
                    move |doc: DocId, score: Score| -> (u8, Reverse<i64>, Score) {
                        match col.as_ref().and_then(|c| c.first(doc)) {
                            Some(y) => (1u8, Reverse(y), score),
                            None => (0u8, Reverse(i64::MAX), score),
                        }
                    }
                },
            );
            let (rows, facets) = searcher.search(query, &(collector, facets_collector))?;
            let top_docs = rows
                .into_iter()
                .map(|((_, _, score), addr)| (score, addr))
                .collect();
            Ok((top_docs, facets))
        }
        SearchSort::SizeAsc => {
            let collector = TopDocs::with_limit(limit).tweak_score(
                move |segment_reader: &SegmentReader| {
                    let col = segment_reader.fast_fields().u64("filesize").ok();
                    move |doc: DocId, score: Score| -> (u8, Reverse<u64>, Score) {
                        match col.as_ref().and_then(|c| c.first(doc)) {
                            Some(sz) if sz > 0 => (1u8, Reverse(sz), score),
                            _ => (0u8, Reverse(u64::MAX), score),
                        }
                    }
                },
            );
            let (rows, facets) = searcher.search(query, &(collector, facets_collector))?;
            let top_docs = rows
                .into_iter()
                .map(|((_, _, score), addr)| (score, addr))
                .collect();
            Ok((top_docs, facets))
        }
        SearchSort::SizeDesc => {
            let collector = TopDocs::with_limit(limit).tweak_score(
                move |segment_reader: &SegmentReader| {
                    let col = segment_reader.fast_fields().u64("filesize").ok();
                    move |doc: DocId, score: Score| -> (u8, u64, Score) {
                        match col.as_ref().and_then(|c| c.first(doc)) {
                            Some(sz) if sz > 0 => (1u8, sz, score),
                            _ => (0u8, 0u64, score),
                        }
                    }
                },
            );
            let (rows, facets) = searcher.search(query, &(collector, facets_collector))?;
            let top_docs = rows
                .into_iter()
                .map(|((_, _, score), addr)| (score, addr))
                .collect();
            Ok((top_docs, facets))
        }
        SearchSort::DemandDesc => {
            let collector = TopDocs::with_limit(limit).tweak_score(
                move |segment_reader: &SegmentReader| {
                    let col = segment_reader.fast_fields().f64("demand_score").ok();
                    move |doc: DocId, score: Score| -> (f64, Score) {
                        let d = col.as_ref().and_then(|c| c.first(doc)).unwrap_or(0.0);
                        let safe = if d.is_finite() { d } else { 0.0 };
                        (safe, score)
                    }
                },
            );
            let (rows, facets) = searcher.search(query, &(collector, facets_collector))?;
            let top_docs = rows
                .into_iter()
                .map(|((_, score), addr)| (score, addr))
                .collect();
            Ok((top_docs, facets))
        }
    }
}

