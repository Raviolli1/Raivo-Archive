//! `ReaderEngine` methods for Zero-SSH Seedbox Mode:
//! - Local `seedbox_config.json` management (passwords strictly local, never exported).
//! - Live qBittorrent WebUI v2 & Transmission RPC status queries.
//! - Rarest-first disk-budget planning across subscribed curators, external swarm tracker
//!   feeds, and local Hot v2 library books.
//! - 1-click direct push to seedbox (`raivo-archive` tag) or 1-click portable `.zip` export.

use super::*;
use container_index::TorrentMeta;
use manifest::normalize_bt2_hash;
use pin_daemon::DEFAULT_UNKNOWN_SHARD_SIZE_BYTES;

use crate::seedbox::{
    build_magnet_uri, build_seedbox_pack_zip, fetch_seedbox_status, is_loopback_http_url,
    normalize_seedbox_url, plan_seedbox_swarms, push_candidates_to_seedbox,
    SaveSeedboxConfigRequest, SeedboxCandidate, SeedboxConfig, SeedboxConfigView, SeedboxPlan,
    SeedboxPlanRequest, SeedboxPushReport, SeedboxStatusSnapshot, SeedboxZipExportResult,
    DEFAULT_SEEDBOX_MAX_TORRENTS, DEFAULT_SEEDBOX_TAG, MAX_SEEDBOX_TORRENT_BYTES,
};

impl ReaderEngine {
    /// Returns the safe UI projection of the saved seedbox configuration (never exposes password).
    pub fn get_seedbox_config(&self) -> SeedboxConfigView {
        lock_unpoisoned(&self.seedbox_config).to_view()
    }

    /// Saves or updates local Seedbox Mode credentials and defaults (`0600` on Unix).
    /// Passing `password: None` preserves any previously saved password.
    pub fn save_seedbox_config(
        &self,
        req: SaveSeedboxConfigRequest,
    ) -> Result<SeedboxConfigView, ReaderCoreError> {
        let mut guard = lock_unpoisoned(&self.seedbox_config);
        let effective_url = pin_daemon::http_auth::restore_redacted_url_password(&req.url, &guard.url);
        let normalized_url = normalize_seedbox_url(&effective_url)?;
        guard.client = req.client;
        guard.url = normalized_url;
        guard.username = req
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(pw) = req.password {
            guard.password = if pw.is_empty() { None } else { Some(pw) };
        }
        if let Some(tag) = req.tag {
            let clean = tag.trim();
            guard.tag = if clean.is_empty() {
                DEFAULT_SEEDBOX_TAG.to_owned()
            } else {
                clean.to_owned()
            };
        }
        guard.category = req
            .category
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        guard.save_path = req
            .save_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(budget) = req.disk_budget_bytes {
            if budget >= 1024 * 1024 {
                guard.disk_budget_bytes = budget;
            }
        }
        if let Some(max_s) = req.target_max_seeders {
            guard.target_max_seeders = max_s;
        }
        if let Some(paused) = req.paused {
            guard.paused = paused;
        }
        guard.save_atomic(&self.seedbox_config_path)?;
        Ok(guard.to_view())
    }

    /// Clears saved seedbox credentials and removes `seedbox_config.json`.
    pub fn clear_seedbox_config(&self) -> Result<SeedboxConfigView, ReaderCoreError> {
        let mut guard = lock_unpoisoned(&self.seedbox_config);
        *guard = SeedboxConfig::default();
        if self.seedbox_config_path.exists() {
            let _ = fs::remove_file(&self.seedbox_config_path);
        }
        Ok(guard.to_view())
    }

    /// Resolves HTTP proxy policy for seedbox WebUI/RPC calls (allows loopback even in I2P mode).
    fn resolve_seedbox_proxy(&self, target_url: &str) -> Result<Option<String>, ReaderCoreError> {
        if is_loopback_http_url(target_url) {
            return Ok(None);
        }
        self.resolve_http_proxy_policy()
    }

