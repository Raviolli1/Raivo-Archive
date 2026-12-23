//! Federated multi-curator subscriptions, cryptographic key-rotation handoff,
//! and merged local search deduplicated by `file_sha256` across multiple Phase 3
//! [`MultiShardSearcher`] instances.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tantivy_p2p_vfs::{
    compare_catalog_docs, searcher::sort_facet_buckets, CatalogDocument, FacetBucket,
    MultiShardSearcher, SearchQuery, SearchSort, TelemetrySnapshot,
};

use crate::bep44::BEP44_DEFAULT_SALT;
use crate::error::ManifestError;
use crate::model::{
    GovernancePolicy, KeyRotationNotice, SignedRootManifest, VerifiedManifestReport,
};

/// Client-side subscription to an independent curator or multi-curator quorum.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratorSubscription {
    pub alias: String,
    pub governance: GovernancePolicy,
    /// Higher trust priority wins metadata tie-breaks (e.g. a Metadata Errata curator
    /// with priority 100 overrides a raw mirror's typos for the same `file_sha256`).
    pub trust_priority: u32,
    pub enabled: bool,
    #[serde(default = "default_dht_salt")]
    pub dht_salt: String,
    #[serde(default)]
    pub nostr_relays: Vec<String>,
    #[serde(default)]
    pub mirror_urls: Vec<String>,
    #[serde(default)]
    pub last_seen_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_manifest: Option<SignedRootManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_key_rotation: Option<KeyRotationNotice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_shard_dir: Option<PathBuf>,
}

fn default_dht_salt() -> String {
    BEP44_DEFAULT_SALT.to_owned()
}

impl CuratorSubscription {
    pub fn new(
        alias: impl Into<String>,
        governance: GovernancePolicy,
        trust_priority: u32,
    ) -> Result<Self, ManifestError> {
        governance.validate()?;
        let alias = alias.into();
        if alias.trim().is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field: "alias",
                reason: "subscription alias cannot be empty".into(),
            });
        }
        Ok(Self {
            alias,
            governance,
            trust_priority,
            enabled: true,
            dht_salt: BEP44_DEFAULT_SALT.to_owned(),
            nostr_relays: Vec::new(),
            mirror_urls: Vec::new(),
            last_seen_sequence: 0,
            latest_manifest: None,
            pending_key_rotation: None,
            local_shard_dir: None,
        })
    }

    pub fn curator_id(&self) -> Result<String, ManifestError> {
        self.governance.canonical_id()
    }

    /// Returns the active committed key rotation notice (if any), falling back to the
    /// `latest_manifest` payload for backward compatibility with pre-existing `subscriptions.json`.
    pub fn active_key_rotation(&self) -> Option<&KeyRotationNotice> {
        self.pending_key_rotation.as_ref().or_else(|| {
            self.latest_manifest
                .as_ref()
                .and_then(|m| m.payload.key_rotation.as_ref())
        })
    }
}

/// Persisted client subscription registry (`subscriptions.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratorSubscriptionStore {
    pub schema_version: u32,
    pub subscriptions: Vec<CuratorSubscription>,
}

impl Default for CuratorSubscriptionStore {
    fn default() -> Self {
        Self {
            schema_version: 1,
            subscriptions: Vec::new(),
        }
    }
}

