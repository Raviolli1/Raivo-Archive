use std::time::Instant;

use super::*;

impl ReaderEngine {
    /// Executes a 1-click book acquisition synchronously across all available tiers:
    /// Local Rolling Cache -> Hot v2 `.torrent` -> Hot v2 Magnet (DHT) -> Cold v1 Surgical Piece
    /// Slice -> Legacy v1 Magnet (DHT) -> Direct Open-Access HTTPS/WebSeed -> automatic Hot v2
    /// promotion into the rolling cache.
    pub fn download_book_blocking(
        &self,
        req: DownloadRequest,
    ) -> Result<DownloadJob, ReaderCoreError> {
        let job_id = format!("dl-{}", JOB_SEQ.fetch_add(1, Ordering::SeqCst));
        let control = Arc::new(DownloadControl::new());
        let mut job = new_download_job(&job_id, &req);
        lock_unpoisoned(&self.download_controls).insert(job_id.clone(), Arc::clone(&control));
        self.record_job(&job);
        let res = self.execute_download_job(req, &mut job, &control);
        lock_unpoisoned(&self.download_controls).remove(&job_id);
        res
    }

    /// Queues a non-blocking background download job and returns immediately with its initial
    /// `DownloadJob` snapshot. Poll `list_downloads()` / `swarm_telemetry()` for live progress.
    pub fn enqueue_download(self: &Arc<Self>, req: DownloadRequest) -> DownloadJob {
        let job_id = format!("dl-{}", JOB_SEQ.fetch_add(1, Ordering::SeqCst));
        let control = Arc::new(DownloadControl::new());
        let initial_job = new_download_job(&job_id, &req);
        lock_unpoisoned(&self.download_controls).insert(job_id.clone(), Arc::clone(&control));
        self.record_job(&initial_job);

        let engine = Arc::clone(self);
        let mut worker_job = initial_job.clone();
        std::thread::spawn(move || {
            let _ = engine.execute_download_job(req, &mut worker_job, &control);
            lock_unpoisoned(&engine.download_controls).remove(&job_id);
        });
        initial_job
    }

    /// Pauses an active or queued download job (halting the libtorrent handle if active).
    pub fn pause_download(&self, job_id: &str) -> Result<DownloadJob, ReaderCoreError> {
        let control = lock_unpoisoned(&self.download_controls)
            .get(job_id)
            .cloned();
        let mut jobs = lock_unpoisoned(&self.downloads);
        let job = jobs.get_mut(job_id).ok_or_else(|| {
            ReaderCoreError::InvalidRequest(format!("download job '{job_id}' not found"))
        })?;
        if matches!(
            job.state,
            DownloadState::Completed | DownloadState::Failed | DownloadState::Cancelled
        ) {
            return Ok(job.clone());
        }
        if let Some(ctrl) = control {
            ctrl.paused.store(true, Ordering::SeqCst);
            ctrl.set_last_active_state(job.state.clone());
            if let Some((owner_session, hid)) = ctrl.active_handle() {
                let _ = owner_session.pause_torrent(hid);
            }
        }
        job.state = DownloadState::Paused;
        job.download_rate_bps = 0;
        job.upload_rate_bps = 0;
        job.updated_at = now_unix_secs();
        Ok(job.clone())
    }

    /// Resumes a paused download job from its prior phase.
    pub fn resume_download(&self, job_id: &str) -> Result<DownloadJob, ReaderCoreError> {
        let control = lock_unpoisoned(&self.download_controls)
            .get(job_id)
            .cloned();
        let mut jobs = lock_unpoisoned(&self.downloads);
        let job = jobs.get_mut(job_id).ok_or_else(|| {
            ReaderCoreError::InvalidRequest(format!("download job '{job_id}' not found"))
        })?;
        if job.state != DownloadState::Paused {
            return Ok(job.clone());
        }
        let restored = if let Some(ctrl) = control {
            ctrl.paused.store(false, Ordering::SeqCst);
            if let Some((owner_session, hid)) = ctrl.active_handle() {
                let _ = owner_session.resume_torrent(hid);
            }
            ctrl.last_active_state()
        } else {
            DownloadState::Queued
        };
        job.state = restored;
        job.updated_at = now_unix_secs();
        Ok(job.clone())
    }

    /// Cancels an active, queued, or paused download job and stops any active libtorrent handle.
    pub fn cancel_download(&self, job_id: &str) -> Result<DownloadJob, ReaderCoreError> {
        let control = lock_unpoisoned(&self.download_controls)
            .get(job_id)
            .cloned();
        if let Some(ctrl) = control {
            ctrl.cancelled.store(true, Ordering::SeqCst);
            ctrl.paused.store(false, Ordering::SeqCst);
            if let Some((owner_session, hid)) = ctrl.take_active_handle() {
                let _ = owner_session.remove_torrent(hid, true);
            }
        }
        let mut jobs = lock_unpoisoned(&self.downloads);
        let job = jobs.get_mut(job_id).ok_or_else(|| {
            ReaderCoreError::InvalidRequest(format!("download job '{job_id}' not found"))
        })?;
        if job.state == DownloadState::Completed {
            return Ok(job.clone());
        }
        job.state = DownloadState::Cancelled;
        job.download_rate_bps = 0;
        job.upload_rate_bps = 0;
        job.active_peers = 0;
        job.active_seeds = 0;
        job.error = Some("Cancelled by user.".to_owned());
        job.updated_at = now_unix_secs();
        Ok(job.clone())
    }

    /// Clears terminal jobs (`completed`, `failed`, `cancelled`) from the queue history.
    pub fn clear_finished_downloads(&self) -> usize {
        let mut jobs = lock_unpoisoned(&self.downloads);
        let before = jobs.len();
        jobs.retain(|_, j| {
            !matches!(
                j.state,
                DownloadState::Completed | DownloadState::Failed | DownloadState::Cancelled
            )
        });
        before.saturating_sub(jobs.len())
    }

    /// Returns aggregated live transfer rates and peer/seed counts across active jobs and seeds.
    pub fn swarm_telemetry(&self) -> SwarmTelemetrySnapshot {
        let mut snap = SwarmTelemetrySnapshot::default();
        {
            let jobs = lock_unpoisoned(&self.downloads);
            for job in jobs.values() {
                match job.state {
                    DownloadState::Completed => snap.completed_downloads += 1,
                    DownloadState::Failed => snap.failed_downloads += 1,
                    DownloadState::Cancelled => {}
                    DownloadState::Paused => snap.paused_downloads += 1,
                    _ => {
                        snap.active_downloads += 1;
                        snap.total_download_rate_bps = snap
                            .total_download_rate_bps
                            .saturating_add(job.download_rate_bps);
                        snap.total_upload_rate_bps = snap
                            .total_upload_rate_bps
                            .saturating_add(job.upload_rate_bps);
                        snap.total_active_peers =
                            snap.total_active_peers.saturating_add(job.active_peers);
                        snap.total_active_seeds =
                            snap.total_active_seeds.saturating_add(job.active_seeds);
                    }
                }
            }
        }
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let (seeding_up_bps, seeding_peers, seeding_books) = {
            let mut cache = lock_unpoisoned(&self.cache);
            let (up, peers) = cache.seeding_live_rates(&session);
            let summary = cache.summary(&session);
            (up, peers, summary.active_seeds)
        };
        snap.total_upload_rate_bps = snap.total_upload_rate_bps.saturating_add(seeding_up_bps);
        snap.total_active_peers = snap.total_active_peers.saturating_add(seeding_peers);
        snap.seeding_books = seeding_books;
        snap.upload_limit_kbps = lock_unpoisoned(&self.settings).upload_rate_limit_kbps;
        snap
    }