    /// Tests connectivity to the configured seedbox and returns live telemetry for Raivo-tagged torrents.
    pub fn get_seedbox_status(&self) -> Result<SeedboxStatusSnapshot, ReaderCoreError> {
        let cfg = lock_unpoisoned(&self.seedbox_config).clone();
        if !cfg.is_configured() {
            return Err(ReaderCoreError::InvalidRequest(
                "Configure your seedbox URL first under Settings -> Seedbox Mode.".into(),
            ));
        }
        let proxy = self.resolve_seedbox_proxy(&cfg.url)?;
        let (status, _) = fetch_seedbox_status(&cfg, proxy.as_deref(), Duration::from_secs(12))?;
        Ok(status)
    }

    /// Collects candidate swarms across subscribed curators, optional external swarm tracker feed,
    /// and optional local Hot v2 books, then runs the rarest-first disk-budget planner.
    pub fn preview_seedbox_plan(
        &self,
        req: &SeedboxPlanRequest,
    ) -> Result<SeedboxPlan, ReaderCoreError> {
        let cfg = lock_unpoisoned(&self.seedbox_config).clone();
        let budget_bytes = req
            .disk_budget_bytes
            .filter(|b| *b > 0)
            .unwrap_or(cfg.disk_budget_bytes);
        let max_seeders = req.max_seeders;
        let max_torrents = req
            .max_torrents
            .unwrap_or(DEFAULT_SEEDBOX_MAX_TORRENTS)
            .clamp(1, 5_000);

        let mut warnings: Vec<String> = Vec::new();
        let mut raw_candidates: Vec<SeedboxCandidate> = Vec::new();

        // 1. Subscribed Curators (search shards, delta segments, offline SQLite, codec pins, local .rpk packs)
        if req.include_curators {
            let subs = lock_unpoisoned(&self.subscriptions).subscriptions.clone();
            for sub in subs.into_iter().filter(|s| s.enabled) {
                self.collect_curator_seedbox_candidates(&sub, &mut raw_candidates);
            }
        }

        // 2. Local Hot v2 Library Books (offload local books to 24/7 seedbox)
        if req.include_local_library {
            let books = self.list_local_library();
            for book in books {
                let Some(ref ih) = book.v2_infohash else {
                    continue;
                };
                let clean_ih = ih.trim().to_ascii_lowercase();
                if clean_ih.is_empty() {
                    continue;
                }
                let torrent_path = book
                    .v2_torrent_path
                    .as_ref()
                    .filter(|p| p.is_file())
                    .cloned();
                let name = if let Some(ref author) = book.author {
                    format!("{} - {}", book.title, author)
                } else {
                    book.title.clone()
                };
                raw_candidates.push(SeedboxCandidate {
                    name: name.clone(),
                    infohash: clean_ih.clone(),
                    secondary_infohash: None,
                    magnet_uri: build_magnet_uri(&clean_ih, &name, &[], &[]),
                    size_bytes: book.size_bytes,
                    estimated_seeders: Some(1),
                    tier: "local_library".to_owned(),
                    source: "Local Library".to_owned(),
                    has_torrent_file: torrent_path.is_some(),
                    already_on_seedbox: false,
                    torrent_path,
                    torrent_url: None,
                });
            }
        }

        // 3. External Swarm Tracker / Magnet Feed
        if let Some(raw_feed) = req
            .swarm_tracker_input
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let filter = SwarmTrackerFilter {
                min_seeders: None,
                max_seeders,
                min_size_bytes: None,
                max_size_bytes: req.max_shard_size_bytes,
                match_query: req
                    .match_query
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
                groups: vec![],
                limit: None,
                sort_rarest_first: true,
            };
            let proxy = if raw_feed.starts_with("http://") || raw_feed.starts_with("https://") {
                self.resolve_http_proxy_policy()?
            } else {
                None
            };
            let all = load_swarm_tracker_entries(raw_feed, proxy.as_deref(), Duration::from_secs(20))?;
            let matched = filter_swarm_tracker_entries(&all, &filter);
            for entry in matched {
                let Some(primary_ih) = entry.primary_infohash() else {
                    continue;
                };
                let primary_ih = primary_ih.to_owned();
                let secondary_ih = if entry.infohash_v2.is_some() {
                    entry.infohash_v1.clone()
                } else {
                    None
                };
                let magnet = entry.magnet_uri.clone().unwrap_or_else(|| {
                    build_magnet_uri(&primary_ih, &entry.name, &entry.trackers, &[])
                });
                let size_bytes = if entry.size_bytes > 0 {
                    entry.size_bytes
                } else {
                    DEFAULT_UNKNOWN_SHARD_SIZE_BYTES
                };
                let source = entry
                    .group
                    .as_deref()
                    .map(|g| format!("Tracker: {g}"))
                    .unwrap_or_else(|| "Swarm Tracker".to_owned());
                raw_candidates.push(SeedboxCandidate {
                    name: entry.name,
                    infohash: primary_ih,
                    secondary_infohash: secondary_ih,
                    magnet_uri: magnet,
                    size_bytes,
                    estimated_seeders: entry.seeders,
                    tier: "community_swarm".to_owned(),
                    source,
                    has_torrent_file: false,
                    already_on_seedbox: false,
                    torrent_path: None,
                    torrent_url: None,
                });
            }
        }