impl CuratorSubscriptionStore {
    pub fn load_or_default(path: &Path) -> Result<Self, ManifestError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read(path)?;
        let mut store: Self = serde_json::from_slice(&raw)?;
        if store.schema_version == 0 {
            store.schema_version = 1;
        }
        Ok(store)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ManifestError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Inserts or updates a subscription strictly keyed by canonical curator ID.
    ///
    /// - Rejects alias collisions against any existing subscription pinned to a different key/quorum
    ///   ([`ManifestError::AliasCollision`]).
    /// - On matching canonical ID, updates mutable configuration while preserving
    ///   `last_seen_sequence` monotonically, `latest_manifest` (when omitted), and any committed
    ///   `pending_key_rotation`.
    pub fn upsert(&mut self, sub: CuratorSubscription) -> Result<(), ManifestError> {
        sub.governance.validate()?;
        if sub.alias.trim().is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field: "alias",
                reason: "subscription alias cannot be empty".into(),
            });
        }
        let new_id = sub.curator_id()?;
        let alias_norm = sub.alias.trim();

        if let Some(conflict) = self.subscriptions.iter().find(|s| {
            s.alias.trim().eq_ignore_ascii_case(alias_norm)
                && s.governance
                    .canonical_id()
                    .ok()
                    .as_deref()
                    != Some(new_id.as_str())
        }) {
            let existing_curator_id = conflict
                .governance
                .canonical_id()
                .unwrap_or_else(|_| conflict.alias.clone());
            return Err(ManifestError::AliasCollision {
                alias: sub.alias,
                existing_curator_id,
                incoming_curator_id: new_id,
            });
        }

        if let Some(existing) = self.subscriptions.iter_mut().find(|s| {
            s.governance
                .canonical_id()
                .map(|id| id == new_id)
                .unwrap_or(false)
        }) {
            existing.alias = sub.alias;
            existing.trust_priority = sub.trust_priority;
            existing.enabled = sub.enabled;
            if !sub.dht_salt.trim().is_empty() {
                existing.dht_salt = sub.dht_salt;
            }
            existing.nostr_relays = sub.nostr_relays;
            existing.mirror_urls = sub.mirror_urls;
            if sub.local_shard_dir.is_some() {
                existing.local_shard_dir = sub.local_shard_dir;
            }
            existing.last_seen_sequence = existing.last_seen_sequence.max(sub.last_seen_sequence);
            if existing.latest_manifest.is_none() {
                existing.latest_manifest = sub.latest_manifest;
            }
            if existing.pending_key_rotation.is_none() {
                existing.pending_key_rotation = sub.pending_key_rotation;
            }
        } else {
            self.subscriptions.push(sub);
        }
        Ok(())
    }

    pub fn remove(&mut self, alias_or_id: &str) -> bool {
        let before = self.subscriptions.len();
        self.subscriptions.retain(|s| {
            s.alias != alias_or_id
                && s.governance
                    .canonical_id()
                    .map(|id| id != alias_or_id)
                    .unwrap_or(true)
        });
        self.subscriptions.len() < before
    }

    pub fn find(&self, alias_or_id: &str) -> Option<&CuratorSubscription> {
        self.subscriptions.iter().find(|s| {
            s.alias == alias_or_id
                || s.governance
                    .canonical_id()
                    .map(|id| id == alias_or_id)
                    .unwrap_or(false)
        })
    }

    pub fn find_mut(&mut self, alias_or_id: &str) -> Option<&mut CuratorSubscription> {
        self.subscriptions.iter_mut().find(|s| {
            s.alias == alias_or_id
                || s.governance
                    .canonical_id()
                    .map(|id| id == alias_or_id)
                    .unwrap_or(false)
        })
    }

    /// Strictly verifies `manifest` against the subscription's pinned governance policy
    /// (enforcing irrevocable committed `key_rotation` handoffs once `sequence >= effective_sequence`)
    /// and advances `last_seen_sequence` monotonically.
    pub fn apply_verified_manifest(
        &mut self,
        alias_or_id: &str,
        manifest: SignedRootManifest,
    ) -> Result<VerifiedManifestReport, ManifestError> {
        let sub = self.find_mut(alias_or_id).ok_or_else(|| {
            ManifestError::InvalidManifestField {
                field: "subscription",
                reason: format!("unknown curator subscription '{alias_or_id}'"),
            }
        })?;
        let min_seq = (sub.last_seen_sequence > 0).then_some(sub.last_seen_sequence);
        let active_rotation = sub.active_key_rotation().cloned();

        let (report, rotated) =
            manifest.verify_with_rotation(&sub.governance, active_rotation.as_ref(), min_seq)?;

        if rotated {
            sub.governance = active_rotation
                .expect("rotated implies active_rotation is Some")
                .next_governance;
            sub.pending_key_rotation = manifest.payload.key_rotation.clone();
        } else if active_rotation.is_some() {
            // Preserve the committed rotation so a compromised retiring key cannot cancel it
            // with a pre-cutoff manifest carrying `key_rotation: None`.
            sub.pending_key_rotation = active_rotation;
        } else {
            sub.pending_key_rotation = manifest.payload.key_rotation.clone();
        }
        sub.last_seen_sequence = report.sequence;
        sub.latest_manifest = Some(manifest);
        Ok(report)
    }

    /// Aggregates cryptographically signed `recommended_curators` from all enabled
    /// subscriptions' verified `latest_manifest`s into a deduplicated Web-of-Trust
    /// discovery list, ordered by number of vouching curators descending.
    pub fn recommended_curators(&self) -> Vec<DiscoveredCurator> {
        let subscribed_ids: std::collections::HashSet<String> = self
            .subscriptions
            .iter()
            .filter_map(|s| s.governance.canonical_id().ok())
            .collect();

        let mut merged: HashMap<String, DiscoveredCurator> = HashMap::new();

        for sub in &self.subscriptions {
            if !sub.enabled {
                continue;
            }
            let Some(ref manifest) = sub.latest_manifest else {
                continue;
            };
            let voucher_is_local_only = sub.local_shard_dir.is_some()
                && sub.mirror_urls.is_empty()
                && sub.nostr_relays.is_empty();
            for rec in &manifest.payload.recommended_curators {
                let Ok(cid) = rec.governance.canonical_id() else {
                    continue;
                };
                let trusted_local_dir = if voucher_is_local_only {
                    rec.local_shard_dir.clone()
                } else {
                    None
                };
                if let Some(entry) = merged.get_mut(&cid) {
                    if !entry.recommended_by.iter().any(|r| r == &sub.alias) {
                        entry.recommended_by.push(sub.alias.clone());
                    }
                    if entry.description.is_none() && rec.description.is_some() {
                        entry.description = rec.description.clone();
                    }
                    if entry.local_shard_dir.is_none() && trusted_local_dir.is_some() {
                        entry.local_shard_dir = trusted_local_dir;
                    }
                    for r in &rec.nostr_relays {
                        if !entry.nostr_relays.iter().any(|x| x == r) {
                            entry.nostr_relays.push(r.clone());
                        }
                    }
                    for m in &rec.mirror_urls {
                        if !entry.mirror_urls.iter().any(|x| x == m) {
                            entry.mirror_urls.push(m.clone());
                        }
                    }
                } else {
                    merged.insert(
                        cid.clone(),
                        DiscoveredCurator {
                            canonical_id: cid.clone(),
                            alias: rec.alias.clone(),
                            governance: rec.governance.clone(),
                            description: rec.description.clone(),
                            suggested_priority: rec.suggested_priority,
                            nostr_relays: rec.nostr_relays.clone(),
                            mirror_urls: rec.mirror_urls.clone(),
                            local_shard_dir: trusted_local_dir,
                            recommended_by: vec![sub.alias.clone()],
                            already_subscribed: subscribed_ids.contains(&cid),
                        },
                    );
                }
            }
        }

        let mut out: Vec<DiscoveredCurator> = merged.into_values().collect();
        for item in &mut out {
            item.recommended_by.sort();
        }
        out.sort_by(|a, b| {
            a.already_subscribed
                .cmp(&b.already_subscribed)
                .then_with(|| b.recommended_by.len().cmp(&a.recommended_by.len()))
                .then_with(|| a.alias.cmp(&b.alias))
        });
        out
    }
}