    fn execute_download_job(
        &self,
        req: DownloadRequest,
        job: &mut DownloadJob,
        control: &Arc<DownloadControl>,
    ) -> Result<DownloadJob, ReaderCoreError> {
        // 1. Instant local rolling-cache hit (by SHA-256 or work_cluster_id)
        let cached_hit = {
            let mut cache = lock_unpoisoned(&self.cache);
            if let Some(ref target_sha) = req.doc.file_sha256 {
                cache
                    .touch(target_sha)
                    .ok()
                    .or_else(|| cache.touch_by_work_cluster_id(&req.doc.work_cluster_id).ok())
            } else {
                cache.touch_by_work_cluster_id(&req.doc.work_cluster_id).ok()
            }
        };
        if let Some(existing) = cached_hit {
            job.state = DownloadState::Completed;
            job.progress_percent = 100.0;
            job.bytes_downloaded = existing.size_bytes;
            job.total_bytes = Some(existing.size_bytes);
            job.download_rate_bps = 0;
            job.upload_rate_bps = 0;
            job.source_tier = Some("local-cache".to_owned());
            job.target_sha256 = Some(existing.file_sha256.clone());
            job.completed_book = Some(existing);
            job.updated_at = now_unix_secs();
            self.record_job(job);
            return Ok(job.clone());
        }

        // 2. Acquire bytes via Hot BT v2, Cold v1 piece slice, legacy magnet, or open-access HTTPS
        let res = self.acquire_book_bytes(&req, job, control);
        match res {
            Ok((bytes, tier_label)) => {
                if control.is_cancelled() {
                    job.state = DownloadState::Cancelled;
                    job.download_rate_bps = 0;
                    job.upload_rate_bps = 0;
                    job.error = Some("Cancelled by user.".to_owned());
                    job.updated_at = now_unix_secs();
                    self.record_job(job);
                    return Err(ReaderCoreError::DownloadFailed("download cancelled".into()));
                }
                self.enter_download_phase(job, control, DownloadState::Verifying, 90.0)?;
                job.download_rate_bps = 0;
                job.upload_rate_bps = 0;
                self.record_job(job);

                let mut web_seeds: Vec<String> = req
                    .doc
                    .oa_pdf_url
                    .iter()
                    .map(|u| u.trim())
                    .filter(|u| !u.is_empty() && !is_rpk_container_url(u))
                    .map(ToOwned::to_owned)
                    .collect();
                let canonicalize_enabled = lock_unpoisoned(&self.settings).canonicalize_on_promote;
                let mut promote_bytes: Option<Vec<u8>> = None;
                let mut promote_format = req.doc.format.clone();
                let mut promote_tier = tier_label.clone();

                let fmt_low = req.doc.format.trim().trim_start_matches('.').to_ascii_lowercase();
                let is_deterministic_reflowable = matches!(
                    fmt_low.as_str(),
                    "epub" | "fb2" | "fb2.zip" | "txt" | "md" | "markdown"
                );
                if canonicalize_enabled && is_deterministic_reflowable {
                    match canonical_ir::ingest_book_bytes(&bytes, &fmt_low, &req.doc.title) {
                        Ok(mut ingested) if !ingested.book.provenance.needs_vlm_ocr => {
                            ingested.book.work_cluster_id = req.doc.work_cluster_id.clone();
                            let finalized = ingested
                                .book
                                .finalize_edition_id()
                                .map_err(ReaderCoreError::from)
                                .and_then(|_| {
                                    canonical_ir::encode_rbook(&ingested.book)
                                        .map_err(ReaderCoreError::from)
                                });
                            match finalized {
                                Ok(rbk_bytes) => {
                                    if !ingested.assets.is_empty() {
                                        let pool_dir = self.data_dir.join("tier2_assets");
                                        if let Ok(mut pool) = GlobalAssetPool::open(&pool_dir) {
                                            if let Err(err) = pool.put_all(&ingested.assets) {
                                                warn!(error = %err, "failed to store Tier 2 assets during canonical promote");
                                            } else {
                                                let _ = pool.flush();
                                            }
                                        }
                                    }
                                    promote_bytes = Some(rbk_bytes);
                                    promote_format = "rbk".to_owned();
                                    promote_tier = format!("{tier_label}-rbk");
                                }
                                Err(err) => {
                                    warn!(error = %err, format = %fmt_low, "canonical .rbk encoding failed on promote; keeping original bytes");
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(error = %err, format = %fmt_low, "canonical ingestion failed on promote; keeping original bytes");
                        }
                    }
                }

                // Never attach the original .epub/.fb2/.txt URL as a BEP 19 WebSeed on a
                // transcoded .rbk Hot v2 torrent (peers would fetch mismatched bytes and fail
                // every SHA-256 piece check).
                if promote_bytes.is_some() {
                    web_seeds.clear();
                }

                let final_bytes = promote_bytes.as_deref().unwrap_or(&bytes);
                let (cache_dir, torrents_dir) = lock_unpoisoned(&self.cache).storage_dirs();
                let prepared = crate::seeder::prepare_book_storage(
                    &cache_dir,
                    &torrents_dir,
                    final_bytes,
                    &promote_format,
                    &req.doc.title,
                    web_seeds,
                    None,
                )?;
                let session = Arc::clone(&lock_unpoisoned(&self.session));
                let (entry, _) = lock_unpoisoned(&self.cache).commit_prepared_book(
                    prepared,
                    Some(req.doc.work_cluster_id.clone()),
                    req.doc.title.clone(),
                    req.doc.author.clone(),
                    req.doc.language.clone(),
                    req.doc.year,
                    promote_tier.clone(),
                    &session,
                    crate::seeder::StorePromoteOptions {
                        precomputed_sha256: None,
                        pin_by_default: crate::seeder::is_personal_import_tier(&promote_tier),
                        defer_persist: false,
                    },
                )?;
                self.refresh_wifi_sync_catalog();

                job.state = DownloadState::Completed;
                job.progress_percent = 100.0;
                job.bytes_downloaded = entry.size_bytes;
                job.total_bytes = Some(entry.size_bytes);
                job.download_rate_bps = 0;
                job.upload_rate_bps = 0;
                job.active_peers = 0;
                job.active_seeds = 0;
                job.source_tier = Some(promote_tier);
                job.target_sha256 = Some(entry.file_sha256.clone());
                job.completed_book = Some(entry);
                job.updated_at = now_unix_secs();
                self.record_job(job);
                Ok(job.clone())
            }
            Err(err) => {
                if control.is_cancelled() {
                    job.state = DownloadState::Cancelled;
                    job.error = Some("Cancelled by user.".to_owned());
                } else {
                    job.state = DownloadState::Failed;
                    job.error = Some(err.to_string());
                }
                job.download_rate_bps = 0;
                job.upload_rate_bps = 0;
                job.active_peers = 0;
                job.active_seeds = 0;
                job.updated_at = now_unix_secs();
                self.record_job(job);
                Err(err)
            }
        }
    }

    fn wait_while_paused(
        &self,
        job: &mut DownloadJob,
        control: &DownloadControl,
    ) -> Result<(), ReaderCoreError> {
        let mut was_paused = false;
        while control.is_paused() {
            if control.is_cancelled() {
                return Err(ReaderCoreError::DownloadFailed("download cancelled".into()));
            }
            if !was_paused {
                was_paused = true;
                job.state = DownloadState::Paused;
                job.download_rate_bps = 0;
                job.upload_rate_bps = 0;
                job.updated_at = now_unix_secs();
                self.record_job(job);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if control.is_cancelled() {
            return Err(ReaderCoreError::DownloadFailed("download cancelled".into()));
        }
        if was_paused {
            job.state = control.last_active_state();
            job.updated_at = now_unix_secs();
            self.record_job(job);
        }
        Ok(())
    }

    fn enter_download_phase(
        &self,
        job: &mut DownloadJob,
        control: &DownloadControl,
        state: DownloadState,
        progress: f32,
    ) -> Result<(), ReaderCoreError> {
        self.wait_while_paused(job, control)?;
        control.set_last_active_state(state.clone());
        job.state = state;
        job.progress_percent = progress;
        job.updated_at = now_unix_secs();
        self.record_job(job);
        Ok(())
    }

    fn acquire_book_bytes(
        &self,
        req: &DownloadRequest,
        job: &mut DownloadJob,
        control: &Arc<DownloadControl>,
    ) -> Result<(Vec<u8>, String), ReaderCoreError> {
        let hot_peers: Vec<SocketAddr> = req
            .hot_peers
            .iter()
            .filter_map(|s| s.parse().ok())
            .collect();
        let cold_peers: Vec<SocketAddr> = req
            .cold_peers
            .iter()
            .filter_map(|s| s.parse().ok())
            .collect();
        let mut errors: Vec<String> = Vec::new();

        let container_record = parse_retrieval_record(&req.doc);
        let is_container_member = container_record
            .as_ref()
            .is_some_and(|r| r.container_type != ContainerType::LooseFile);

        // Tier 1: Direct Hot BitTorrent v2 swarm transfer when local .torrent file is available
        if lock_unpoisoned(&self.session).is_paused() {
            return Err(ReaderCoreError::DownloadFailed(
                "P2P downloads are halted while the privacy kill-switch is active".into(),
            ));
        }
        if let Some(ref tp) = req.hot_v2_torrent_path {
            if tp.is_file() {
                self.enter_download_phase(job, control, DownloadState::FetchingHot, 20.0)?;

                match self.download_via_local_torrent(tp, req, &hot_peers, job, control) {
                    Ok(bytes) => return Ok((bytes, "hot-v2".to_owned())),
                    Err(err) => {
                        warn!(%err, "local Hot v2 torrent transfer failed; trying fallbacks");
                        errors.push(format!("hot-v2-torrent: {err}"));
                    }
                }
            }
        }

        // Tier 2: Live BitTorrent v2 Magnet over Mainline DHT (standalone files only; container/.rpk
        // members proceed straight to 1-piece surgical slicing in Tier 3 so we never fetch a whole pack).
        if !is_container_member {
            if let Some(ref v2_hash) = req.doc.v2_infohash {
                let matching_v2_trackers = collect_matching_trackers(
                    &req.fallback_sources,
                    req.doc.retrieval_json.as_deref(),
                    Some(v2_hash),
                    None,
                );
                let is_nostr_v2 = req.fallback_sources.iter().any(|m| {
                    m.source_kind == "nostr" && m.v2_infohash.as_deref() == Some(v2_hash.as_str())
                });
                if let Some(magnet) =
                    build_v2_magnet_uri(v2_hash, req.doc.oa_pdf_url.as_deref(), &matching_v2_trackers)
                {
                    let has_fallback = req.doc.retrieval_json.is_some()
                        || req.doc.v1_infohash.is_some()
                        || req.doc.oa_pdf_url.is_some();
                    let timeout = if has_fallback {
                        Duration::from_secs(12)
                    } else {
                        Duration::from_secs(30)
                    };

                    self.enter_download_phase(job, control, DownloadState::FetchingMagnet, 30.0)?;

                    match self.download_via_magnet_uri(
                        &magnet,
                        &hot_peers,
                        req.doc.file_sha256.as_deref(),
                        &req.doc.format,
                        &format!("{}-v2", job.job_id),
                        timeout,
                        Some((job, control)),
                    ) {
                        Ok(bytes) => {
                            let tier = if is_nostr_v2 {
                                "nostr-bt-promoted"
                            } else {
                                "hot-v2-magnet"
                            };
                            return Ok((bytes, tier.to_owned()));
                        }
                        Err(err) => {
                            warn!(%err, "Hot v2 magnet transfer failed; trying fallbacks");
                            errors.push(format!("hot-v2-magnet: {err}"));
                        }
                    }
                }
            }
        }

        // Tier 3: Surgical 1-piece container / `.rpk` solid-pack slice -> Hot v2 promotion
        // (supports local shard `.rpk`, live BEP 3 P2P wire slicing, and HTTP `Range:` static mirror slicing).
        if let Some(record) = container_record {
            self.enter_download_phase(job, control, DownloadState::SlicingCold, 45.0)?;

            // 3a. Fast-path local shard `.rpk` slice when curator shard is already on disk.
            if let Ok(Some(bytes)) = self.try_slice_container_from_local_shard(&record) {
                return Ok((bytes, "rpk-local-slice".to_owned()));
            }

            // 3b. Live P2P BEP 3 wire slicing / libtorrent selective piece download via HybridArchiveClient.
            let should_try_p2p = !cold_peers.is_empty()
                || !hot_peers.is_empty()
                || req.cold_torrent_path.as_ref().is_some_and(|p| p.is_file())
                || (!self.loopback_mode && record.v1_infohash.is_some());
            if should_try_p2p {
                if lock_unpoisoned(&self.session).is_paused() {
                    return Err(ReaderCoreError::DownloadFailed(
                        "P2P downloads are halted while the privacy kill-switch is active".into(),
                    ));
                }
                let cas_dir = self.slicer_cas_dir();
                let cfg = build_session_config(&lock_unpoisoned(&self.settings), self.loopback_mode);
                match HybridArchiveClient::new(&cas_dir, &cfg) {
                    Ok(client) => {
                        let mut fetch_req = FetchRequest::from_record(record.clone());
                        fetch_req.hot_peers = hot_peers.clone();
                        fetch_req.cold_peers = cold_peers.clone();
                        let mut codec_peers = hot_peers.clone();
                        for p in &cold_peers {
                            if !codec_peers.contains(p) {
                                codec_peers.push(*p);
                            }
                        }
                        fetch_req.pinned_codecs = self.collect_pinned_codec_hints(&codec_peers);
                        fetch_req.codec_http_fetcher = Some(Arc::new(self.make_codec_http_fetcher()));
                        if let Some(ref cp) = req.cold_torrent_path {
                            if cp.is_file() {
                                fetch_req.cold_torrent_bytes = Some(fs::read(cp)?);
                            }
                        }
                        if let Some(ref oa_url) = req.doc.oa_pdf_url {
                            let trimmed = oa_url.trim();
                            if !trimmed.is_empty() && !is_rpk_container_url(trimmed) {
                                fetch_req.web_seeds.push(trimmed.to_owned());
                            }
                        }
                        let has_static_rpk_mirror = record.container_type == ContainerType::RaivoPack
                            && (req.doc.oa_pdf_url.is_some()
                                || !self.collect_curator_mirror_roots(&[]).is_empty());
                        if has_static_rpk_mirror && cold_peers.is_empty() && hot_peers.is_empty() {
                            fetch_req.hot_timeout = Duration::from_secs(3);
                            fetch_req.cold_timeout = Duration::from_secs(4);
                        } else {
                            fetch_req.hot_timeout = Duration::from_secs(6);
                            fetch_req.cold_timeout = Duration::from_secs(12);
                        }

                        match client.fetch_or_promote(&fetch_req) {
                            Ok(fetched) => {
                                let bytes = fs::read(&fetched.saved_path)?;
                                let tier = match fetched.tier {
                                    FetchTier::LocalCache => "local-cache",
                                    FetchTier::HotSwarmV2 => "hot-v2",
                                    FetchTier::ColdSlicedAndPromoted => "cold-v1-promoted",
                                };
                                return Ok((bytes, tier.to_owned()));
                            }
                            Err(err) => {
                                warn!(%err, "Cold P2P surgical slice failed; trying HTTP Range mirror slice");
                                errors.push(format!("cold-p2p-slice: {err}"));
                            }
                        }
                    }
                    Err(err) => {
                        errors.push(format!("cold-v1-client: {err}"));
                    }
                }
            }

            // 3c. Zero-backend 1-piece HTTP `Range:` slice from static curator mirror / WebSeed
            // (GitHub Pages, Cloudflare R2, Tor Onion) with strict SHA-1 piece & SHA-256 codec/book verification.
            match self.slice_container_from_http_range(&record, req) {
                Ok(bytes) => return Ok((bytes, "rpk-http-range-promoted".to_owned())),
                Err(err) => {
                    warn!(%err, "HTTP Range 1-piece container slice failed; trying remaining fallbacks");
                    errors.push(format!("rpk-http-range: {err}"));
                }
            }
        }

        // Tier 4: Existing Legacy BitTorrent v1 Magnet over Mainline DHT (auto-promoted to Hot v2!)
        if !is_container_member {
            if let Some(ref v1_hash) = req.doc.v1_infohash {
                let matching_v1_trackers = collect_matching_trackers(
                    &req.fallback_sources,
                    req.doc.retrieval_json.as_deref(),
                    None,
                    Some(v1_hash),
                );
                let is_nostr_v1 = req.fallback_sources.iter().any(|m| {
                    m.source_kind == "nostr" && m.v1_infohash.as_deref() == Some(v1_hash.as_str())
                });
                if let Some(magnet) =
                    build_v1_magnet_uri(v1_hash, req.doc.oa_pdf_url.as_deref(), &matching_v1_trackers)
                {
                    let has_fallback = req.doc.oa_pdf_url.is_some();
                    let timeout = if has_fallback {
                        Duration::from_secs(15)
                    } else {
                        Duration::from_secs(30)
                    };

                    self.enter_download_phase(job, control, DownloadState::FetchingMagnet, 55.0)?;

                    let mut magnet_peers = cold_peers.clone();
                    magnet_peers.extend_from_slice(&hot_peers);
                    match self.download_via_magnet_uri(
                        &magnet,
                        &magnet_peers,
                        req.doc.file_sha256.as_deref(),
                        &req.doc.format,
                        &format!("{}-v1", job.job_id),
                        timeout,
                        Some((job, control)),
                    ) {
                        Ok(bytes) => {
                            let tier = if is_nostr_v1 {
                                "nostr-bt-promoted"
                            } else {
                                "legacy-v1-magnet"
                            };
                            return Ok((bytes, tier.to_owned()));
                        }
                        Err(err) => {
                            warn!(%err, "Legacy v1 magnet transfer failed; trying fallbacks");
                            errors.push(format!("legacy-v1-magnet: {err}"));
                        }
                    }
                }
            }
        }

        // Tier 5: Direct Open-Access HTTPS / WebSeed / OPDS download
        // Automatically promoted to a standalone BitTorrent v2 Hot swarm on completion!
        if let Some(ref oa_url) = req.doc.oa_pdf_url {
            let trimmed = oa_url.trim();
            if !trimmed.is_empty() && !is_rpk_container_url(trimmed) {
                self.enter_download_phase(job, control, DownloadState::FetchingOpenAccess, 65.0)?;

                let matching_opds_id = req
                    .fallback_sources
                    .iter()
                    .find(|m| m.oa_pdf_url.as_deref().map(str::trim) == Some(trimmed))
                    .and_then(|m| m.opds_catalog_id.as_deref());
                let (u, p) = self.opds_credentials_for(matching_opds_id, trimmed);

                match self.download_via_open_access_url_with_auth(
                    trimmed,
                    req.doc.file_sha256.as_deref(),
                    &req.doc.format,
                    u.as_deref(),
                    p.as_deref(),
                    Some((job, control)),
                ) {
                    Ok(bytes) => {
                        let tier = if matching_opds_id.is_some() {
                            "opds-promoted"
                        } else {
                            "open-access-promoted"
                        };
                        return Ok((bytes, tier.to_owned()));
                    }
                    Err(err) => {
                        warn!(url = %trimmed, %err, "Open-access HTTPS download failed");
                        errors.push(format!("open-access: {err}"));
                    }
                }
            }
        }

        // Tier 6: Multi-Source Mirror Cascade (alternate curators, Nostr NIP-35 torrents & external OPDS 1.2/2.0 mirrors,
        // including 1-hop OPDS entry link resolution such as Project Gutenberg `/ebooks/<id>.opds`).
        let mut all_peers = hot_peers;
        all_peers.extend(cold_peers);
        for (idx, mirror) in req.fallback_sources.iter().enumerate() {
            let expected_fmt = if mirror.format.trim().is_empty() {
                req.doc.format.as_str()
            } else {
                mirror.format.as_str()
            };
            let expected_sha = mirror
                .file_sha256
                .as_deref()
                .or(req.doc.file_sha256.as_deref());

            // 6a. Alternate BitTorrent v2 magnet
            if let Some(ref v2h) = mirror.v2_infohash {
                if req.doc.v2_infohash.as_deref() != Some(v2h.as_str()) {
                    if let Some(magnet) =
                        build_v2_magnet_uri(v2h, mirror.oa_pdf_url.as_deref(), &mirror.trackers)
                    {
                        self.enter_download_phase(job, control, DownloadState::FetchingMagnet, 70.0)?;
                        match self.download_via_magnet_uri(
                            &magnet,
                            &all_peers,
                            expected_sha,
                            expected_fmt,
                            &format!("{}-fb-v2-{idx}", job.job_id),
                            Duration::from_secs(12),
                            Some((job, control)),
                        ) {
                            Ok(bytes) => {
                                let tier = if mirror.source_kind == "nostr" {
                                    "nostr-bt-promoted"
                                } else {
                                    "hot-v2-magnet"
                                };
                                return Ok((bytes, tier.to_owned()));
                            }
                            Err(err) => errors.push(format!("mirror({})-v2: {err}", mirror.source_label)),
                        }
                    }
                }
            }

            // 6b. Alternate Legacy BitTorrent v1 magnet
            if let Some(ref v1h) = mirror.v1_infohash {
                if req.doc.v1_infohash.as_deref() != Some(v1h.as_str()) {
                    if let Some(magnet) =
                        build_v1_magnet_uri(v1h, mirror.oa_pdf_url.as_deref(), &mirror.trackers)
                    {
                        self.enter_download_phase(job, control, DownloadState::FetchingMagnet, 74.0)?;
                        match self.download_via_magnet_uri(
                            &magnet,
                            &all_peers,
                            expected_sha,
                            expected_fmt,
                            &format!("{}-fb-v1-{idx}", job.job_id),
                            Duration::from_secs(12),
                            Some((job, control)),
                        ) {
                            Ok(bytes) => {
                                let tier = if mirror.source_kind == "nostr" {
                                    "nostr-bt-promoted"
                                } else {
                                    "legacy-v1-magnet"
                                };
                                return Ok((bytes, tier.to_owned()));
                            }
                            Err(err) => errors.push(format!("mirror({})-v1: {err}", mirror.source_label)),
                        }
                    }
                }
            }

            // 6c. Alternate direct open-access / OPDS acquisition URL
            if let Some(ref alt_url) = mirror.oa_pdf_url {
                let trimmed = alt_url.trim();
                if !trimmed.is_empty() && req.doc.oa_pdf_url.as_deref().map(str::trim) != Some(trimmed) {
                    let (auth_user, auth_pass) =
                        self.opds_credentials_for(mirror.opds_catalog_id.as_deref(), trimmed);
                    self.enter_download_phase(job, control, DownloadState::FetchingOpenAccess, 78.0)?;
                    match self.download_via_open_access_url_with_auth(
                        trimmed,
                        expected_sha,
                        expected_fmt,
                        auth_user.as_deref(),
                        auth_pass.as_deref(),
                        Some((job, control)),
                    ) {
                        Ok(bytes) => {
                            let tier = if mirror.source_kind == "opds" {
                                "opds-promoted"
                            } else {
                                "open-access-promoted"
                            };
                            return Ok((bytes, tier.to_owned()));
                        }
                        Err(err) => errors.push(format!("mirror({})-url: {err}", mirror.source_label)),
                    }
                }
            }

            // 6d. 1-hop OPDS entry acquisition resolution (e.g. Gutenberg `/ebooks/84.opds`)
            if let Some(ref entry_url) = mirror.opds_entry_url {
                let trimmed_entry = entry_url.trim();
                if !trimmed_entry.is_empty() {
                    let (entry_user, entry_pass) =
                        self.opds_credentials_for(mirror.opds_catalog_id.as_deref(), trimmed_entry);
                    self.enter_download_phase(job, control, DownloadState::FetchingOpenAccess, 80.0)?;
                    match self.resolve_http_proxy_policy().and_then(|proxy| {
                        resolve_opds_acquisition_url(
                            trimmed_entry,
                            expected_fmt,
                            entry_user.as_deref(),
                            entry_pass.as_deref(),
                            proxy.as_deref(),
                            Duration::from_secs(12),
                        )
                    }) {
                        Ok((resolved_url, resolved_fmt)) => {
                            let (dl_user, dl_pass) = self
                                .opds_credentials_for(mirror.opds_catalog_id.as_deref(), &resolved_url);
                            match self.download_via_open_access_url_with_auth(
                                &resolved_url,
                                expected_sha,
                                &resolved_fmt,
                                dl_user.as_deref(),
                                dl_pass.as_deref(),
                                Some((job, control)),
                            ) {
                                Ok(bytes) => return Ok((bytes, "opds-promoted".to_owned())),
                                Err(err) => {
                                    errors.push(format!("mirror({})-opds-dl: {err}", mirror.source_label))
                                }
                            }
                        }
                        Err(err) => {
                            errors.push(format!("mirror({})-opds-resolve: {err}", mirror.source_label))
                        }
                    }
                }
            }
        }

        let detail = if errors.is_empty() {
            "no hot v2 torrent, magnet infohash, cold container slice, open-access URL, or cached copy available for this work".to_owned()
        } else {
            format!("all download tiers failed ({})", errors.join("; "))
        };
        Err(ReaderCoreError::DownloadFailed(detail))
    }

    fn poll_torrent_with_control(
        &self,
        session: &Arc<LibtorrentSession>,
        handle_id: i64,
        timeout: Duration,
        job: &mut DownloadJob,
        control: &Arc<DownloadControl>,
    ) -> Result<(), ReaderCoreError> {
        control.set_active_handle(Some((Arc::clone(session), handle_id)));
        let mut active_deadline = Instant::now() + timeout;
        let mut was_paused = false;
        loop {
            if control.is_cancelled() {
                control.set_active_handle(None);
                return Err(ReaderCoreError::DownloadFailed("download cancelled".into()));
            }
            if control.is_paused() {
                if !was_paused {
                    was_paused = true;
                    let _ = session.pause_torrent(handle_id);
                    job.state = DownloadState::Paused;
                    job.download_rate_bps = 0;
                    job.upload_rate_bps = 0;
                    job.updated_at = now_unix_secs();
                    self.record_job(job);
                }
                std::thread::sleep(Duration::from_millis(100));
                active_deadline += Duration::from_millis(100);
                continue;
            }
            if was_paused {
                was_paused = false;
                let _ = session.resume_torrent(handle_id);
                job.state = control.last_active_state();
                job.updated_at = now_unix_secs();
                self.record_job(job);
            }

            if let Ok(st) = session.status(handle_id) {
                job.download_rate_bps = st.download_payload_rate.max(0) as u64;
                job.upload_rate_bps = st.upload_payload_rate.max(0) as u64;
                job.active_peers = st.num_peers.max(0) as u32;
                job.active_seeds = st.num_seeds.max(0) as u32;
                job.bytes_downloaded = st.total_wanted_done;
                job.pieces_done = st.have_pieces;
                job.pieces_total = st.num_pieces;
                if st.total_wanted > 0 {
                    job.total_bytes = Some(st.total_wanted);
                    let ratio = (st.total_wanted_done as f64 / st.total_wanted as f64).clamp(0.0, 1.0);
                    job.progress_percent = (10.0 + ratio * 79.0) as f32;
                } else if st.num_pieces > 0 {
                    let ratio = (st.have_pieces as f64 / st.num_pieces as f64).clamp(0.0, 1.0);
                    job.progress_percent = (10.0 + ratio * 79.0) as f32;
                }
                job.updated_at = now_unix_secs();
                self.record_job(job);
                if st.is_seeding || st.is_finished {
                    control.set_active_handle(None);
                    return Ok(());
                }
            }
            if Instant::now() >= active_deadline {
                control.set_active_handle(None);
                return Err(ReaderCoreError::DownloadFailed(
                    "torrent download timed out".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    fn download_via_local_torrent(
        &self,
        tp: &Path,
        req: &DownloadRequest,
        hot_peers: &[SocketAddr],
        job: &mut DownloadJob,
        control: &Arc<DownloadControl>,
    ) -> Result<Vec<u8>, ReaderCoreError> {
        let tbytes = fs::read(tp)?;
        let dl_tmp = self.data_dir.join("tmp_downloads").join(&job.job_id);
        fs::create_dir_all(&dl_tmp)?;
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let hid = session.add_torrent_bytes(&tbytes, &dl_tmp, false, false, false)?;
        if let Some(ref oa_url) = req.doc.oa_pdf_url {
            let _ = session.add_url_seed(hid, oa_url);
        }
        for peer in hot_peers {
            let _ = session.connect_peer(hid, &peer.ip().to_string(), peer.port());
        }
        let wait_res =
            self.poll_torrent_with_control(&session, hid, Duration::from_secs(15), job, control);
        let _ = session.remove_torrent(hid, false);
        if let Err(err) = wait_res {
            let _ = fs::remove_dir_all(&dl_tmp);
            return Err(err);
        }
        let downloaded = find_best_downloaded_file(
            &dl_tmp,
            req.doc.file_sha256.as_deref(),
            &req.doc.format,
        );
        let bytes = match downloaded.and_then(|p| fs::read(&p).map_err(Into::into)) {
            Ok(b) => b,
            Err(err) => {
                let _ = fs::remove_dir_all(&dl_tmp);
                return Err(err);
            }
        };
        let _ = fs::remove_dir_all(&dl_tmp);
        verify_optional_sha256(&bytes, req.doc.file_sha256.as_deref())?;
        Ok(bytes)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn download_via_magnet_uri(
        &self,
        magnet_uri: &str,
        peers: &[SocketAddr],
        expected_sha256: Option<&str>,
        expected_format: &str,
        sub_job_id: &str,
        timeout: Duration,
        progress: Option<(&mut DownloadJob, &Arc<DownloadControl>)>,
    ) -> Result<Vec<u8>, ReaderCoreError> {
        let dl_tmp = self.data_dir.join("tmp_downloads").join(sub_job_id);
        fs::create_dir_all(&dl_tmp)?;
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let hid = session.add_magnet_uri(magnet_uri, &dl_tmp, false, false)?;
        for peer in peers {
            let _ = session.connect_peer(hid, &peer.ip().to_string(), peer.port());
        }
        let wait_res = match progress {
            Some((job, control)) => {
                self.poll_torrent_with_control(&session, hid, timeout, job, control)
            }
            None => session
                .wait_for_seeding(hid, timeout)
                .map(|_| ())
                .map_err(Into::into),
        };
        let _ = session.remove_torrent(hid, false);
        if let Err(err) = wait_res {
            let _ = fs::remove_dir_all(&dl_tmp);
            return Err(err);
        }

        let downloaded = find_best_downloaded_file(&dl_tmp, expected_sha256, expected_format);
        let bytes = match downloaded.and_then(|p| fs::read(&p).map_err(Into::into)) {
            Ok(b) => b,
            Err(err) => {
                let _ = fs::remove_dir_all(&dl_tmp);
                return Err(err);
            }
        };
        let _ = fs::remove_dir_all(&dl_tmp);
        verify_optional_sha256(&bytes, expected_sha256)?;
        Ok(bytes)
    }

    pub(super) fn download_via_open_access_url_with_auth(
        &self,
        url: &str,
        expected_sha256: Option<&str>,
        expected_format: &str,
        username: Option<&str>,
        password: Option<&str>,
        mut progress: Option<(&mut DownloadJob, &Arc<DownloadControl>)>,
    ) -> Result<Vec<u8>, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let auth = username
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|u| (u, password.filter(|s| !s.is_empty())));
        let mut last_emit = Instant::now();
        let mut last_bytes = 0u64;
        let mut on_progress = |downloaded: u64, total: Option<u64>| -> Result<(), String> {
            let Some((ref mut job, control)) = progress.as_mut() else {
                return Ok(());
            };
            if control.is_cancelled() {
                return Err("download cancelled".to_owned());
            }
            let mut was_paused = false;
            while control.is_paused() {
                if control.is_cancelled() {
                    return Err("download cancelled".to_owned());
                }
                if !was_paused {
                    was_paused = true;
                    job.state = DownloadState::Paused;
                    job.download_rate_bps = 0;
                    job.upload_rate_bps = 0;
                    job.updated_at = now_unix_secs();
                    self.record_job(job);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if was_paused {
                job.state = control.last_active_state();
                last_emit = Instant::now();
                last_bytes = downloaded;
            }
            let now = Instant::now();
            let elapsed = now.duration_since(last_emit).as_secs_f64();
            let done_all = total.is_some_and(|t| t > 0 && downloaded >= t);
            if elapsed >= 0.12 || done_all {
                if elapsed > 0.001 && downloaded >= last_bytes {
                    job.download_rate_bps = ((downloaded - last_bytes) as f64 / elapsed) as u64;
                }
                job.bytes_downloaded = downloaded;
                if let Some(t) = total {
                    job.total_bytes = Some(t);
                    if t > 0 {
                        let ratio = (downloaded as f64 / t as f64).clamp(0.0, 1.0);
                        job.progress_percent = (10.0 + ratio * 79.0) as f32;
                    }
                } else {
                    job.progress_percent = job.progress_percent.clamp(65.0, 85.0);
                }
                job.updated_at = now_unix_secs();
                self.record_job(job);
                last_emit = now;
                last_bytes = downloaded;
            }
            Ok(())
        };

        let bytes = fetch_url_bytes_with_progress(
            url,
            socks5_proxy.as_deref(),
            Duration::from_secs(45),
            MAX_OPEN_ACCESS_BOOK_BYTES,
            Some("*/*"),
            auth,
            &mut on_progress,
        )?;
        if bytes.is_empty() {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "open-access URL '{url}' returned an empty response"
            )));
        }
        verify_optional_sha256(&bytes, expected_sha256)?;
        validate_book_magic_header(&bytes, expected_format, url)?;
        Ok(bytes)
    }

    /// Imports a local book file (`.rbk`, `.rbook`, `.epub`, `.pdf`, `.fb2`, `.fb2.zip`, `.cbz`,
    /// `.cbr`, `.djvu`, `.mobi`, `.azw3`, `.txt`) directly into the rolling cache & Hot v2 seeder.
    pub fn list_downloads(&self) -> Vec<DownloadJob> {
        let mut jobs: Vec<DownloadJob> = lock_unpoisoned(&self.downloads).values().cloned().collect();
        jobs.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        jobs
    }

    /// Slices a single book directly from a locally stored curator `.rpk`/container file when
    /// one of the user's subscribed curators has a matching local shard on disk.
    fn try_slice_container_from_local_shard(
        &self,
        record: &ContainerOffsetRecord,
    ) -> Result<Option<Vec<u8>>, ReaderCoreError> {
        let pack_names = collect_container_rel_names(record);
        if pack_names.is_empty() {
            return Ok(None);
        }
        let subs = lock_unpoisoned(&self.subscriptions).subscriptions.clone();
        let mut candidate_paths: Vec<PathBuf> = Vec::new();
        for sub in subs.into_iter().filter(|s| s.enabled) {
            if let Some(ref shard_dir) = sub.local_shard_dir {
                for pack_name in &pack_names {
                    for p in [
                        shard_dir.join("packs").join(pack_name),
                        shard_dir.join(pack_name),
                    ] {
                        if p.is_file() && !candidate_paths.contains(&p) {
                            candidate_paths.push(p);
                        }
                    }
                }
            }
        }
        if candidate_paths.is_empty() {
            return Ok(None);
        }

        let piece_len = u64::from(record.piece_length);
        if piece_len == 0 || record.end_piece < record.start_piece {
            return Ok(None);
        }
        let start_byte = u64::from(record.start_piece).saturating_mul(piece_len);
        let end_excl = u64::from(record.end_piece)
            .saturating_add(1)
            .saturating_mul(piece_len);

        for path in candidate_paths {
            let Ok(mut f) = fs::File::open(&path) else {
                continue;
            };
            let Ok(meta) = f.metadata() else { continue };
            let file_len = meta.len();
            if start_byte >= file_len {
                continue;
            }
            let clamped_end = end_excl.min(file_len);
            let want_len = (clamped_end - start_byte) as usize;
            if want_len == 0 || want_len > 64 * 1024 * 1024 {
                continue;
            }
            if f.seek(SeekFrom::Start(start_byte)).is_err() {
                continue;
            }
            let mut piece_bytes = vec![0u8; want_len];
            if f.read_exact(&mut piece_bytes).is_err() {
                continue;
            }
            // Optional inline Piece 0 fallback reader closure
            let p0_path = path.clone();
            let piece0_loader = move || -> Option<Vec<u8>> {
                let mut pf = fs::File::open(&p0_path).ok()?;
                let p0_len = (piece_len.min(file_len)) as usize;
                let mut buf = vec![0u8; p0_len];
                pf.read_exact(&mut buf).ok()?;
                Some(buf)
            };
            if let Ok(bytes) =
                self.extract_verified_container_from_pieces(record, &piece_bytes, &piece0_loader)
            {
                return Ok(Some(bytes));
            }
        }
        Ok(None)
    }

    /// Performs a surgical 1–2 piece HTTP `Range:` slice against static curator mirrors
    /// (GitHub Pages, Cloudflare R2, S3, Tor Onion), strictly verifying SHA-1 piece digests,
    /// auto-fetching pinned Stage A/B codecs (`root_manifest.json`), and verifying final SHA-256.
    fn slice_container_from_http_range(
        &self,
        record: &ContainerOffsetRecord,
        req: &DownloadRequest,
    ) -> Result<Vec<u8>, ReaderCoreError> {
        let piece_len = u64::from(record.piece_length);
        if piece_len == 0 || record.end_piece < record.start_piece {
            return Err(ReaderCoreError::InvalidRequest(
                "invalid container piece span for HTTP Range slice".into(),
            ));
        }
        let start_byte = u64::from(record.start_piece).saturating_mul(piece_len);
        let raw_end_excl = u64::from(record.end_piece)
            .saturating_add(1)
            .saturating_mul(piece_len);
        let clamped_end_excl = if record.torrent_total_length > 0 {
            raw_end_excl.min(record.torrent_total_length)
        } else {
            raw_end_excl
        };
        if clamped_end_excl <= start_byte {
            return Err(ReaderCoreError::InvalidRequest(
                "empty HTTP Range span for container slice".into(),
            ));
        }
        let range_end_incl = clamped_end_excl - 1;
        let max_slice_bytes = ((clamped_end_excl - start_byte) as usize)
            .saturating_add(4096)
            .min(64 * 1024 * 1024);

        let socks5_proxy = self.resolve_http_proxy_policy()?;

        let mut candidate_urls: Vec<String> = Vec::new();
        if let Some(ref oa_url) = req.doc.oa_pdf_url {
            let clean = oa_url.trim();
            if (clean.starts_with("http://") || clean.starts_with("https://"))
                && !candidate_urls.iter().any(|u| u == clean)
            {
                candidate_urls.push(clean.to_owned());
            }
        }
        let pack_names = collect_container_rel_names(record);
        if !pack_names.is_empty() {
            let mirror_roots = self.collect_curator_mirror_roots(&[]);
            for root in &mirror_roots {
                let base = root.trim_end_matches('/');
                for pack_name in &pack_names {
                    for rel in [format!("packs/{pack_name}"), pack_name.clone()] {
                        let cand = format!("{base}/{rel}");
                        if !candidate_urls.iter().any(|u| u == &cand) {
                            candidate_urls.push(cand);
                        }
                    }
                }
            }
        }
        if candidate_urls.is_empty() {
            return Err(ReaderCoreError::DownloadFailed(
                "no static HTTP/Tor mirror URL available for container Range slice".into(),
            ));
        }

        let mut last_err = String::new();
        for url in candidate_urls {
            match fetch_url_range_bytes(
                &url,
                start_byte,
                range_end_incl,
                socks5_proxy.as_deref(),
                Duration::from_secs(20),
                max_slice_bytes,
            ) {
                Ok(piece_bytes) => {
                    let p0_url = url.clone();
                    let p0_proxy = socks5_proxy.clone();
                    let p0_end = if record.torrent_total_length > 0 {
                        piece_len.min(record.torrent_total_length).saturating_sub(1)
                    } else {
                        piece_len.saturating_sub(1)
                    };
                    let piece0_loader = move || -> Option<Vec<u8>> {
                        fetch_url_range_bytes(
                            &p0_url,
                            0,
                            p0_end,
                            p0_proxy.as_deref(),
                            Duration::from_secs(15),
                            (piece_len as usize).saturating_add(4096),
                        )
                        .ok()
                    };
                    match self.extract_verified_container_from_pieces(
                        record,
                        &piece_bytes,
                        &piece0_loader,
                    ) {
                        Ok(book_bytes) => {
                            info!(
                                url = %url,
                                start_piece = record.start_piece,
                                end_piece = record.end_piece,
                                range_bytes = piece_bytes.len(),
                                extracted_bytes = book_bytes.len(),
                                "sliced canonical book via 1-piece HTTP Range from static .rpk mirror"
                            );
                            return Ok(book_bytes);
                        }
                        Err(err) => {
                            warn!(url = %url, %err, "rejected invalid HTTP Range slice");
                            last_err = format!("{url}: {err}");
                        }
                    }
                }
                Err(err) => {
                    last_err = format!("{url}: {err}");
                }
            }
        }

        Err(ReaderCoreError::DownloadFailed(format!(
            "HTTP Range container slice failed ({last_err})"
        )))
    }

    fn extract_verified_container_from_pieces<F>(
        &self,
        record: &ContainerOffsetRecord,
        combined_pieces: &[u8],
        piece0_loader: &F,
    ) -> Result<Vec<u8>, ReaderCoreError>
    where
        F: Fn() -> Option<Vec<u8>>,
    {
        let piece_len = record.piece_length as usize;
        if piece_len == 0 {
            return Err(ReaderCoreError::InvalidRequest("zero piece_length".into()));
        }

        // Strict per-piece SHA-1 verification against the signed catalog record.
        if !record.piece_sha1_list.is_empty() {
            for (idx, expected_sha1) in record.piece_sha1_list.iter().enumerate() {
                let start = idx * piece_len;
                let end = ((idx + 1) * piece_len).min(combined_pieces.len());
                if start >= combined_pieces.len() {
                    return Err(ReaderCoreError::DownloadFailed(format!(
                        "short piece buffer: missing piece index {} (got {} bytes)",
                        record.start_piece as usize + idx,
                        combined_pieces.len()
                    )));
                }
                let actual: [u8; 20] = Sha1::digest(&combined_pieces[start..end]).into();
                if actual != *expected_sha1 {
                    return Err(ReaderCoreError::DownloadFailed(format!(
                        "piece {} SHA-1 mismatch (expected {}, got {})",
                        record.start_piece as usize + idx,
                        hex::encode(expected_sha1),
                        hex::encode(actual)
                    )));
                }
            }
        }

        let cas = CasStore::open(self.slicer_cas_dir())
            .map_err(|e| ReaderCoreError::DownloadFailed(format!("open slicer CAS: {e}")))?;

        let attempted_codecs: Mutex<HashSet<[u8; 32]>> = Mutex::new(HashSet::new());

        let cas_dict_resolver = |dict_sha256: &[u8; 32]| -> Option<Vec<u8>> {
            let sha_hex = hex::encode(dict_sha256);
            if let Some(cached) = cas.get_rpk_dict_by_sha256(&sha_hex).ok().flatten() {
                return Some(cached);
            }
            // Fast path: check subscribed curators' local shard `codecs/` folder.
            if let Some(local_bytes) = self.find_local_shard_codec_bytes(&sha_hex, "zdict") {
                let _ = cas.put_rpk_dict(&local_bytes, record.v1_infohash.as_deref());
                return Some(local_bytes);
            }
            if !lock_unpoisoned(&attempted_codecs).insert(*dict_sha256) {
                return None;
            }
            if self.ensure_pinned_codec(&sha_hex, &[]).is_ok() {
                return cas.get_rpk_dict_by_sha256(&sha_hex).ok().flatten();
            }
            None
        };

        let cas_neural_resolver = |model_sha256: &[u8; 32]| -> Option<Arc<RnlmModel>> {
            let sha_hex = hex::encode(model_sha256);
            if let Ok(path) = cas.neural_model_sha256_path(&sha_hex) {
                if path.is_file() {
                    if let Ok(bytes) = fs::read(&path) {
                        if hex::encode(Sha256::digest(&bytes)) == sha_hex {
                            if let Ok(model) = RnlmModel::from_bytes(&bytes) {
                                return Some(Arc::new(model));
                            }
                        }
                    }
                }
            }
            if let Some(local_bytes) = self.find_local_shard_codec_bytes(&sha_hex, "rnlm") {
                let _ = cas.put_verified_neural_model(
                    &sha_hex,
                    local_bytes.len() as u64,
                    &local_bytes,
                );
                if let Ok(model) = RnlmModel::from_bytes(&local_bytes) {
                    return Some(Arc::new(model));
                }
            }
            if !lock_unpoisoned(&attempted_codecs).insert(*model_sha256) {
                return None;
            }
            if self.ensure_pinned_codec(&sha_hex, &[]).is_ok() {
                if let Ok(path) = cas.neural_model_sha256_path(&sha_hex) {
                    if let Ok(bytes) = fs::read(&path) {
                        if let Ok(model) = RnlmModel::from_bytes(&bytes) {
                            return Some(Arc::new(model));
                        }
                    }
                }
            }
            None
        };

        let cached_swarm_dict = record
            .v1_infohash
            .as_deref()
            .and_then(|ih| cas.get_rpk_dict_for_swarm(ih).ok().flatten());
        let pieces_count = (record.end_piece - record.start_piece + 1) as usize;
        let dummy_peer: SocketAddr = "127.0.0.1:0".parse().unwrap();

        match extract_and_verify_payload_with_codec_resolvers(
            record,
            combined_pieces,
            combined_pieces.len() as u64,
            pieces_count,
            dummy_peer,
            cached_swarm_dict.as_deref(),
            &cas_dict_resolver,
            &cas_neural_resolver,
        ) {
            Ok(outcome) => Ok(outcome.bytes),
            Err(first_err) => {
                // Lazy inline Piece 0 dictionary fallback for self-contained inline-dict `.rpk` files.
                let can_try_p0 = record.container_type == ContainerType::RaivoPack
                    && record.compression_flag == CompressionFlag::ZstdDict
                    && cached_swarm_dict.is_none()
                    && record.start_piece > 0;
                if !can_try_p0 {
                    return Err(ReaderCoreError::DownloadFailed(format!(
                        "container extraction failed: {first_err}"
                    )));
                }
                let Some(p0) = piece0_loader() else {
                    return Err(ReaderCoreError::DownloadFailed(format!(
                        "container extraction failed ({first_err}) and Piece 0 dictionary fetch failed"
                    )));
                };
                let fallback_dict =
                    if let Ok(Some((_, dict))) = container_index::parse_rpk_dictionary_from_piece0(&p0) {
                        let _ = cas.put_rpk_dict(&dict, record.v1_infohash.as_deref());
                        Some(dict)
                    } else {
                        None
                    };
                let outcome = extract_and_verify_payload_with_codec_resolvers(
                    record,
                    combined_pieces,
                    (combined_pieces.len() + p0.len()) as u64,
                    pieces_count,
                    dummy_peer,
                    fallback_dict.as_deref(),
                    &cas_dict_resolver,
                    &cas_neural_resolver,
                )
                .map_err(|e| ReaderCoreError::DownloadFailed(format!("container extraction failed: {e}")))?;
                Ok(outcome.bytes)
            }
        }
    }

    pub(super) fn record_job(&self, job: &DownloadJob) {
        let mut map = lock_unpoisoned(&self.downloads);
        if let Some(existing) = map.get(&job.job_id) {
            if existing.state == DownloadState::Cancelled && job.state != DownloadState::Cancelled {
                return;
            }
        }
        map.insert(job.job_id.clone(), job.clone());
    }
}

fn new_download_job(job_id: &str, req: &DownloadRequest) -> DownloadJob {
    let now = now_unix_secs();
    DownloadJob {
        job_id: job_id.to_owned(),
        title: req.doc.title.clone(),
        author: req.doc.author.clone(),
        format: req.doc.format.clone(),
        target_sha256: req.doc.file_sha256.clone(),
        state: DownloadState::Queued,
        progress_percent: 0.0,
        source_tier: None,
        error: None,
        completed_book: None,
        updated_at: now,
        bytes_downloaded: 0,
        total_bytes: (req.doc.filesize > 0).then_some(req.doc.filesize),
        download_rate_bps: 0,
        upload_rate_bps: 0,
        active_peers: 0,
        active_seeds: 0,
        pieces_done: 0,
        pieces_total: 0,
        started_at: now,
    }
}

pub(super) fn collect_matching_trackers(
    sources: &[WorkMirrorSource],
    retrieval_json: Option<&str>,
    v2_infohash: Option<&str>,
    v1_infohash: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    for m in sources {
        let matches = (v2_infohash.is_some() && m.v2_infohash.as_deref() == v2_infohash)
            || (v1_infohash.is_some() && m.v1_infohash.as_deref() == v1_infohash);
        if matches {
            for tr in &m.trackers {
                let clean = tr.trim();
                if !clean.is_empty() && !out.iter().any(|existing| existing == clean) {
                    out.push(clean.to_owned());
                }
            }
        }
    }
    if let Some(raw) = retrieval_json {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
            if let Some(arr) = val.get("trackers").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(clean) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if !out.iter().any(|existing| existing == clean) {
                            out.push(clean.to_owned());
                        }
                    }
                }
            }
        }
    }
    out
}

pub(super) fn build_v2_magnet_uri(raw: &str, oa_web_seed: Option<&str>, trackers: &[String]) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut uri = if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        trimmed.to_owned()
    } else {
        let hex_hash = trimmed
            .strip_prefix("urn:btmh:1220")
            .or_else(|| trimmed.strip_prefix("btmh:1220"))
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        if hex_hash.len() != 64 || !hex_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        format!("magnet:?xt=urn:btmh:1220{hex_hash}")
    };
    if let Some(ws) = oa_web_seed.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&ws=");
        uri.push_str(&percent_encode_query_value(ws));
    }
    for tr in trackers.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).take(12) {
        uri.push_str("&tr=");
        uri.push_str(&percent_encode_query_value(tr));
    }
    Some(uri)
}

