use super::sources::{derive_manifest_and_mirror_base, ensure_verified_index_manifest};
use super::*;

impl ReaderEngine {
    /// Executes a faceted search across all subscribed curators' Tantivy shards AND enabled
    /// external OPDS 1.2/2.0 catalogs, merging matching works across sources into unified
    /// multi-source work cards, or falling back to the configured offline SQLite FTS5 DB.
    pub fn search(&self, req: ReaderSearchRequest) -> Result<FederatedSearchResponse, ReaderCoreError> {
        let query = SearchQuery {
            text: req.text,
            format: req.format,
            language: req.language,
            isbn13: req.isbn13,
            doi: req.doi,
            is_stem: req.is_stem,
            year_min: req.year_min,
            year_max: req.year_max,
            min_filesize: req.min_filesize,
            max_filesize: req.max_filesize,
            sort_by: req.sort_by,
            p2p_only: req.p2p_only,
            limit: req.limit.clamp(1, 200),
            offset: req.offset.min(2_000),
        };

        let subs = lock_unpoisoned(&self.subscriptions).subscriptions.clone();
        let mut fed = FederatedCatalogSearcher::new();

        for sub in &subs {
            if !sub.enabled {
                continue;
            }
            if let Some(ref only_alias) = req.curator_alias {
                if !only_alias.is_empty() && sub.alias != *only_alias {
                    continue;
                }
            }

            if let Some(ref shard_dir) = sub.local_shard_dir {
                if shard_dir.join("index_manifest.json").is_file() {
                    match self.open_cached_local_searcher(sub, shard_dir) {
                        Ok(searcher) => {
                            fed.add_shared_curator(&sub.alias, sub.trust_priority, searcher);
                            continue;
                        }
                        Err(err) => {
                            warn!(curator = %sub.alias, %err, "failed opening local curator shard");
                        }
                    }
                }
            }

            if !sub.mirror_urls.is_empty()
                || sub.latest_manifest.is_some()
                || !sub.nostr_relays.is_empty()
            {
                match self.open_or_sync_remote_searcher(sub) {
                    Ok(searcher) => {
                        fed.add_shared_curator(&sub.alias, sub.trust_priority, searcher);
                    }
                    Err(err) => {
                        warn!(
                            curator = %sub.alias,
                            %err,
                            "skipping unreachable remote curator during search"
                        );
                    }
                }
            }
        }

        // Collect enabled external OPDS 1.2 / 2.0 catalogs matching the optional source filter
        // (skipped when `p2p_only` is active, since OPDS feeds carry HTTP links rather than P2P swarms)
        let enabled_opds: Vec<_> = if query.p2p_only == Some(true) {
            Vec::new()
        } else {
            lock_unpoisoned(&self.opds_catalogs)
                .catalogs
                .iter()
                .filter(|c| c.enabled)
                .filter(|c| match req.curator_alias.as_deref() {
                    Some(only) if !only.is_empty() => c.alias == only || c.id == only,
                    _ => true,
                })
                .cloned()
                .collect()
        };

        // Collect enabled Nostr relays with NIP-35 search active matching the optional source filter
        let enabled_nostr: Vec<_> = lock_unpoisoned(&self.nostr_relays)
            .relays
            .iter()
            .filter(|r| r.enabled && r.nip35_enabled)
            .filter(|r| match req.curator_alias.as_deref() {
                Some(only) if !only.is_empty() => r.alias == only || r.id == only,
                _ => true,
            })
            .cloned()
            .collect();

        let has_active_query = !query.text.trim().is_empty()
            || query.isbn13.as_deref().is_some_and(|s| !s.trim().is_empty())
            || query.doi.as_deref().is_some_and(|s| !s.trim().is_empty());

        let mut combined_hits: Vec<FederatedSearchHit> = Vec::new();
        let mut total_candidates = 0usize;
        let mut curator_has_more = false;
        let mut sources_queried = 0usize;
        let mut telemetry = TelemetrySnapshot::default();
        let mut combined_lang_facets: HashMap<String, u64> = HashMap::new();
        let mut combined_fmt_facets: HashMap<String, u64> = HashMap::new();

        if fed.curator_count() > 0 {
            let mut curator_query = query.clone();
            curator_query.offset = 0;
            curator_query.limit = (query.limit + query.offset + 1).saturating_mul(2).min(500);
            let resp = fed.search(&curator_query)?;
            sources_queried += resp.curators_queried;
            total_candidates += resp.total_candidates_matched;
            curator_has_more = resp.has_more;
            telemetry = resp.telemetry;
            for bucket in resp.language_facets {
                *combined_lang_facets.entry(bucket.value).or_insert(0) += bucket.count;
            }
            for bucket in resp.format_facets {
                *combined_fmt_facets.entry(bucket.value).or_insert(0) += bucket.count;
            }
            combined_hits.extend(resp.hits);
        }

        // Query external OPDS catalogs AND Nostr NIP-35 relays in parallel
        // (honoring SOCKS5h; skipped fail-closed under I2P SAM)
        let should_query_remote =
            (!enabled_opds.is_empty() || !enabled_nostr.is_empty())
                && (has_active_query || fed.curator_count() == 0);
        if should_query_remote {
            if let Ok(socks5_proxy) = self.resolve_http_proxy_policy() {
                type RemoteSourceHits =
                    Vec<(String, Result<Vec<FederatedSearchHit>, ReaderCoreError>)>;
                let (opds_results, nostr_results): (RemoteSourceHits, RemoteSourceHits) =
                    std::thread::scope(|scope| {
                    let opds_handles: Vec<_> = enabled_opds
                        .iter()
                        .map(|cat| {
                            let q = query.clone();
                            let proxy = socks5_proxy.clone();
                            scope.spawn(move || {
                                let res = search_opds_catalog(
                                    cat,
                                    &q,
                                    proxy.as_deref(),
                                    Duration::from_secs(6),
                                );
                                (cat.id.clone(), res)
                            })
                        })
                        .collect();

                    let nostr_handles: Vec<_> = enabled_nostr
                        .iter()
                        .map(|relay| {
                            let q = query.clone();
                            let proxy = socks5_proxy.clone();
                            scope.spawn(move || {
                                let res = search_nostr_nip35_relay(
                                    relay,
                                    &q,
                                    proxy.as_deref(),
                                    Duration::from_secs(6),
                                );
                                (relay.id.clone(), res)
                            })
                        })
                        .collect();

                    let opds_out = opds_handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect();
                    let nostr_out = nostr_handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect();
                    (opds_out, nostr_out)
                });

                if !opds_results.is_empty() {
                    let mut store = lock_unpoisoned(&self.opds_catalogs);
                    let mut store_dirty = false;
                    for (cat_id, res) in opds_results {
                        sources_queried += 1;
                        match res {
                            Ok(hits) => {
                                total_candidates += hits.len();
                                for h in &hits {
                                    if let Some(norm) = h
                                        .doc
                                        .language
                                        .as_deref()
                                        .and_then(normalize_language_code)
                                    {
                                        *combined_lang_facets.entry(norm).or_insert(0) += 1;
                                    }
                                    let fmt = h.doc.format.trim().to_ascii_lowercase();
                                    if !fmt.is_empty() {
                                        *combined_fmt_facets.entry(fmt).or_insert(0) += 1;
                                    }
                                }
                                combined_hits.extend(hits);
                                if let Some(c) = store.find_mut(&cat_id) {
                                    if c.last_error.is_some() {
                                        c.last_error = None;
                                        store_dirty = true;
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(opds_id = %cat_id, %err, "OPDS catalog query failed; continuing");
                                if let Some(c) = store.find_mut(&cat_id) {
                                    c.last_error = Some(err.to_string());
                                    store_dirty = true;
                                }
                            }
                        }
                    }
                    if store_dirty {
                        let _ = store.save_atomic(&self.opds_path);
                    }
                }

                if !nostr_results.is_empty() {
                    let mut store = lock_unpoisoned(&self.nostr_relays);
                    let mut store_dirty = false;
                    let checked_at = now_unix_secs();
                    for (relay_id, res) in nostr_results {
                        sources_queried += 1;
                        match res {
                            Ok(hits) => {
                                total_candidates += hits.len();
                                for h in &hits {
                                    if let Some(norm) = h
                                        .doc
                                        .language
                                        .as_deref()
                                        .and_then(normalize_language_code)
                                    {
                                        *combined_lang_facets.entry(norm).or_insert(0) += 1;
                                    }
                                    let fmt = h.doc.format.trim().to_ascii_lowercase();
                                    if !fmt.is_empty() {
                                        *combined_fmt_facets.entry(fmt).or_insert(0) += 1;
                                    }
                                }
                                combined_hits.extend(hits);
                                if let Some(r) = store.find_mut(&relay_id) {
                                    r.last_checked_at = Some(checked_at);
                                    if r.last_error.is_some() {
                                        r.last_error = None;
                                        store_dirty = true;
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(relay_id = %relay_id, %err, "Nostr NIP-35 relay query failed; continuing");
                                if let Some(r) = store.find_mut(&relay_id) {
                                    r.last_checked_at = Some(checked_at);
                                    r.last_error = Some(err.to_string());
                                    store_dirty = true;
                                }
                            }
                        }
                    }
                    if store_dirty {
                        let _ = store.save_atomic(&self.nostr_relays_path);
                    }
                }
            }
        }

        if sources_queried > 0 {
            let (merged, total_unique) = merge_multi_source_hits_sorted(
                combined_hits,
                query.sort_by,
                query.limit,
                query.offset,
            );
            let effective_total = if curator_has_more {
                total_candidates.max(total_unique)
            } else {
                total_unique
            };
            let has_more = total_unique > query.offset + query.limit
                || (curator_has_more && effective_total > query.offset + query.limit);
            return Ok(FederatedSearchResponse {
                hits: merged,
                curators_queried: sources_queried,
                total_candidates_matched: effective_total,
                has_more,
                telemetry,
                language_facets: sort_facet_buckets(combined_lang_facets, 64),
                format_facets: sort_facet_buckets(combined_fmt_facets, 32),
            });
        }

        // Air-gapped offline SQLite FTS5 fallback if configured
        let offline_path = lock_unpoisoned(&self.settings).offline_sqlite_path.clone();
        if let Some(sqlite_path) = offline_path {
            if sqlite_path.is_file() {
                let sqlite = OfflineSqliteSearcher::open(&sqlite_path)?;
                let resp = sqlite.search(&query)?;
                let language_facets = resp.language_facets;
                let format_facets = resp.format_facets;
                let total_matched = resp.total_candidates_matched;
                let has_more = resp.has_more;
                let converted: Vec<FederatedSearchHit> = resp
                    .hits
                    .into_iter()
                    .map(|h| {
                        let mirror =
                            WorkMirrorSource::from_doc("offline-core-catalog", "offline", &h.doc);
                        FederatedSearchHit {
                            score: h.score,
                            primary_curator: "offline-core-catalog".to_owned(),
                            primary_shard_id: h.shard_id,
                            primary_trust_priority: 50,
                            curators_vouching: vec!["offline-core-catalog".to_owned()],
                            doc: h.doc,
                            sources: vec![mirror],
                        }
                    })
                    .collect();
                return Ok(FederatedSearchResponse {
                    hits: converted,
                    curators_queried: 1,
                    total_candidates_matched: total_matched,
                    has_more,
                    telemetry: TelemetrySnapshot::default(),
                    language_facets,
                    format_facets,
                });
            }
        }

        Ok(FederatedSearchResponse {
            hits: Vec::new(),
            curators_queried: 0,
            total_candidates_matched: 0,
            has_more: false,
            telemetry: TelemetrySnapshot::default(),
            language_facets: Vec::new(),
            format_facets: Vec::new(),
        })
    }

    fn open_cached_local_searcher(
        &self,
        sub: &CuratorSubscription,
        shard_dir: &Path,
    ) -> Result<Arc<MultiShardSearcher>, ReaderCoreError> {
        let curator_id = sub.curator_id()?;
        let manifest_path = shard_dir.join("index_manifest.json");
        let mtime = fs::metadata(&manifest_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let cache_key = format!("local:{}:{mtime}", shard_dir.display());

        if let Some(hit) = lock_unpoisoned(&self.shard_cache).get(&curator_id) {
            if hit.cache_key == cache_key {
                return Ok(Arc::clone(&hit.searcher));
            }
        }

        let sm = ShardIndexManifest::from_file(&manifest_path)?;
        let fetcher = Arc::new(LocalChunkFetcher::new(shard_dir));
        let vfs = ChunkedVfsDirectory::new(sm, fetcher, 128, None);
        let searcher = Arc::new(MultiShardSearcher::open(vfs, vec![])?);
        lock_unpoisoned(&self.shard_cache).insert(
            curator_id,
            CachedCuratorSearcher {
                cache_key,
                searcher: Arc::clone(&searcher),
            },
        );
        Ok(searcher)
    }

    fn open_or_sync_remote_searcher(
        &self,
        sub: &CuratorSubscription,
    ) -> Result<Arc<MultiShardSearcher>, ReaderCoreError> {
        let curator_id = sub.curator_id()?;
        let cache_dir = self.remote_shard_cache_dir(&curator_id);
        let manifest_path = cache_dir.join("index_manifest.json");

        // Auto-sync on first query if we have no verified root manifest or index_manifest yet
        let effective_sub = if sub.latest_manifest.is_none() || !manifest_path.is_file() {
            self.sync_curator(&sub.alias)?;
            lock_unpoisoned(&self.subscriptions)
                .find(&sub.alias)
                .cloned()
                .ok_or_else(|| {
                    ReaderCoreError::InvalidRequest(format!(
                        "curator '{}' disappeared during sync",
                        sub.alias
                    ))
                })?
        } else {
            sub.clone()
        };

        let Some(ref signed) = effective_sub.latest_manifest else {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "curator '{}' has no verified root manifest yet",
                effective_sub.alias
            )));
        };

        let delta_sig: String = signed
            .payload
            .delta_segments
            .iter()
            .map(|d| d.manifest_sha256.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let cache_key = format!(
            "remote:{}:{delta_sig}",
            signed.payload.base_manifest_sha256
        );

        if let Some(hit) = lock_unpoisoned(&self.shard_cache).get(&curator_id) {
            if hit.cache_key == cache_key {
                return Ok(Arc::clone(&hit.searcher));
            }
        }

        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let mut mirror_bases: Vec<String> = Vec::new();
        for raw in &effective_sub.mirror_urls {
            let (_, base) = derive_manifest_and_mirror_base(raw);
            if !mirror_bases.iter().any(|u| u == &base) {
                mirror_bases.push(base);
            }
        }
        for relay in &signed.payload.bootstrap_relays {
            let trimmed = relay.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let (_, base) = derive_manifest_and_mirror_base(trimmed);
                if !mirror_bases.iter().any(|u| u == &base) {
                    mirror_bases.push(base);
                }
            }
        }

        if mirror_bases.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "curator '{}' has no HTTP/HTTPS/Tor chunk mirror URLs configured",
                effective_sub.alias
            )));
        }

        // Verify cached index_manifest.json matches the cryptographically signed root manifest
        ensure_verified_index_manifest(
            &manifest_path,
            &signed.payload.base_manifest_sha256,
            &mirror_bases,
            "index_manifest.json",
            socks5_proxy.as_deref(),
        )?;

        let base_manifest = ShardIndexManifest::from_file(&manifest_path)?;
        let base_fetcher = Arc::new(
            HttpChunkFetcher::with_mirrors(
                mirror_bases.clone(),
                socks5_proxy.as_deref(),
                Duration::from_secs(20),
            )
            .map_err(|e| ReaderCoreError::InvalidRequest(e.to_string()))?,
        );
        let base_vfs =
            ChunkedVfsDirectory::new(base_manifest, base_fetcher, 256, Some(cache_dir.clone()));

        let mut delta_dirs = Vec::new();
        for delta in &signed.payload.delta_segments {
            let delta_cache_dir = cache_dir.join("deltas").join(&delta.shard_id);
            let delta_manifest_path = delta_cache_dir.join("index_manifest.json");
            if delta_manifest_path.is_file() {
                if let Ok(dm) = ShardIndexManifest::from_file(&delta_manifest_path) {
                    let delta_bases: Vec<String> = mirror_bases
                        .iter()
                        .map(|b| format!("{b}/deltas/{}", delta.shard_id))
                        .collect();
                    if let Ok(df) = HttpChunkFetcher::with_mirrors(
                        delta_bases,
                        socks5_proxy.as_deref(),
                        Duration::from_secs(20),
                    ) {
                        delta_dirs.push(ChunkedVfsDirectory::new(
                            dm,
                            Arc::new(df),
                            64,
                            Some(delta_cache_dir),
                        ));
                    }
                }
            }
        }

        let searcher = Arc::new(MultiShardSearcher::open(base_vfs, delta_dirs)?);
        lock_unpoisoned(&self.shard_cache).insert(
            curator_id,
            CachedCuratorSearcher {
                cache_key,
                searcher: Arc::clone(&searcher),
            },
        );
        Ok(searcher)
    }

}