/// Web-of-Trust curator discovered through one or more subscribed curators' signed manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredCurator {
    pub canonical_id: String,
    pub alias: String,
    pub governance: GovernancePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub suggested_priority: u32,
    #[serde(default)]
    pub nostr_relays: Vec<String>,
    #[serde(default)]
    pub mirror_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_shard_dir: Option<String>,
    /// Aliases of your currently subscribed curators that cryptographically vouch for this curator.
    pub recommended_by: Vec<String>,
    pub already_subscribed: bool,
}

/// One concrete mirror/acquisition source available for a merged work (signed curator,
/// external OPDS library, Nostr NIP-35 torrent feed, or offline catalog), enabling 1-click
/// multi-source fallback downloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkMirrorSource {
    pub source_label: String,
    /// `"curator"` | `"opds"` | `"nostr"` | `"offline"`
    pub source_kind: String,
    pub format: String,
    #[serde(default)]
    pub filesize: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2_infohash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v1_infohash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oa_pdf_url: Option<String>,
    /// Optional 1-hop OPDS entry URL (e.g. Gutenberg `/ebooks/84.opds`) resolved on download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opds_entry_url: Option<String>,
    /// Optional subscribed OPDS catalog ID used to attach configured Basic Auth on download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opds_catalog_id: Option<String>,
    /// Optional BitTorrent tracker URLs (e.g. from NIP-35 `["tracker", ...]` tags) appended to magnets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trackers: Vec<String>,
    /// Optional NIP-01 event ID when discovered via a Nostr NIP-35 (`kind: 2003`) relay event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nostr_event_id: Option<String>,
}

impl WorkMirrorSource {
    /// Builds a [`WorkMirrorSource`] from a [`CatalogDocument`] returned by a curator, OPDS, Nostr, or offline source.
    pub fn from_doc(source_label: impl Into<String>, source_kind: impl Into<String>, doc: &CatalogDocument) -> Self {
        Self {
            source_label: source_label.into(),
            source_kind: source_kind.into(),
            format: doc.format.clone(),
            filesize: doc.filesize,
            file_sha256: doc.file_sha256.clone(),
            v2_infohash: doc.v2_infohash.clone(),
            v1_infohash: doc.v1_infohash.clone(),
            retrieval_json: doc.retrieval_json.clone(),
            oa_pdf_url: doc.oa_pdf_url.clone(),
            opds_entry_url: None,
            opds_catalog_id: None,
            trackers: Vec::new(),
            nostr_event_id: None,
        }
    }

    /// Priority rank used when sorting available mirrors (lower = faster / more resilient P2P tier).
    pub fn transport_rank(&self) -> u8 {
        if self.v2_infohash.is_some() {
            0
        } else if self.v1_infohash.is_some() {
            1
        } else if self.retrieval_json.is_some() {
            2
        } else if self.oa_pdf_url.is_some() {
            3
        } else if self.opds_entry_url.is_some() {
            4
        } else {
            5
        }
    }
}

/// A search hit merged across one or more independent subscribed curators and external OPDS feeds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederatedSearchHit {
    /// Best relevance score observed across vouching sources.
    pub score: f64,
    /// Alias of the winning curator or OPDS feed supplying the canonical metadata record.
    pub primary_curator: String,
    /// Shard ID within the primary curator's catalog (or `"opds:<id>"`).
    pub primary_shard_id: String,
    /// Trust priority of the primary source.
    pub primary_trust_priority: u32,
    /// All subscribed curator/source aliases vouching for this work.
    pub curators_vouching: Vec<String>,
    /// Winning catalog document (enriched with merged transport hashes/URLs across sources).
    pub doc: CatalogDocument,
    /// All concrete acquisition mirrors available for this work across subscribed curators & OPDS feeds.
    #[serde(default)]
    pub sources: Vec<WorkMirrorSource>,
}

/// Aggregated response from [`FederatedCatalogSearcher::search`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederatedSearchResponse {
    pub hits: Vec<FederatedSearchHit>,
    pub curators_queried: usize,
    pub total_candidates_matched: usize,
    #[serde(default)]
    pub has_more: bool,
    pub telemetry: TelemetrySnapshot,
    #[serde(default)]
    pub language_facets: Vec<FacetBucket>,
    #[serde(default)]
    pub format_facets: Vec<FacetBucket>,
}

struct AttachedCurator {
    alias: String,
    trust_priority: u32,
    searcher: std::sync::Arc<MultiShardSearcher>,
}

/// Executes a single search locally across multiple independent curators' Phase 3
/// [`MultiShardSearcher`] instances and deduplicates hits by `file_sha256`.
#[derive(Default)]
pub struct FederatedCatalogSearcher {
    curators: Vec<AttachedCurator>,
}