pub(super) fn build_v1_magnet_uri(raw: &str, oa_web_seed: Option<&str>, trackers: &[String]) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut uri = if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        trimmed.to_owned()
    } else {
        let hex_hash = trimmed
            .strip_prefix("urn:btih:")
            .or_else(|| trimmed.strip_prefix("btih:"))
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        if hex_hash.len() != 40 || !hex_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        format!("magnet:?xt=urn:btih:{hex_hash}")
    };
    if let Some(ws) = oa_web_seed.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&ws=");
        uri.push_str(&percent_encode_query_value(ws));
    }
    for tr in trackers.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).take(12) {
        uri.push_str("&tr=");
        uri.push_str(&percent_encode_query_value(tr));
    }
    Some(uri)
}

fn percent_encode_query_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(super) fn verify_optional_sha256(bytes: &[u8], expected_sha256: Option<&str>) -> Result<(), ReaderCoreError> {
    if let Some(expected) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        let actual = hex::encode(Sha256::digest(bytes));
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "SHA-256 verification failed: expected {expected}, got {actual}"
            )));
        }
    }
    Ok(())
}

fn validate_book_magic_header(
    bytes: &[u8],
    expected_format: &str,
    url: &str,
) -> Result<(), ReaderCoreError> {
    let fmt = expected_format.trim().to_ascii_lowercase();
    if (fmt == "rbk" || fmt == "rbook") && !is_rbk_bytes(bytes) {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid canonical Raivo Book (.rbk) document"
        )));
    }
    if fmt == "pdf" && !bytes.starts_with(b"%PDF-") {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid PDF document"
        )));
    }
    if (fmt == "epub" || fmt == "cbz") && !bytes.starts_with(b"PK\x03\x04") {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid {} archive",
            fmt.to_uppercase()
        )));
    }
    if fmt == "djvu" && !bytes.starts_with(b"AT&TFORM") {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid DjVu document"
        )));
    }
    if fmt == "cbr" && !bytes.starts_with(b"Rar!") {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "open-access URL '{url}' did not return a valid CBR (RAR) archive"
        )));
    }
    if (fmt == "fb2" || fmt == "fb2.zip") && !bytes.starts_with(b"PK\x03\x04") {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
        if !head.contains("<fictionbook") && !head.contains("<?xml") {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "open-access URL '{url}' did not return a valid FictionBook (.fb2) document"
            )));
        }
    }
    if (fmt == "mobi" || fmt == "azw3") && bytes.len() >= 68 {
        let ident = &bytes[60..68];
        if ident != b"BOOKMOBI" && ident != b"TEXtREAd" {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(128)]).to_ascii_lowercase();
            if head.contains("<html") || head.contains("<!doctype html") {
                return Err(ReaderCoreError::DownloadFailed(format!(
                    "open-access URL '{url}' returned an HTML page instead of a {} ebook",
                    fmt.to_uppercase()
                )));
            }
        }
    }
    Ok(())
}