        // 4. Optional live deduplication against already-seeding hashes on the connected seedbox
        let mut existing_hashes = HashSet::new();
        let mut already_managed_bytes: u64 = 0;
        if req.check_existing_on_seedbox && cfg.is_configured() {
            match self
                .resolve_seedbox_proxy(&cfg.url)
                .and_then(|proxy| fetch_seedbox_status(&cfg, proxy.as_deref(), Duration::from_secs(10)))
            {
                Ok((status, hashes)) => {
                    existing_hashes = hashes;
                    already_managed_bytes = status.managed_size_bytes;
                }
                Err(err) => {
                    warnings.push(format!(
                        "Could not query existing torrents on seedbox (planning offline): {err}"
                    ));
                }
            }
        }

        Ok(plan_seedbox_swarms(
            raw_candidates,
            &existing_hashes,
            already_managed_bytes,
            budget_bytes,
            max_seeders,
            req.max_shard_size_bytes,
            req.match_query.as_deref(),
            max_torrents,
            warnings,
        ))
    }

    /// Runs the rarest-first planner and pushes all selected swarms directly into the connected
    /// qBittorrent or Transmission seedbox tagged `raivo-archive` (or configured custom tag).
    pub fn push_seedbox_plan(
        &self,
        req: &SeedboxPlanRequest,
    ) -> Result<SeedboxPushReport, ReaderCoreError> {
        let cfg = lock_unpoisoned(&self.seedbox_config).clone();
        if !cfg.is_configured() {
            return Err(ReaderCoreError::InvalidRequest(
                "Connect a qBittorrent or Transmission seedbox first, or use Download .torrent Pack (.zip)."
                    .into(),
            ));
        }

        let mut live_req = req.clone();
        live_req.check_existing_on_seedbox = true;
        let plan = self.preview_seedbox_plan(&live_req)?;
        if plan.selected.is_empty() {
            let proxy = self.resolve_seedbox_proxy(&cfg.url)?;
            let status = fetch_seedbox_status(&cfg, proxy.as_deref(), Duration::from_secs(10))
                .ok()
                .map(|(s, _)| s);
            return Ok(SeedboxPushReport {
                client: cfg.client,
                tag: cfg.tag,
                pushed_count: 0,
                pushed_torrent_files: 0,
                pushed_magnets: 0,
                already_present_count: plan.already_on_seedbox_count,
                failed_count: 0,
                pushed_bytes: 0,
                errors: vec![],
                status,
            });
        }

        let mut warnings = Vec::new();
        let resolved_torrents = self.resolve_seedbox_torrent_bytes(&plan.selected, &mut warnings);
        let proxy = self.resolve_seedbox_proxy(&cfg.url)?;
        let mut report = push_candidates_to_seedbox(
            &cfg,
            &plan,
            &resolved_torrents,
            proxy.as_deref(),
            Duration::from_secs(20),
        )?;
        report.errors.extend(warnings);
        info!(
            client = %cfg.client.label(),
            pushed = report.pushed_count,
            already = report.already_present_count,
            failed = report.failed_count,
            "completed Zero-SSH Seedbox Mode push"
        );
        Ok(report)
    }

    /// Builds and writes a portable 1-click `.zip` archive containing `.torrent` files,
    /// `magnets.txt`, `seedbox_manifest.json`, and drag-and-drop instructions for any seedbox WebUI.
    pub fn export_seedbox_pack_zip(
        &self,
        req: &SeedboxPlanRequest,
        output_path: Option<PathBuf>,
    ) -> Result<SeedboxZipExportResult, ReaderCoreError> {
        let plan = self.preview_seedbox_plan(req)?;
        if plan.selected.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "No swarms matched your budget and filters (or all matching swarms are already on your seedbox)."
                    .into(),
            ));
        }

        let cfg = lock_unpoisoned(&self.seedbox_config).clone();
        let tag = if cfg.tag.trim().is_empty() {
            DEFAULT_SEEDBOX_TAG.to_owned()
        } else {
            cfg.tag
        };
        let mut warnings = plan.warnings.clone();
        let resolved_torrents = self.resolve_seedbox_torrent_bytes(&plan.selected, &mut warnings);
        let (zip_bytes, torrent_files_included, magnet_links_included) =
            build_seedbox_pack_zip(&plan, &tag, &resolved_torrents);

        let dest = match output_path {
            Some(p) => p,
            None => {
                let exports = self.exports_dir();
                fs::create_dir_all(&exports)?;
                exports.join("raivo-seedbox-pack.zip")
            }
        };
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = dest.with_extension("zip.tmp");
        fs::write(&tmp, &zip_bytes)?;
        fs::rename(&tmp, &dest)?;

        Ok(SeedboxZipExportResult {
            output_path: dest.to_string_lossy().to_string(),
            byte_len: zip_bytes.len(),
            total_swarms: plan.selected.len(),
            torrent_files_included,
            magnet_links_included,
            estimated_payload_bytes: plan.selected_bytes,
            base64_zip: None,
            warnings,
        })
    }

    fn collect_curator_seedbox_candidates(
        &self,
        sub: &CuratorSubscription,
        out: &mut Vec<SeedboxCandidate>,
    ) {
        let mirror_base = sub
            .mirror_urls
            .first()
            .map(|u| {
                let trimmed = u.trim().trim_end_matches('/');
                if trimmed.to_ascii_lowercase().ends_with(".json") {
                    trimmed
                        .rsplit_once('/')
                        .map(|(prefix, _)| prefix.to_owned())
                        .unwrap_or_else(|| trimmed.to_owned())
                } else {
                    trimmed.to_owned()
                }
            });

        // Scan any local `.torrent` files in `local_shard_dir` and `local_shard_dir/packs/`
        if let Some(ref local_dir) = sub.local_shard_dir {
            for scan_dir in [local_dir.clone(), local_dir.join("packs")] {
                let Ok(entries) = fs::read_dir(&scan_dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|s| s.to_str()) != Some("torrent") {
                        continue;
                    }
                    let Ok(raw) = fs::read(&p) else {
                        continue;
                    };
                    let Ok(meta) = TorrentMeta::from_bytes(&raw) else {
                        continue;
                    };
                    let Some(primary_ih) = meta.v2_infohash_hex().or_else(|| meta.v1_infohash_hex())
                    else {
                        continue;
                    };
                    let secondary_ih = if meta.v2_infohash_hex().is_some() {
                        meta.v1_infohash_hex()
                    } else {
                        None
                    };
                    let size_bytes: u64 = meta
                        .files
                        .iter()
                        .filter(|f| !f.is_pad)
                        .map(|f| f.length)
                        .sum();
                    let stem = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("shard");
                    let tier = if scan_dir.ends_with("packs") || stem.contains("rpk") {
                        "rpk_pack"
                    } else {
                        "search_index"
                    };
                    let name = format!("{} — {stem}", sub.alias);
                    out.push(SeedboxCandidate {
                        name: name.clone(),
                        infohash: primary_ih.clone(),
                        secondary_infohash: secondary_ih,
                        magnet_uri: build_magnet_uri(&primary_ih, &name, &[], &[]),
                        size_bytes,
                        estimated_seeders: None,
                        tier: tier.to_owned(),
                        source: format!("Curator: {}", sub.alias),
                        has_torrent_file: true,
                        already_on_seedbox: false,
                        torrent_path: Some(p),
                        torrent_url: None,
                    });
                }
            }
        }

        // Also pull signed base shard, deltas, offline SQLite, and pinned codecs from `latest_manifest`.
        let Some(ref signed) = sub.latest_manifest else {
            return;
        };
        let payload = &signed.payload;
        if let Ok(base_bytes) = normalize_bt2_hash(&payload.base_index_bt2) {
            let base_hex = hex::encode(base_bytes);
            let local_tp = sub
                .local_shard_dir
                .as_ref()
                .map(|d| d.join("shard.torrent"))
                .filter(|p| p.is_file());
            let remote_tu = if local_tp.is_none() {
                mirror_base.as_ref().map(|b| format!("{b}/shard.torrent"))
            } else {
                None
            };
            let name = format!("{} Search Index (seq #{})", sub.alias, payload.sequence);
            out.push(SeedboxCandidate {
                name: name.clone(),
                infohash: base_hex.clone(),
                secondary_infohash: None,
                magnet_uri: build_magnet_uri(&base_hex, &name, &[], &[]),
                size_bytes: 64 * 1024 * 1024,
                estimated_seeders: None,
                tier: "search_index".to_owned(),
                source: format!("Curator: {}", sub.alias),
                has_torrent_file: local_tp.is_some() || remote_tu.is_some(),
                already_on_seedbox: false,
                torrent_path: local_tp,
                torrent_url: remote_tu,
            });
        }

        for delta in &payload.delta_segments {
            if let Ok(db) = normalize_bt2_hash(&delta.bt2_infohash) {
                let dh = hex::encode(db);
                let name = format!("{} Delta ({})", sub.alias, delta.shard_id);
                out.push(SeedboxCandidate {
                    name: name.clone(),
                    infohash: dh.clone(),
                    secondary_infohash: None,
                    magnet_uri: build_magnet_uri(&dh, &name, &[], &[]),
                    size_bytes: 16 * 1024 * 1024,
                    estimated_seeders: None,
                    tier: "search_index".to_owned(),
                    source: format!("Curator: {}", sub.alias),
                    has_torrent_file: false,
                    already_on_seedbox: false,
                    torrent_path: None,
                    torrent_url: None,
                });
            }
        }

        if let Some(ref offline) = payload.offline_sqlite_bt2 {
            if let Ok(ob) = normalize_bt2_hash(offline) {
                let oh = hex::encode(ob);
                let name = format!("{} Offline SQLite Catalog", sub.alias);
                out.push(SeedboxCandidate {
                    name: name.clone(),
                    infohash: oh.clone(),
                    secondary_infohash: None,
                    magnet_uri: build_magnet_uri(&oh, &name, &[], &[]),
                    size_bytes: 256 * 1024 * 1024,
                    estimated_seeders: None,
                    tier: "search_index".to_owned(),
                    source: format!("Curator: {}", sub.alias),
                    has_torrent_file: false,
                    already_on_seedbox: false,
                    torrent_path: None,
                    torrent_url: None,
                });
            }
        }

        for pin in &payload.codec_artifacts {
            let bt2 = pin.bt2_infohash.trim();
            if bt2.is_empty() {
                continue;
            }
            if let Ok(cb) = normalize_bt2_hash(bt2) {
                let ch = hex::encode(cb);
                let name = format!("Codec: {}", pin.codec_id);
                out.push(SeedboxCandidate {
                    name: name.clone(),
                    infohash: ch.clone(),
                    secondary_infohash: None,
                    magnet_uri: build_magnet_uri(&ch, &name, &[], &pin.mirror_urls),
                    size_bytes: pin.byte_len,
                    estimated_seeders: None,
                    tier: "codec_artifact".to_owned(),
                    source: format!("Curator: {}", sub.alias),
                    has_torrent_file: false,
                    already_on_seedbox: false,
                    torrent_path: None,
                    torrent_url: None,
                });
            }
        }
    }

    fn resolve_seedbox_torrent_bytes(
        &self,
        selected: &[SeedboxCandidate],
        warnings: &mut Vec<String>,
    ) -> HashMap<String, Vec<u8>> {
        let mut out = HashMap::new();
        let http_policy = self.resolve_http_proxy_policy();
        let mut warned_i2p_blocked = false;

        for cand in selected {
            if let Some(ref p) = cand.torrent_path {
                if let Ok(bytes) = fs::read(p) {
                    match verify_seedbox_torrent_matches_candidate(
                        &bytes,
                        &cand.infohash,
                        cand.secondary_infohash.as_deref(),
                    ) {
                        Ok(_) => {
                            out.insert(cand.infohash.clone(), bytes);
                            continue;
                        }
                        Err(reason) => {
                            warnings.push(format!(
                                "Rejected local .torrent '{}' for '{}': {}; using magnet link instead.",
                                p.display(),
                                cand.name,
                                reason
                            ));
                        }
                    }
                }
            }
            if let Some(ref url) = cand.torrent_url {
                let proxy = match &http_policy {
                    Ok(p) => p.as_deref(),
                    Err(err) => {
                        if !warned_i2p_blocked {
                            warned_i2p_blocked = true;
                            warnings.push(format!(
                                "Skipped remote HTTP .torrent fetch under privacy isolation ({err}); using magnet links instead."
                            ));
                        }
                        continue;
                    }
                };
                match fetch_url_bytes(
                    url,
                    proxy,
                    Duration::from_secs(8),
                    MAX_SEEDBOX_TORRENT_BYTES,
                    None,
                ) {
                    Ok(bytes) => match verify_seedbox_torrent_matches_candidate(
                        &bytes,
                        &cand.infohash,
                        cand.secondary_infohash.as_deref(),
                    ) {
                        Ok(_) => {
                            out.insert(cand.infohash.clone(), bytes);
                        }
                        Err(reason) => {
                            warnings.push(format!(
                                "Rejected .torrent from '{}' for '{}': {}; using magnet link instead.",
                                url, cand.name, reason
                            ));
                        }
                    },
                    Err(_) => {
                        // Silently fall back to magnet URI when mirror does not publish shard.torrent
                    }
                }
            }
        }
        out
    }
}