impl FederatedCatalogSearcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_curator(
        &mut self,
        alias: impl Into<String>,
        trust_priority: u32,
        searcher: MultiShardSearcher,
    ) {
        self.add_shared_curator(alias, trust_priority, std::sync::Arc::new(searcher));
    }

    pub fn add_shared_curator(
        &mut self,
        alias: impl Into<String>,
        trust_priority: u32,
        searcher: std::sync::Arc<MultiShardSearcher>,
    ) {
        self.curators.push(AttachedCurator {
            alias: alias.into(),
            trust_priority,
            searcher,
        });
    }

    pub fn curator_count(&self) -> usize {
        self.curators.len()
    }

    /// Queries every subscribed curator locally, deduplicates by normalized `file_sha256`
    /// (falling back to `work_cluster_id` when `file_sha256` is absent), preserves all
    /// `curators_vouching` and `sources`, aggregates dynamic language/format facet counts,
    /// honors `query.sort_by`, and lets higher `trust_priority` win metadata errata overrides.
    pub fn search(&self, query: &SearchQuery) -> Result<FederatedSearchResponse, ManifestError> {
        let limit = query.effective_limit();
        let offset = query.effective_offset();
        let mut per_curator_query = query.clone();
        per_curator_query.offset = 0;
        per_curator_query.limit = (limit + offset + 1).saturating_mul(2).clamp(50, 500);

        struct MergedEntry {
            best_score: f64,
            primary_score: f64,
            primary_curator: String,
            primary_shard_id: String,
            primary_trust_priority: u32,
            vouchers: Vec<(u32, String)>,
            sources: Vec<WorkMirrorSource>,
            doc: CatalogDocument,
        }

        let mut merged: HashMap<String, MergedEntry> = HashMap::new();
        let mut total_candidates = 0usize;
        let mut any_curator_has_more = false;
        let mut combined_telemetry = TelemetrySnapshot::default();
        let mut combined_lang_facets: HashMap<String, u64> = HashMap::new();
        let mut combined_fmt_facets: HashMap<String, u64> = HashMap::new();

        for curator in &self.curators {
            let resp = curator.searcher.search(&per_curator_query)?;
            total_candidates += resp.total_candidates_matched;
            if resp.has_more {
                any_curator_has_more = true;
            }
            add_telemetry(&mut combined_telemetry, &resp.telemetry);
            for bucket in resp.language_facets {
                *combined_lang_facets.entry(bucket.value).or_insert(0) += bucket.count;
            }
            for bucket in resp.format_facets {
                *combined_fmt_facets.entry(bucket.value).or_insert(0) += bucket.count;
            }

            for hit in resp.hits {
                let dedup_key = hit
                    .doc
                    .file_sha256
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("sha256:{}", s.to_ascii_lowercase()))
                    .unwrap_or_else(|| format!("work:{}", hit.doc.work_cluster_id));

                let mirror = WorkMirrorSource::from_doc(&curator.alias, "curator", &hit.doc);

                match merged.get_mut(&dedup_key) {
                    Some(entry) => {
                        if !entry.vouchers.iter().any(|(_, a)| a == &curator.alias) {
                            entry
                                .vouchers
                                .push((curator.trust_priority, curator.alias.clone()));
                        }
                        if !entry.sources.iter().any(|s| s == &mirror) {
                            entry.sources.push(mirror);
                        }
                        if tantivy_p2p_vfs::schema::cmp_f64_desc(hit.score, entry.best_score)
                            == std::cmp::Ordering::Less
                        {
                            entry.best_score = hit.score;
                        }
                        // Higher trust priority (e.g. Community Metadata Errata) supplies the
                        // winning metadata fields while preserving identical content hash & enriching transports!
                        let hit_beats_primary =
                            tantivy_p2p_vfs::schema::cmp_f64_desc(hit.score, entry.primary_score)
                                == std::cmp::Ordering::Less;
                        let take_metadata = curator.trust_priority > entry.primary_trust_priority
                            || (curator.trust_priority == entry.primary_trust_priority
                                && hit_beats_primary);
                        if take_metadata {
                            let prev_doc = std::mem::replace(&mut entry.doc, hit.doc);
                            enrich_doc_transports(&mut entry.doc, &prev_doc);
                            entry.primary_score = hit.score;
                            entry.primary_curator = curator.alias.clone();
                            entry.primary_shard_id = hit.shard_id;
                            entry.primary_trust_priority = curator.trust_priority;
                        } else {
                            enrich_doc_transports(&mut entry.doc, &hit.doc);
                        }
                    }
                    None => {
                        merged.insert(
                            dedup_key,
                            MergedEntry {
                                best_score: hit.score,
                                primary_score: hit.score,
                                primary_curator: curator.alias.clone(),
                                primary_shard_id: hit.shard_id,
                                primary_trust_priority: curator.trust_priority,
                                vouchers: vec![(curator.trust_priority, curator.alias.clone())],
                                sources: vec![mirror],
                                doc: hit.doc,
                            },
                        );
                    }
                }
            }
        }

        let mut hits: Vec<FederatedSearchHit> = merged
            .into_values()
            .map(|mut entry| {
                entry
                    .vouchers
                    .sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                entry
                    .sources
                    .sort_by_key(WorkMirrorSource::transport_rank);
                let curators_vouching = entry.vouchers.into_iter().map(|(_, a)| a).collect();
                FederatedSearchHit {
                    score: entry.best_score,
                    primary_curator: entry.primary_curator,
                    primary_shard_id: entry.primary_shard_id,
                    primary_trust_priority: entry.primary_trust_priority,
                    curators_vouching,
                    doc: entry.doc,
                    sources: entry.sources,
                }
            })
            .collect();

        hits.sort_by(|a, b| match query.sort_by {
            SearchSort::Relevance => tantivy_p2p_vfs::schema::cmp_f64_desc(a.score, b.score)
                .then_with(|| b.curators_vouching.len().cmp(&a.curators_vouching.len()))
                .then_with(|| b.primary_trust_priority.cmp(&a.primary_trust_priority))
                .then_with(|| a.doc.work_cluster_id.cmp(&b.doc.work_cluster_id)),
            other => compare_catalog_docs(&a.doc, a.score, &b.doc, b.score, other)
                .then_with(|| b.curators_vouching.len().cmp(&a.curators_vouching.len())),
        });

        let effective_total = if !any_curator_has_more {
            hits.len()
        } else {
            total_candidates.max(hits.len())
        };
        let has_more = hits.len() > offset + limit || (any_curator_has_more && effective_total > offset + limit);
        let paged = hits.into_iter().skip(offset).take(limit).collect();

        Ok(FederatedSearchResponse {
            hits: paged,
            curators_queried: self.curators.len(),
            total_candidates_matched: effective_total,
            has_more,
            telemetry: combined_telemetry,
            language_facets: sort_facet_buckets(combined_lang_facets, 64),
            format_facets: sort_facet_buckets(combined_fmt_facets, 32),
        })
    }
}