fn collect_regular_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ReaderCoreError> {
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_file() {
            out.push(p);
        } else if p.is_dir() {
            collect_regular_files(&p, out)?;
        }
    }
    Ok(())
}

fn find_best_downloaded_file(
    dir: &Path,
    expected_sha256: Option<&str>,
    expected_format: &str,
) -> Result<PathBuf, ReaderCoreError> {
    let mut files = Vec::new();
    collect_regular_files(dir, &mut files)?;
    if files.is_empty() {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "no downloaded file found under {}",
            dir.display()
        )));
    }
    if files.len() == 1 {
        return Ok(files.remove(0));
    }

    if let Some(target_sha) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        for p in &files {
            if let Ok(bytes) = fs::read(p) {
                let actual = hex::encode(Sha256::digest(&bytes));
                if actual.eq_ignore_ascii_case(target_sha) {
                    return Ok(p.clone());
                }
            }
        }
    }

    let wanted_ext = expected_format.trim().trim_start_matches('.').to_ascii_lowercase();
    if !wanted_ext.is_empty() {
        let mut ext_matches: Vec<(u64, PathBuf)> = files
            .iter()
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case(&wanted_ext))
                    .unwrap_or(false)
            })
            .map(|p| (fs::metadata(p).map(|m| m.len()).unwrap_or(0), p.clone()))
            .collect();
        ext_matches.sort_by_key(|a| std::cmp::Reverse(a.0));
        if let Some((_, best)) = ext_matches.into_iter().next() {
            return Ok(best);
        }
    }

    files.sort_by(|a, b| {
        let la = fs::metadata(a).map(|m| m.len()).unwrap_or(0);
        let lb = fs::metadata(b).map(|m| m.len()).unwrap_or(0);
        lb.cmp(&la)
    });
    Ok(files.remove(0))
}