fn normalize_infohash_hex(raw: &str) -> String {
    let low = raw.trim().to_ascii_lowercase();
    low.strip_prefix("urn:btmh:1220")
        .or_else(|| low.strip_prefix("btmh:1220"))
        .or_else(|| low.strip_prefix("urn:btih:"))
        .or_else(|| low.strip_prefix("btih:"))
        .unwrap_or(&low)
        .to_owned()
}

pub(crate) fn verify_seedbox_torrent_matches_candidate(
    bytes: &[u8],
    expected_infohash: &str,
    expected_secondary: Option<&str>,
) -> Result<TorrentMeta, String> {
    let meta = TorrentMeta::from_bytes(bytes).map_err(|e| format!("invalid .torrent: {e}"))?;
    let expected = normalize_infohash_hex(expected_infohash);
    if !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected infohash contains non-hex characters".into());
    }
    match expected.len() {
        64 => {
            let actual = meta.v2_infohash_hex();
            if actual.as_deref() != Some(expected.as_str()) {
                return Err(format!(
                    "v2 infohash mismatch (expected {expected}, got {})",
                    actual.unwrap_or_else(|| "<missing>".into())
                ));
            }
        }
        40 => {
            let actual = meta.v1_infohash_hex();
            if actual.as_deref() != Some(expected.as_str()) {
                return Err(format!(
                    "v1 infohash mismatch (expected {expected}, got {})",
                    actual.unwrap_or_else(|| "<missing>".into())
                ));
            }
        }
        _ => {
            return Err(format!(
                "invalid expected infohash length {} (expected 40 or 64 hex chars)",
                expected.len()
            ));
        }
    }

    if let Some(raw_sec) = expected_secondary {
        let sec = normalize_infohash_hex(raw_sec);
        if !sec.is_empty() {
            match sec.len() {
                40 => {
                    if let Some(actual_v1) = meta.v1_infohash_hex() {
                        if actual_v1 != sec {
                            return Err(format!(
                                "secondary v1 infohash mismatch (expected {sec}, got {actual_v1})"
                            ));
                        }
                    }
                }
                64 => {
                    if let Some(actual_v2) = meta.v2_infohash_hex() {
                        if actual_v2 != sec {
                            return Err(format!(
                                "secondary v2 infohash mismatch (expected {sec}, got {actual_v2})"
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    #[test]
    fn verify_seedbox_torrent_accepts_match_and_rejects_substitution() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("legit.bin");
        let f2 = dir.path().join("evil.bin");
        fs::write(&f1, vec![0x11u8; 32_768]).unwrap();
        fs::write(&f2, vec![0x22u8; 32_768]).unwrap();

        let t1 = libtorrent_bridge::create_torrent(&f1, 16_384, false, vec![], "legit").unwrap();
        let t2 = libtorrent_bridge::create_torrent(&f2, 16_384, false, vec![], "evil").unwrap();

        assert!(verify_seedbox_torrent_matches_candidate(
            &t1.torrent_bytes,
            &t1.v2_infohash,
            Some(&t1.v1_infohash),
        )
        .is_ok());
        assert!(verify_seedbox_torrent_matches_candidate(
            &t1.torrent_bytes,
            &format!("btmh:1220{}", t1.v2_infohash),
            None,
        )
        .is_ok());
        assert!(verify_seedbox_torrent_matches_candidate(
            &t1.torrent_bytes,
            &t1.v1_infohash,
            None,
        )
        .is_ok());

        // Substituting t2 for t1's expected infohash MUST fail!
        let err = verify_seedbox_torrent_matches_candidate(
            &t2.torrent_bytes,
            &t1.v2_infohash,
            Some(&t1.v1_infohash),
        )
        .unwrap_err();
        assert!(err.contains("mismatch"), "unexpected error: {err}");
    }

    #[test]
    fn resolve_seedbox_torrent_bytes_fails_closed_under_i2p_and_rejects_substituted_torrent() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("book_a.bin");
        let f2 = dir.path().join("book_b.bin");
        fs::write(&f1, vec![0x33u8; 32_768]).unwrap();
        fs::write(&f2, vec![0x44u8; 32_768]).unwrap();
        let t1 = libtorrent_bridge::create_torrent(&f1, 16_384, true, vec![], "a").unwrap();
        let t2 = libtorrent_bridge::create_torrent(&f2, 16_384, true, vec![], "b").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let hit_bg = Arc::clone(&hit);
        let serve_bytes = t2.torrent_bytes.clone();

        // Spawn server that returns the SUBSTITUTED torrent t2 for any request.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        hit_bg.store(true, Ordering::SeqCst);
                        let mut buf = [0u8; 1024];
                        let _ = s.read(&mut buf);
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            serve_bytes.len()
                        );
                        let _ = s.write_all(hdr.as_bytes());
                        let _ = s.write_all(&serve_bytes);
                        let _ = s.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        let engine = ReaderEngine::open(&dir.path().join("engine"), true).unwrap();
        let cand = SeedboxCandidate {
            name: "Book A".into(),
            infohash: t1.v2_infohash.clone(),
            secondary_infohash: None,
            magnet_uri: build_magnet_uri(&t1.v2_infohash, "Book A", &[], &[]),
            size_bytes: 32_768,
            estimated_seeders: Some(1),
            tier: "rpk_pack".into(),
            source: "test".into(),
            has_torrent_file: true,
            already_on_seedbox: false,
            torrent_path: None,
            torrent_url: Some(format!("http://{addr}/shard.torrent")),
        };

        // 1. Under I2P SAM, resolve_seedbox_torrent_bytes MUST NOT hit clearnet HTTP.
        lock_unpoisoned(&engine.settings).privacy_transport = PrivacyTransport::I2pSam {
            sam_host: "127.0.0.1".into(),
            sam_port: 7656,
            inbound_quantity: 2,
            outbound_quantity: 2,
            inbound_length: 2,
            outbound_length: 2,
        };
        let mut i2p_warnings = Vec::new();
        let i2p_map = engine.resolve_seedbox_torrent_bytes(std::slice::from_ref(&cand), &mut i2p_warnings);
        assert!(i2p_map.is_empty());
        assert!(!hit.load(Ordering::SeqCst), "I2P mode must not fetch HTTP .torrent");
        assert!(i2p_warnings.iter().any(|w| w.contains("privacy isolation")));

        // 2. Under Clearnet, server returns substituted t2 for t1 -> MUST be rejected!
        lock_unpoisoned(&engine.settings).privacy_transport = PrivacyTransport::Clearnet {
            listen_interfaces: "127.0.0.1:0".into(),
            enable_dht: false,
            dht_loopback_mode: true,
        };
        let mut sub_warnings = Vec::new();
        let sub_map = engine.resolve_seedbox_torrent_bytes(&[cand], &mut sub_warnings);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();

        assert!(hit.load(Ordering::SeqCst), "clearnet mode should have queried mirror");
        assert!(sub_map.is_empty(), "substituted torrent must be rejected");
        assert!(sub_warnings.iter().any(|w| w.contains("mismatch")));
    }
}