fn enrich_doc_transports(dst: &mut CatalogDocument, src: &CatalogDocument) {
    if dst.v2_infohash.is_none() && src.v2_infohash.is_some() {
        dst.v2_infohash = src.v2_infohash.clone();
    }
    if dst.bt2_merkle_root.is_none() && src.bt2_merkle_root.is_some() {
        dst.bt2_merkle_root = src.bt2_merkle_root.clone();
    }
    if dst.v1_infohash.is_none() && src.v1_infohash.is_some() {
        dst.v1_infohash = src.v1_infohash.clone();
    }
    if dst.retrieval_json.is_none() && src.retrieval_json.is_some() {
        dst.retrieval_json = src.retrieval_json.clone();
    }
    if dst.oa_pdf_url.is_none() && src.oa_pdf_url.is_some() {
        dst.oa_pdf_url = src.oa_pdf_url.clone();
    }
    if dst.isbn13.is_none() && src.isbn13.is_some() {
        dst.isbn13 = src.isbn13.clone();
    }
    if dst.doi.is_none() && src.doi.is_some() {
        dst.doi = src.doi.clone();
    }
    if dst.file_sha256.is_none() && src.file_sha256.is_some() {
        dst.file_sha256 = src.file_sha256.clone();
    }
}

fn add_telemetry(dst: &mut TelemetrySnapshot, src: &TelemetrySnapshot) {
    dst.chunks_requested += src.chunks_requested;
    dst.mem_cache_hits += src.mem_cache_hits;
    dst.disk_cache_hits += src.disk_cache_hits;
    dst.remote_fetches += src.remote_fetches;
    dst.remote_bytes_fetched += src.remote_bytes_fetched;
    dst.total_index_bytes += src.total_index_bytes;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
    use tantivy_p2p_vfs::{ChunkedVfsDirectory, LocalChunkFetcher, ShardIndexManifest};
    use tempfile::tempdir;

    use super::*;
    use crate::keygen::CuratorKeypair;
    use crate::model::{KeyRotationNotice, RootManifestPayload, MANIFEST_SCHEMA_VERSION};

    fn sample_doc(
        work_id: &str,
        title: &str,
        author: &str,
        file_sha256: &str,
        demand: f64,
    ) -> CatalogDocument {
        CatalogDocument {
            work_cluster_id: work_id.into(),
            title: title.into(),
            author: Some(author.into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "pdf".into(),
            year: Some(2024),
            is_stem: true,
            filesize: 500_000,
            demand_score: demand,
            file_sha256: Some(file_sha256.into()),
            file_md5: None,
            bt2_merkle_root: Some(file_sha256.into()),
            v1_infohash: None,
            v2_infohash: None,
            collection_name: None,
            oa_pdf_url: None,
            retrieval_json: None,
        }
    }

    fn open_local_shard(dir: &Path) -> MultiShardSearcher {
        let manifest = ShardIndexManifest::from_file(&dir.join("index_manifest.json")).unwrap();
        let fetcher = Arc::new(LocalChunkFetcher::new(dir));
        let vfs = ChunkedVfsDirectory::new(manifest, fetcher, 64, None);
        MultiShardSearcher::open(vfs, vec![]).unwrap()
    }

    #[test]
    fn federated_search_deduplicates_by_file_sha256_and_honors_errata_trust_priority() {
        let tmp = tempdir().unwrap();
        let shared_sha = "a1".repeat(32);
        let sci_only_sha = "b2".repeat(32);
        let gut_only_sha = "c3".repeat(32);

        // Curator 1: Open Science Collective (priority 50) — has minor author typo on shared_sha
        let sci_dir = tmp.path().join("open_science");
        compile_tantivy_shard(
            &[
                sample_doc(
                    "W-SCI-1",
                    "Quantum Statistical Thermodynamics",
                    "E. T. Jaynes (OCR typo)",
                    &shared_sha,
                    120.0,
                ),
                sample_doc(
                    "W-SCI-2",
                    "Thermodynamics of Open Quantum Systems",
                    "H. P. Breuer",
                    &sci_only_sha,
                    80.0,
                ),
            ],
            &sci_dir,
            &ShardCompileOptions {
                shard_id: "open-science-base".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        // Curator 2: Community Metadata Errata (priority 100) — fixes author metadata for same file_sha256!
        let errata_dir = tmp.path().join("metadata_errata");
        compile_tantivy_shard(
            &[
                sample_doc(
                    "W-ERRATA-1",
                    "Quantum Statistical Thermodynamics (Verified Edition)",
                    "Edwin Thompson Jaynes",
                    &shared_sha,
                    120.0,
                ),
                sample_doc(
                    "W-GUT-1",
                    "Classical Thermodynamics Reflections",
                    "Sadi Carnot",
                    &gut_only_sha,
                    60.0,
                ),
            ],
            &errata_dir,
            &ShardCompileOptions {
                shard_id: "errata-base".into(),
                build_torrent: false,
                ..Default::default()
            },
        )
        .unwrap();

        let mut fed = FederatedCatalogSearcher::new();
        fed.add_curator("open-science-collective", 50, open_local_shard(&sci_dir));
        fed.add_curator("community-metadata-errata", 100, open_local_shard(&errata_dir));

        let q = SearchQuery {
            text: "thermodynamics".into(),
            ..Default::default()
        };
        let resp = fed.search(&q).unwrap();

        assert_eq!(resp.curators_queried, 2);
        // 4 raw documents across 2 curators -> 3 unique `file_sha256` results!
        assert_eq!(resp.hits.len(), 3);

        let shared_hit = resp
            .hits
            .iter()
            .find(|h| h.doc.file_sha256.as_deref() == Some(shared_sha.as_str()))
            .expect("shared file_sha256 must appear exactly once");
        assert_eq!(shared_hit.primary_curator, "community-metadata-errata");
        assert_eq!(
            shared_hit.doc.author.as_deref(),
            Some("Edwin Thompson Jaynes")
        );
        assert_eq!(
            shared_hit.curators_vouching,
            vec!["community-metadata-errata", "open-science-collective"]
        );
    }

    #[test]
    fn subscription_store_enforces_anti_rollback_and_signed_key_rotation_handoff() {
        let tmp = tempdir().unwrap();
        let store_path = tmp.path().join("subscriptions.json");

        let old_key = CuratorKeypair::generate().unwrap();
        let new_k1 = CuratorKeypair::generate().unwrap();
        let new_k2 = CuratorKeypair::generate().unwrap();
        let new_quorum = GovernancePolicy::threshold_quorum(
            2,
            vec![new_k1.public_key_bytes(), new_k2.public_key_bytes()],
            None,
        )
        .unwrap();

        let mut store = CuratorSubscriptionStore::load_or_default(&store_path).unwrap();
        store
            .upsert(
                CuratorSubscription::new(
                    "gutenberg-mirror",
                    GovernancePolicy::single_key(&old_key.public_key_bytes()),
                    80,
                )
                .unwrap(),
            )
            .unwrap();

        // Sequence 10 signed by old key announces rotation to 2-of-2 quorum effective at seq 11
        let m10 = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: old_key.ed25519_uri(),
                curator_name: "Gutenberg Mirror".into(),
                sequence: 10,
                timestamp: 1_797_724_810,
                base_index_bt2: format!("btmh:1220{}", "aa".repeat(32)),
                base_manifest_sha256: "bb".repeat(32),
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![],
                key_rotation: Some(KeyRotationNotice {
                    next_governance: new_quorum.clone(),
                    effective_sequence: 11,
                    reason: Some("Upgrade single key to 2-of-2 multi-curator quorum".into()),
                }),
                recommended_curators: vec![],
                codec_artifacts: vec![],
            },
            &old_key,
        )
        .unwrap();
        let rep10 = store
            .apply_verified_manifest("gutenberg-mirror", m10)
            .unwrap();
        assert_eq!(rep10.sequence, 10);

        // Sequence 9 rollback MUST fail!
        let m9 = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: old_key.ed25519_uri(),
                curator_name: "Gutenberg Mirror".into(),
                sequence: 9,
                timestamp: 1_797_724_809,
                base_index_bt2: format!("btmh:1220{}", "aa".repeat(32)),
                base_manifest_sha256: "bb".repeat(32),
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![],
                key_rotation: None,
                recommended_curators: vec![],
                codec_artifacts: vec![],
            },
            &old_key,
        )
        .unwrap();
        assert!(matches!(
            store.apply_verified_manifest("gutenberg-mirror", m9),
            Err(ManifestError::RollbackDetected {
                received: 9,
                min_expected: 10
            })
        ));

        // Sequence 11 signed by the NEW 2-of-2 quorum seamlessly activates the rotated governance!
        let mut m11 = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: new_quorum.canonical_id().unwrap(),
                curator_name: "Gutenberg Mirror".into(),
                sequence: 11,
                timestamp: 1_797_724_811,
                base_index_bt2: format!("btmh:1220{}", "cc".repeat(32)),
                base_manifest_sha256: "dd".repeat(32),
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![],
                key_rotation: None,
                recommended_curators: vec![],
                codec_artifacts: vec![],
            },
            &new_k1,
        )
        .unwrap();
        m11.co_sign(&new_k2).unwrap();

        let rep11 = store
            .apply_verified_manifest("gutenberg-mirror", m11)
            .unwrap();
        assert_eq!(rep11.sequence, 11);
        assert_eq!(rep11.threshold_required, 2);

        store.save_atomic(&store_path).unwrap();
        let reloaded = CuratorSubscriptionStore::load_or_default(&store_path).unwrap();
        let sub = reloaded.find("gutenberg-mirror").unwrap();
        assert_eq!(sub.governance, new_quorum);
        assert_eq!(sub.last_seen_sequence, 11);
    }

    #[test]
    fn web_of_trust_recommendations_aggregate_deduplicate_and_cover_signature() {
        use crate::model::RecommendedCurator;

        let cur_a = CuratorKeypair::generate().unwrap();
        let cur_b = CuratorKeypair::generate().unwrap();
        let peer_x = CuratorKeypair::generate().unwrap();
        let peer_y = CuratorKeypair::generate().unwrap();

        let peer_x_gov = GovernancePolicy::single_key(&peer_x.public_key_bytes());
        let peer_y_gov = GovernancePolicy::single_key(&peer_y.public_key_bytes());

        let mut store = CuratorSubscriptionStore::default();
        store
            .upsert(
                CuratorSubscription::new(
                    "Curator A",
                    GovernancePolicy::single_key(&cur_a.public_key_bytes()),
                    80,
                )
                .unwrap(),
            )
            .unwrap();
        store
            .upsert(
                CuratorSubscription::new(
                    "Curator B",
                    GovernancePolicy::single_key(&cur_b.public_key_bytes()),
                    90,
                )
                .unwrap(),
            )
            .unwrap();

        let m_a = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: cur_a.ed25519_uri(),
                curator_name: "Curator A".into(),
                sequence: 1,
                timestamp: 1_797_724_800,
                base_index_bt2: format!("btmh:1220{}", "11".repeat(32)),
                base_manifest_sha256: "22".repeat(32),
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![],
                key_rotation: None,
                recommended_curators: vec![
                    RecommendedCurator {
                        alias: "Peer X Errata".into(),
                        governance: peer_x_gov.clone(),
                        description: Some("Metadata corrections".into()),
                        suggested_priority: 95,
                        nostr_relays: vec!["wss://relay1.example.invalid".into()],
                        mirror_urls: vec![],
                        local_shard_dir: None,
                    },
                    RecommendedCurator {
                        alias: "Peer Y Archives".into(),
                        governance: peer_y_gov.clone(),
                        description: Some("Historical scans".into()),
                        suggested_priority: 60,
                        nostr_relays: vec![],
                        mirror_urls: vec![],
                        local_shard_dir: None,
                    },
                ],
                codec_artifacts: vec![],
            },
            &cur_a,
        )
        .unwrap();

        // Tampering with recommended_curators after signing MUST break verification!
        let mut tampered = m_a.clone();
        tampered.payload.recommended_curators[0].alias = "Injected Evil Alias".into();
        assert!(store.apply_verified_manifest("Curator A", tampered).is_err());

        store.apply_verified_manifest("Curator A", m_a).unwrap();

        let m_b = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: cur_b.ed25519_uri(),
                curator_name: "Curator B".into(),
                sequence: 1,
                timestamp: 1_797_724_801,
                base_index_bt2: format!("btmh:1220{}", "33".repeat(32)),
                base_manifest_sha256: "44".repeat(32),
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![],
                key_rotation: None,
                recommended_curators: vec![RecommendedCurator {
                    alias: "Peer X Errata".into(),
                    governance: peer_x_gov.clone(),
                    description: None,
                    suggested_priority: 95,
                    nostr_relays: vec!["wss://relay2.example.invalid".into()],
                    mirror_urls: vec!["https://mirror.example.invalid/x.json".into()],
                    local_shard_dir: None,
                }],
                codec_artifacts: vec![],
            },
            &cur_b,
        )
        .unwrap();
        store.apply_verified_manifest("Curator B", m_b).unwrap();

        // Peer X is vouched by BOTH Curator A and Curator B -> ranks #1 with merged relays/mirrors
        let recs = store.recommended_curators();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].alias, "Peer X Errata");
        assert_eq!(recs[0].recommended_by, vec!["Curator A", "Curator B"]);
        assert_eq!(recs[0].nostr_relays.len(), 2);
        assert_eq!(recs[0].mirror_urls.len(), 1);
        assert!(!recs[0].already_subscribed);

        // Once subscribed, Peer X flips to already_subscribed = true
        store
            .upsert(CuratorSubscription::new("Peer X Errata", peer_x_gov, 95).unwrap())
            .unwrap();
        let recs_after = store.recommended_curators();
        let px = recs_after
            .iter()
            .find(|r| r.alias == "Peer X Errata")
            .unwrap();
        assert!(px.already_subscribed);
        // Unsubscribed Peer Y now sorts ahead of already-subscribed Peer X
        assert_eq!(recs_after[0].alias, "Peer Y Archives");
    }

    #[test]
    fn compromised_old_key_cannot_cancel_or_redirect_scheduled_rotation() {
        let tmp = tempdir().unwrap();
        let store_path = tmp.path().join("subscriptions.json");

        let old_k = CuratorKeypair::generate().unwrap();
        let new_k1 = CuratorKeypair::generate().unwrap();
        let new_k2 = CuratorKeypair::generate().unwrap();
        let evil_k = CuratorKeypair::generate().unwrap();
        let old_gov = GovernancePolicy::single_key(&old_k.public_key_bytes());
        let new_quorum = GovernancePolicy::threshold_quorum(
            2,
            vec![new_k1.public_key_bytes(), new_k2.public_key_bytes()],
            None,
        )
        .unwrap();
        let evil_gov = GovernancePolicy::single_key(&evil_k.public_key_bytes());

        let mut store = CuratorSubscriptionStore::default();
        store
            .upsert(CuratorSubscription::new("archive", old_gov.clone(), 80).unwrap())
            .unwrap();

        let make_m = |pubkey: String, seq: u64, rot: Option<KeyRotationNotice>, signers: &[&CuratorKeypair]| {
            let mut m = SignedRootManifest::sign_new(
                RootManifestPayload {
                    schema_version: MANIFEST_SCHEMA_VERSION,
                    curator_pubkey: pubkey,
                    curator_name: "Archive".into(),
                    sequence: seq,
                    timestamp: 1_797_724_800 + seq,
                    base_index_bt2: format!("btmh:1220{}", "aa".repeat(32)),
                    base_manifest_sha256: "bb".repeat(32),
                    delta_segments: vec![],
                    offline_sqlite_bt2: None,
                    bootstrap_relays: vec![],
                    key_rotation: rot,
                    recommended_curators: vec![],
                    codec_artifacts: vec![],
                },
                signers[0],
            )
            .unwrap();
            for s in &signers[1..] {
                m.co_sign(s).unwrap();
            }
            m
        };

        let committed_rot = KeyRotationNotice {
            next_governance: new_quorum.clone(),
            effective_sequence: 15,
            reason: Some("Upgrade to 2-of-2".into()),
        };
        store
            .apply_verified_manifest(
                "archive",
                make_m(old_k.ed25519_uri(), 10, Some(committed_rot.clone()), &[&old_k]),
            )
            .unwrap();

        // Attempting to redirect rotation to evil_k before cutoff MUST fail.
        let evil_rot = KeyRotationNotice {
            next_governance: evil_gov,
            effective_sequence: 12,
            reason: Some("Redirect".into()),
        };
        assert!(matches!(
            store.apply_verified_manifest(
                "archive",
                make_m(old_k.ed25519_uri(), 11, Some(evil_rot), &[&old_k]),
            ),
            Err(ManifestError::InvalidManifestField {
                field: "key_rotation",
                ..
            })
        ));

        // Grace-window update seq=12 with key_rotation: None succeeds, but MUST preserve pending_key_rotation!
        store
            .apply_verified_manifest(
                "archive",
                make_m(old_k.ed25519_uri(), 12, None, &[&old_k]),
            )
            .unwrap();
        assert_eq!(
            store.find("archive").unwrap().pending_key_rotation,
            Some(committed_rot)
        );

        // At cutoff seq=15, compromised old key with key_rotation: None MUST be rejected!
        assert!(store
            .apply_verified_manifest(
                "archive",
                make_m(old_k.ed25519_uri(), 15, None, &[&old_k]),
            )
            .is_err());

        // New quorum manifest at seq=15 activates rotation and clears pending_key_rotation.
        let rep = store
            .apply_verified_manifest(
                "archive",
                make_m(
                    new_quorum.canonical_id().unwrap(),
                    15,
                    None,
                    &[&new_k1, &new_k2],
                ),
            )
            .unwrap();
        assert_eq!(rep.sequence, 15);
        assert_eq!(rep.threshold_required, 2);

        store.save_atomic(&store_path).unwrap();
        let reloaded = CuratorSubscriptionStore::load_or_default(&store_path).unwrap();
        let sub = reloaded.find("archive").unwrap();
        assert_eq!(sub.governance, new_quorum);
        assert!(sub.pending_key_rotation.is_none());
        assert_eq!(sub.last_seen_sequence, 15);
    }

    #[test]
    fn upsert_rejects_alias_collision_and_preserves_rollback_watermark_and_rotation() {
        let key_a = CuratorKeypair::generate().unwrap();
        let key_b = CuratorKeypair::generate().unwrap();
        let key_next = CuratorKeypair::generate().unwrap();
        let gov_a = GovernancePolicy::single_key(&key_a.public_key_bytes());
        let gov_b = GovernancePolicy::single_key(&key_b.public_key_bytes());
        let gov_next = GovernancePolicy::single_key(&key_next.public_key_bytes());

        let mut store = CuratorSubscriptionStore::default();
        store
            .upsert(CuratorSubscription::new("Starter", gov_a.clone(), 75).unwrap())
            .unwrap();

        let rot = KeyRotationNotice {
            next_governance: gov_next,
            effective_sequence: 50,
            reason: None,
        };
        let m42 = SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: key_a.ed25519_uri(),
                curator_name: "Starter".into(),
                sequence: 42,
                timestamp: 1_797_724_842,
                base_index_bt2: format!("btmh:1220{}", "11".repeat(32)),
                base_manifest_sha256: "22".repeat(32),
                delta_segments: vec![],
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![],
                key_rotation: Some(rot.clone()),
                recommended_curators: vec![],
                codec_artifacts: vec![],
            },
            &key_a,
        )
        .unwrap();
        store.apply_verified_manifest("Starter", m42.clone()).unwrap();

        // Attacker trying exact or case/whitespace alias collision with different key MUST fail.
        for colliding_alias in ["Starter", " starter "] {
            let err = store
                .upsert(CuratorSubscription::new(colliding_alias, gov_b.clone(), 99).unwrap())
                .unwrap_err();
            assert!(
                matches!(err, ManifestError::AliasCollision { .. }),
                "expected AliasCollision for {colliding_alias:?}, got {err:?}"
            );
        }
        let intact = store.find("Starter").unwrap();
        assert_eq!(intact.governance, gov_a);
        assert_eq!(intact.last_seen_sequence, 42);
        assert_eq!(intact.latest_manifest, Some(m42.clone()));
        assert_eq!(intact.pending_key_rotation, Some(rot.clone()));

        // Re-upserting the SAME canonical ID updates mutable config without wiping watermark/manifest/rotation.
        let mut updated = CuratorSubscription::new("Starter", gov_a.clone(), 90).unwrap();
        updated.mirror_urls = vec!["https://new-mirror.example.invalid".into()];
        store.upsert(updated).unwrap();
        let after = store.find("Starter").unwrap();
        assert_eq!(after.trust_priority, 90);
        assert_eq!(
            after.mirror_urls,
            vec!["https://new-mirror.example.invalid".to_owned()]
        );
        assert_eq!(after.last_seen_sequence, 42);
        assert_eq!(after.latest_manifest, Some(m42));
        assert_eq!(after.pending_key_rotation, Some(rot));
    }

    #[test]
    fn federated_search_breaks_equal_trust_ties_by_score() {
        let dir = tempdir().unwrap();
        let sha = "77".repeat(32);

        let mut fed = FederatedCatalogSearcher::new();
        for (alias, title, demand) in [
            ("CuratorLow", "Low Score Title", 0.0),
            ("CuratorHigh", "High Score Title", 5000.0),
        ] {
            let shard_dir = dir.path().join(alias);
            compile_tantivy_shard(
                &[sample_doc("wc-tie", title, "Author", &sha, demand)],
                &shard_dir,
                &ShardCompileOptions {
                    shard_id: alias.into(),
                    build_torrent: false,
                    ..Default::default()
                },
            )
            .unwrap();
            fed.add_curator(alias, 50, open_local_shard(&shard_dir));
        }
        let q = SearchQuery {
            text: "Score Title".into(),
            limit: 10,
            ..Default::default()
        };
        let resp = fed.search(&q).unwrap();
        assert_eq!(resp.hits.len(), 1);
        let hit = &resp.hits[0];
        assert_eq!(hit.primary_curator, "CuratorHigh");
        assert_eq!(hit.doc.title, "High Score Title");
        assert_eq!(hit.curators_vouching.len(), 2);
    }
}