/// Extracts sanitized candidate relative pack filenames from a [`ContainerOffsetRecord`]
/// (preferring `torrent_file_path`, its basename, and `torrent_name`) while rejecting path traversal.
pub(super) fn collect_container_rel_names(record: &ContainerOffsetRecord) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_clean = |raw: &str| {
        let trimmed = raw.trim().trim_start_matches('/').replace('\\', "/");
        if trimmed.is_empty()
            || trimmed.contains("..")
            || trimmed.starts_with('/')
            || trimmed.contains(':')
        {
            return;
        }
        if !out.iter().any(|existing| existing == &trimmed) {
            out.push(trimmed);
        }
    };

    push_clean(&record.torrent_file_path);
    if let Some(base) = Path::new(&record.torrent_file_path)
        .file_name()
        .and_then(|s| s.to_str())
    {
        push_clean(base);
    }
    push_clean(&record.torrent_name);
    out
}

/// Deserializes a `CatalogDocument.retrieval_json` payload into a full [`ContainerOffsetRecord`],
/// supporting BOTH:
/// 1. Full serialized `ContainerOffsetRecord` JSON (emitted directly by Publisher Studio & `core-distiller`), AND
/// 2. Compact Parquet-compiled JSON emitted by `index-compiler`'s `load_documents_from_parquet`
///    (integer `container_type` / `compression_flag`, `piece_sha1_hex`, inheriting digests from `doc`).
pub(super) fn parse_retrieval_record(doc: &CatalogDocument) -> Option<ContainerOffsetRecord> {
    let raw = doc.retrieval_json.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(full) = serde_json::from_str::<ContainerOffsetRecord>(raw) {
        return Some(full);
    }

    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let ctype_code = obj.get("container_type").and_then(|v| v.as_u64())? as u8;
    let container_type = ContainerType::try_from_u8(ctype_code).ok()?;
    let cflag_code = obj
        .get("compression_flag")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u8;
    let compression_flag = CompressionFlag::try_from_u8(cflag_code).ok()?;

    let piece_length = obj.get("piece_length").and_then(|v| v.as_u64())? as u32;
    let start_piece = obj.get("start_piece").and_then(|v| v.as_u64())? as u32;
    let end_piece = obj.get("end_piece").and_then(|v| v.as_u64())? as u32;
    let global_byte_offset = obj.get("global_byte_offset").and_then(|v| v.as_u64())?;
    let byte_length = obj.get("byte_length").and_then(|v| v.as_u64())?;
    if piece_length == 0 || byte_length == 0 {
        return None;
    }
    let intra_piece_offset = obj
        .get("intra_piece_offset")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| global_byte_offset % u64::from(piece_length)) as u32;
    let uncompressed_length = obj
        .get("uncompressed_length")
        .and_then(|v| v.as_u64())
        .unwrap_or(doc.filesize);
    let torrent_total_length = obj
        .get("torrent_total_length")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let raw_compression_method = obj
        .get("raw_compression_method")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u16;
    let crc32 = obj.get("crc32").and_then(|v| v.as_u64()).map(|n| n as u32);
    let container_byte_offset = obj
        .get("container_byte_offset")
        .and_then(|v| v.as_u64())
        .unwrap_or(global_byte_offset);
    let local_header_offset = obj.get("local_header_offset").and_then(|v| v.as_u64());

    let mut piece_sha1_list: Vec<[u8; 20]> = Vec::new();
    if let Some(hex_str) = obj.get("piece_sha1_hex").and_then(|v| v.as_str()) {
        if let Ok(raw_bytes) = hex::decode(hex_str.trim()) {
            let (chunks, _) = raw_bytes.as_chunks::<20>();
            piece_sha1_list.extend_from_slice(chunks);
        }
    }

    let file_sha256 = obj
        .get("file_sha256")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| doc.file_sha256.clone());

    Some(ContainerOffsetRecord {
        v1_infohash: obj
            .get("v1_infohash")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| doc.v1_infohash.clone()),
        v2_infohash: obj
            .get("v2_infohash")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| doc.v2_infohash.clone()),
        torrent_name: obj
            .get("torrent_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned(),
        torrent_file_index: obj
            .get("torrent_file_index")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0),
        torrent_file_path: obj
            .get("torrent_file_path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned(),
        inner_path: obj
            .get("inner_path")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        container_type,
        file_sha256,
        file_md5: obj
            .get("file_md5")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| doc.file_md5.clone()),
        bt2_merkle_root: obj
            .get("bt2_merkle_root")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| doc.bt2_merkle_root.clone()),
        piece_length,
        torrent_total_length,
        start_piece,
        end_piece,
        piece_sha1_list,
        global_byte_offset,
        intra_piece_offset,
        container_byte_offset,
        byte_length,
        uncompressed_length,
        compression_flag,
        raw_compression_method,
        crc32,
        local_header_offset,
    })
}

fn is_rpk_container_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
        .ends_with(".rpk")
}

