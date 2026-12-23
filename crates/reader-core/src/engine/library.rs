use super::downloads::{build_v1_magnet_uri, build_v2_magnet_uri, verify_optional_sha256};
use super::sources::derive_manifest_and_mirror_base;
use super::*;

impl ReaderEngine {
    pub fn import_local_book(
        &self,
        source_path: &Path,
        title: Option<String>,
        author: Option<String>,
        language: Option<String>,
        year: Option<i64>,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        let raw_str = source_path.to_string_lossy();
        if raw_str.trim().is_empty()
            || raw_str.starts_with(r"\\")
            || raw_str.starts_with("//")
            || raw_str.contains('\0')
        {
            return Err(ReaderCoreError::InvalidRequest(
                "refusing to import empty or UNC/network file path".into(),
            ));
        }

        let meta = fs::symlink_metadata(source_path).map_err(|_| {
            ReaderCoreError::InvalidRequest(format!(
                "source book file '{}' does not exist",
                source_path.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "refusing to import symlink or non-regular file '{}'",
                source_path.display()
            )));
        }
        if !crate::library_import::is_supported_import_path(source_path) {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "unsupported file type for '{}'; only verified ebook formats ({}) can be imported",
                source_path.display(),
                crate::formats::SAFE_BOOK_EXTENSIONS.join(", ")
            )));
        }
        const MAX_IMPORT_BOOK_BYTES: u64 = 1024 * 1024 * 1024;
        if meta.len() > MAX_IMPORT_BOOK_BYTES {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "book file '{}' exceeds maximum import size ({} bytes)",
                source_path.display(),
                MAX_IMPORT_BOOK_BYTES
            )));
        }

        let bytes = fs::read(source_path)?;
        let mut ext = normalize_format_hint("", source_path);
        if is_rbk_bytes(&bytes) {
            ext = "rbk".to_owned();
        }
        crate::formats::validate_imported_book_magic(&bytes, &ext)?;

        let (resolved_title, resolved_author, resolved_lang, resolved_year, work_cluster_id) =
            resolve_local_book_metadata(&bytes, &ext, source_path, title, author, language, year);

        let (cache_dir, torrents_dir) = lock_unpoisoned(&self.cache).storage_dirs();
        let prepared = crate::seeder::prepare_book_storage(
            &cache_dir,
            &torrents_dir,
            &bytes,
            &ext,
            &resolved_title,
            vec![],
            None,
        )?;
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let (entry, _) = lock_unpoisoned(&self.cache).commit_prepared_book(
            prepared,
            work_cluster_id,
            resolved_title,
            resolved_author,
            resolved_lang,
            resolved_year,
            "local-import".to_owned(),
            &session,
            crate::seeder::StorePromoteOptions {
                precomputed_sha256: None,
                pin_by_default: true,
                defer_persist: false,
            },
        )?;
        self.refresh_wifi_sync_catalog();
        Ok(entry)
    }

    pub fn list_local_library(&self) -> Vec<CachedBookEntry> {
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        lock_unpoisoned(&self.cache).list_books(&session)
    }

    pub fn toggle_pin_book(
        &self,
        file_sha256: &str,
        pinned: bool,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        lock_unpoisoned(&self.cache).set_pinned(file_sha256, pinned)
    }

    pub fn delete_local_book(&self, file_sha256: &str) -> Result<bool, ReaderCoreError> {
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let removed = lock_unpoisoned(&self.cache)
            .delete_book(file_sha256, &session)?;
        self.refresh_wifi_sync_catalog();
        Ok(removed)
    }

    /// Opens a locally cached reflowable book (`.rbk`, `.epub`, `.fb2`, `.fb2.zip`, `.txt`, `.md`)
    /// in the built-in native chapter reader, automatically resolving local Tier 2 assets.
    pub fn open_readable_book(&self, file_sha256: &str) -> Result<ParsedEpubBook, ReaderCoreError> {
        let entry = lock_unpoisoned(&self.cache).touch(file_sha256)?;
        let tier2_dir = self.tier2_assets_dir();
        parse_readable_book_file_with_assets(
            &entry.file_path,
            &entry.format,
            &entry.title,
            &[tier2_dir.as_path()],
        )
    }

    /// Backward-compatible alias for [`Self::open_readable_book`].
    pub fn open_epub_book(&self, file_sha256: &str) -> Result<ParsedEpubBook, ReaderCoreError> {
        self.open_readable_book(file_sha256)
    }

    /// Synthesizes and writes a spec-compliant **EPUB 3.3** file on the fly from a locally cached
    /// `.rbk` (or reflowable) book, embedding any resolved Tier 2 cover/figure assets.
    pub fn export_book_as_epub3(
        &self,
        file_sha256: &str,
        output_path: Option<&Path>,
    ) -> Result<ExportedBookFile, ReaderCoreError> {
        let entry = lock_unpoisoned(&self.cache).touch(file_sha256)?;
        let bytes = fs::read(&entry.file_path)?;
        let tier2_dir = self.tier2_assets_dir();
        let adjacent = discover_adjacent_asset_pools(&entry.file_path);
        let mut pools: Vec<&Path> = vec![tier2_dir.as_path()];
        for adj in &adjacent {
            if !pools.contains(&adj.as_path()) {
                pools.push(adj.as_path());
            }
        }
        let (title, epub_bytes) =
            render_book_bytes_to_epub3(&bytes, &entry.format, &entry.title, &pools)?;
        let dest = output_path.map(Path::to_path_buf).unwrap_or_else(|| {
            self.exports_dir()
                .join(format!("{}.epub", sanitize_export_stem(&title)))
        });
        write_exported_book(&dest, "epub", &title, &epub_bytes)
    }

    /// Synthesizes and writes a self-contained, zero-JS **HTML5** document on the fly from a
    /// locally cached `.rbk` (or reflowable) book, with Tier 2 assets inlined as `data:` URIs.
    pub fn export_book_as_html(
        &self,
        file_sha256: &str,
        output_path: Option<&Path>,
    ) -> Result<ExportedBookFile, ReaderCoreError> {
        let entry = lock_unpoisoned(&self.cache).touch(file_sha256)?;
        let bytes = fs::read(&entry.file_path)?;
        let tier2_dir = self.tier2_assets_dir();
        let adjacent = discover_adjacent_asset_pools(&entry.file_path);
        let mut pools: Vec<&Path> = vec![tier2_dir.as_path()];
        for adj in &adjacent {
            if !pools.contains(&adj.as_path()) {
                pools.push(adj.as_path());
            }
        }
        let (title, html) =
            render_book_bytes_to_html(&bytes, &entry.format, &entry.title, &pools)?;
        let dest = output_path.map(Path::to_path_buf).unwrap_or_else(|| {
            self.exports_dir()
                .join(format!("{}.html", sanitize_export_stem(&title)))
        });
        write_exported_book(&dest, "html", &title, html.as_bytes())
    }

    /// Performs an $O(1)$ tail scan of a local `.rpk` piece-aligned seekable solid pack and
    /// reports every indexed book, compression stage (`ZstdDict` / `NeuralAns`), and codec status.
    pub fn inspect_local_rpk(&self, rpk_path: &Path) -> Result<RpkPackOverview, ReaderCoreError> {
        let codecs_dir = self.codecs_dir();
        let cas_dir = self.slicer_cas_dir();
        inspect_rpk_pack(rpk_path, &[codecs_dir.as_path()], Some(cas_dir.as_path()))
    }

    /// Opens a single book straight out of a local `.rpk` pack into the built-in native reader
    /// in one frame seek (handling `FullRbk`, `EditionDelta`, Stage A `ZstdDict`, and Stage B `NeuralAns`),
    /// automatically fetching any missing pinned codec artifact from subscribed curators first.
    pub fn open_book_from_rpk(
        &self,
        rpk_path: &Path,
        edition_id_or_index: &str,
    ) -> Result<ParsedEpubBook, ReaderCoreError> {
        self.maybe_auto_fetch_codec_for_rpk(rpk_path);
        let codecs_dir = self.codecs_dir();
        let cas_dir = self.slicer_cas_dir();
        let tier2_dir = self.tier2_assets_dir();
        open_rpk_book_parsed(
            rpk_path,
            edition_id_or_index,
            &[codecs_dir.as_path()],
            Some(cas_dir.as_path()),
            &[tier2_dir.as_path()],
        )
    }

    /// Exports a single book directly from a local `.rpk` pack as `"epub"` (EPUB 3.3), `"html"`
    /// (standalone HTML5), or `"rbk"` (verified canonical `.rbk`), auto-fetching any missing pinned codec.
    pub fn export_book_from_rpk(
        &self,
        rpk_path: &Path,
        edition_id_or_index: &str,
        format: &str,
        output_path: Option<&Path>,
    ) -> Result<ExportedBookFile, ReaderCoreError> {
        self.maybe_auto_fetch_codec_for_rpk(rpk_path);
        let codecs_dir = self.codecs_dir();
        let cas_dir = self.slicer_cas_dir();
        let (rbk_bytes, book) = extract_rbk_from_rpk(
            rpk_path,
            edition_id_or_index,
            &[codecs_dir.as_path()],
            Some(cas_dir.as_path()),
        )?;

        let tier2_dir = self.tier2_assets_dir();
        let adjacent = discover_adjacent_asset_pools(rpk_path);
        let mut pools: Vec<&Path> = vec![tier2_dir.as_path()];
        for adj in &adjacent {
            if !pools.contains(&adj.as_path()) {
                pools.push(adj.as_path());
            }
        }

        let clean_fmt = format.trim().trim_start_matches('.').to_ascii_lowercase();
        let (ext, payload) = match clean_fmt.as_str() {
            "epub" | "epub3" => {
                let (_, epub) = render_rbk_bytes_to_epub3(&rbk_bytes, &pools)?;
                ("epub", epub)
            }
            "html" | "htm" => {
                let (_, html) = render_rbk_bytes_to_html(&rbk_bytes, &pools)?;
                ("html", html.into_bytes())
            }
            "rbk" | "rbook" => ("rbk", rbk_bytes),
            other => {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "unsupported export format '{other}'; expected 'epub', 'html', or 'rbk'"
                )));
            }
        };

        let dest = output_path.map(Path::to_path_buf).unwrap_or_else(|| {
            self.exports_dir()
                .join(format!("{}.{ext}", sanitize_export_stem(&book.metadata.title)))
        });
        write_exported_book(&dest, ext, &book.metadata.title, &payload)
    }

    /// Extracts a verified canonical `.rbk` book from a local `.rpk` pack in one frame seek and
    /// stores + promotes it into the user's rolling local library, Hot BT v2 seeder, and Wi-Fi Sync shelf.
    pub fn import_book_from_rpk(
        &self,
        rpk_path: &Path,
        edition_id_or_index: &str,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        self.maybe_auto_fetch_codec_for_rpk(rpk_path);
        let codecs_dir = self.codecs_dir();
        let cas_dir = self.slicer_cas_dir();
        let (rbk_bytes, book) = extract_rbk_from_rpk(
            rpk_path,
            edition_id_or_index,
            &[codecs_dir.as_path()],
            Some(cas_dir.as_path()),
        )?;

        let author = if book.metadata.authors.is_empty() {
            None
        } else {
            Some(book.metadata.authors.join(", "))
        };
        let wcid = if book.work_cluster_id.trim().is_empty() {
            None
        } else {
            Some(book.work_cluster_id)
        };

        let (cache_dir, torrents_dir) = lock_unpoisoned(&self.cache).storage_dirs();
        let prepared = crate::seeder::prepare_book_storage(
            &cache_dir,
            &torrents_dir,
            &rbk_bytes,
            "rbk",
            &book.metadata.title,
            vec![],
            None,
        )?;
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let (entry, _) = lock_unpoisoned(&self.cache).commit_prepared_book(
            prepared,
            wcid,
            book.metadata.title,
            author,
            book.metadata.language,
            book.metadata.year,
            "rpk-extracted".to_owned(),
            &session,
            crate::seeder::StorePromoteOptions {
                precomputed_sha256: None,
                pin_by_default: true,
                defer_persist: false,
            },
        )?;
        self.refresh_wifi_sync_catalog();
        Ok(entry)
    }

    /// Installs and SHA-256-verifies a Stage A (`.zdict`) or Stage B (`.rnlm`) codec artifact into
    /// the engine's CAS cache (`slicer_cas`) for both P2P wire slicing and local `.rpk` opening.
    pub fn install_codec_artifact(
        &self,
        source_path: &Path,
        expected_sha256: Option<&str>,
    ) -> Result<InstalledCodecInfo, ReaderCoreError> {
        install_codec_artifact_into_cas(source_path, expected_sha256, &self.slicer_cas_dir())
    }

    /// Lists all locally cached & verified Stage A (`ZstdDict`) and Stage B (`NeuralAns`) codecs,
    /// enriching content-addressed SHA-256 filenames with human-readable `codec_id`s from
    /// subscribed curators' signed manifests when available.
    pub fn list_installed_codecs(&self) -> Vec<InstalledCodecInfo> {
        let codecs_dir = self.codecs_dir();
        let mut installed =
            list_installed_codecs_in_dirs(&self.slicer_cas_dir(), &[codecs_dir.as_path()]);
        let hints = self.collect_pinned_codec_hints(&[]);
        for info in &mut installed {
            if info.codec_id.eq_ignore_ascii_case(&info.artifact_sha256) {
                if let Some(pin) = hints
                    .iter()
                    .find(|h| h.artifact_sha256.eq_ignore_ascii_case(&info.artifact_sha256))
                {
                    info.codec_id = pin.codec_id.clone();
                }
            }
        }
        installed
    }

    /// Ensures the Stage A (`.zdict`) or Stage B (`.rnlm`) codec artifact matching `artifact_sha256`
    /// is installed and cryptographically verified in `slicer_cas`, auto-fetching on demand from
    /// subscribed curators' signed `CodecArtifactPin`s over **BitTorrent v2 (`bt2_infohash`)** and/or
    /// verified **HTTP(S)/Tor `mirror_urls`**.
    pub fn ensure_pinned_codec(
        &self,
        artifact_sha256: &str,
        peers: &[String],
    ) -> Result<InstalledCodecInfo, ReaderCoreError> {
        let norm_sha = normalize_sha256_hex(artifact_sha256, "artifact_sha256")?;
        if let Some(existing) = self
            .list_installed_codecs()
            .into_iter()
            .find(|c| c.artifact_sha256.eq_ignore_ascii_case(&norm_sha))
        {
            return Ok(existing);
        }

        let parsed_peers: Vec<SocketAddr> = peers.iter().filter_map(|s| s.parse().ok()).collect();
        let hints = self.collect_pinned_codec_hints(&parsed_peers);
        let Some(hint) = hints
            .into_iter()
            .find(|h| h.artifact_sha256.eq_ignore_ascii_case(&norm_sha))
        else {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "no subscribed curator pins codec artifact '{norm_sha}'; subscribe to the shard's curator or install the .zdict/.rnlm file manually"
            )));
        };

        if lock_unpoisoned(&self.session).is_paused() {
            return Err(ReaderCoreError::DownloadFailed(
                "P2P downloads are halted while the privacy kill-switch is active".into(),
            ));
        }
        let cfg = build_session_config(&lock_unpoisoned(&self.settings), self.loopback_mode);
        let client = HybridArchiveClient::new(self.slicer_cas_dir(), &cfg)?;
        let fetcher = self.make_codec_http_fetcher();
        let (cached_path, _, _) = client.fetch_and_cache_pinned_codec(
            &hint,
            &parsed_peers,
            Some(&fetcher),
            Duration::from_secs(30),
        )?;
        let byte_len = fs::metadata(&cached_path)
            .map(|m| m.len())
            .unwrap_or(hint.byte_len);
        Ok(InstalledCodecInfo {
            codec_id: hint.codec_id,
            codec: if hint.is_neural {
                "neural_ans".to_owned()
            } else {
                "zstd_dict".to_owned()
            },
            artifact_sha256: norm_sha,
            byte_len,
            cached_path,
        })
    }

    /// Downloads and strictly SHA-256-verifies any Stage A (`ZstdDict`) or Stage B (`NeuralAns`)
    /// codec artifacts pinned inside subscribed curators' verified `RootManifestPayload`s via
    /// **BitTorrent v2 (`bt2_infohash`)** and/or declared HTTP(S)/Tor `mirror_urls`, caching them
    /// into `slicer_cas`.
    pub fn sync_pinned_codecs(&self) -> Result<Vec<InstalledCodecInfo>, ReaderCoreError> {
        self.sync_pinned_codecs_with_peers(&[])
    }

    /// Same as [`Self::sync_pinned_codecs`], optionally supplying direct BitTorrent v2 peer endpoints.
    pub fn sync_pinned_codecs_with_peers(
        &self,
        peers: &[String],
    ) -> Result<Vec<InstalledCodecInfo>, ReaderCoreError> {
        let parsed_peers: Vec<SocketAddr> = peers.iter().filter_map(|s| s.parse().ok()).collect();
        let hints = self.collect_pinned_codec_hints(&parsed_peers);
        if hints.is_empty() {
            return Ok(Vec::new());
        }

        let cas = bt_slicer::CasStore::open(self.slicer_cas_dir())?;
        let fetcher = self.make_codec_http_fetcher();
        let mut client_opt: Option<HybridArchiveClient> = None;
        let mut synced = Vec::new();

        for hint in hints {
            let codec_label = if hint.is_neural {
                "neural_ans"
            } else {
                "zstd_dict"
            };
            let already_cached = if hint.is_neural {
                cas.get_neural_model_by_sha256(&hint.artifact_sha256)
                    .ok()
                    .flatten()
                    .is_some()
            } else {
                cas.get_rpk_dict_by_sha256(&hint.artifact_sha256)
                    .ok()
                    .flatten()
                    .is_some()
            };
            if already_cached {
                let path = if hint.is_neural {
                    cas.neural_model_sha256_path(&hint.artifact_sha256)?
                } else {
                    cas.rpk_dict_sha256_path(&hint.artifact_sha256)?
                };
                let byte_len = fs::metadata(&path).map(|m| m.len()).unwrap_or(hint.byte_len);
                synced.push(InstalledCodecInfo {
                    codec_id: hint.codec_id,
                    codec: codec_label.to_owned(),
                    artifact_sha256: hint.artifact_sha256,
                    byte_len,
                    cached_path: path,
                });
                continue;
            }

            if client_opt.is_none() {
                if lock_unpoisoned(&self.session).is_paused() {
                    return Err(ReaderCoreError::DownloadFailed(
                        "P2P downloads are halted while the privacy kill-switch is active".into(),
                    ));
                }
                let cfg = build_session_config(&lock_unpoisoned(&self.settings), self.loopback_mode);
                client_opt = Some(HybridArchiveClient::new(self.slicer_cas_dir(), &cfg)?);
            }
            if let Some(ref client) = client_opt {
                match client.fetch_and_cache_pinned_codec(
                    &hint,
                    &parsed_peers,
                    Some(&fetcher),
                    Duration::from_secs(45),
                ) {
                    Ok((cached_path, _, _)) => {
                        let byte_len = fs::metadata(&cached_path)
                            .map(|m| m.len())
                            .unwrap_or(hint.byte_len);
                        synced.push(InstalledCodecInfo {
                            codec_id: hint.codec_id,
                            codec: codec_label.to_owned(),
                            artifact_sha256: hint.artifact_sha256,
                            byte_len,
                            cached_path,
                        });
                    }
                    Err(err) => {
                        warn!(
                            codec_id = %hint.codec_id,
                            sha256 = %hint.artifact_sha256,
                            %err,
                            "failed syncing pinned codec artifact via BT v2 and mirrors"
                        );
                    }
                }
            }
        }
        Ok(synced)
    }

    pub(super) fn maybe_auto_fetch_codec_for_rpk(&self, rpk_path: &Path) {
        if let Ok(overview) = self.inspect_local_rpk(rpk_path) {
            if overview.external_codec_required && !overview.external_codec_installed {
                if let Some(ref sha) = overview.dict_sha256 {
                    if let Err(err) = self.ensure_pinned_codec(sha, &[]) {
                        warn!(
                            rpk = %rpk_path.display(),
                            codec_sha256 = %sha,
                            %err,
                            "could not auto-fetch missing pinned codec for local .rpk"
                        );
                    }
                }
            }
        }
    }

    pub(super) fn find_local_shard_codec_bytes(&self, sha_hex: &str, ext: &str) -> Option<Vec<u8>> {
        let subs = lock_unpoisoned(&self.subscriptions).subscriptions.clone();
        for sub in subs.into_iter().filter(|s| s.enabled) {
            let Some(ref shard_dir) = sub.local_shard_dir else {
                continue;
            };
            let candidate = shard_dir.join("codecs").join(format!("{sha_hex}.{ext}"));
            if candidate.is_file() {
                if let Ok(bytes) = fs::read(&candidate) {
                    if hex::encode(Sha256::digest(&bytes)).eq_ignore_ascii_case(sha_hex) {
                        return Some(bytes);
                    }
                }
            }
        }
        None
    }

    pub(super) fn make_codec_http_fetcher(&self) -> EngineCodecHttpFetcher {
        match self.resolve_http_proxy_policy() {
            Ok(proxy) => EngineCodecHttpFetcher {
                socks5_proxy: proxy,
                blocked_reason: None,
            },
            Err(err) => EngineCodecHttpFetcher {
                socks5_proxy: None,
                blocked_reason: Some(err.to_string()),
            },
        }
    }

    pub(super) fn collect_pinned_codec_hints(&self, extra_peers: &[SocketAddr]) -> Vec<PinnedCodecHint> {
        let subs = lock_unpoisoned(&self.subscriptions).subscriptions.clone();
        let mut by_sha: HashMap<String, PinnedCodecHint> = HashMap::new();

        for sub in subs.into_iter().filter(|s| s.enabled) {
            let verified_manifest = sub.latest_manifest.clone().or_else(|| {
                let shard_dir = sub.local_shard_dir.as_ref()?;
                let manifest_path = shard_dir.join("root_manifest.json");
                if !manifest_path.is_file() {
                    return None;
                }
                let signed = SignedRootManifest::load_json(&manifest_path).ok()?;
                signed.verify(&sub.governance, None).ok()?;
                Some(signed)
            });

            let Some(manifest) = verified_manifest else {
                continue;
            };

            let mut mirror_roots: Vec<String> = Vec::new();
            for raw in sub
                .mirror_urls
                .iter()
                .chain(manifest.payload.bootstrap_relays.iter())
            {
                let trimmed = raw.trim();
                if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                    let (_, base) = derive_manifest_and_mirror_base(trimmed);
                    push_mirror_root_variants(&mut mirror_roots, &base);
                }
            }

            for pin in manifest.payload.codec_artifacts {
                if pin.validate().is_err() {
                    continue;
                }
                let sha = pin.artifact_sha256.trim().to_ascii_lowercase();
                let is_neural = pin.codec == manifest::CodecKind::NeuralAns;
                let ext = if is_neural { "rnlm" } else { "zdict" };

                let mut urls: Vec<String> = Vec::new();
                for u in &pin.mirror_urls {
                    let clean = u.trim();
                    if !clean.is_empty() && !urls.iter().any(|e| e == clean) {
                        urls.push(clean.to_owned());
                    }
                }
                for root in &mirror_roots {
                    for rel in [
                        format!("codecs/{}.{ext}", pin.codec_id),
                        format!("codecs/{sha}.{ext}"),
                    ] {
                        let cand = format!("{}/{}", root.trim_end_matches('/'), rel);
                        if !urls.iter().any(|e| e == &cand) {
                            urls.push(cand);
                        }
                    }
                }

                if let Some(existing) = by_sha.get_mut(&sha) {
                    if existing.bt2_infohash.is_empty() && !pin.bt2_infohash.is_empty() {
                        existing.bt2_infohash = pin.bt2_infohash;
                    }
                    for u in urls {
                        if !existing.mirror_urls.iter().any(|e| e == &u) {
                            existing.mirror_urls.push(u);
                        }
                    }
                    for p in extra_peers {
                        if !existing.peers.contains(p) {
                            existing.peers.push(*p);
                        }
                    }
                } else {
                    by_sha.insert(
                        sha.clone(),
                        PinnedCodecHint {
                            codec_id: pin.codec_id,
                            is_neural,
                            artifact_sha256: sha,
                            bt2_infohash: pin.bt2_infohash,
                            byte_len: pin.byte_len,
                            mirror_urls: urls,
                            torrent_bytes: None,
                            peers: extra_peers.to_vec(),
                        },
                    );
                }
            }
        }

        let mut out: Vec<PinnedCodecHint> = by_sha.into_values().collect();
        out.sort_by(|a, b| a.codec_id.cmp(&b.codec_id));
        out
    }

    // =========================================================================
    // On-Demand Tier 2 Deduplicated Asset & Tier 3 Original Scan Facsimile Fetch
    // =========================================================================

    /// Fetches, strictly SHA-256-verifies, and caches a single Tier 2 deduplicated asset
    /// (figure, cover, inline image, or SVG diagram) on demand when clicked in `ReaderModal`.
    ///
    /// Resolution cascade:
    /// 1. Local [`GlobalAssetPool`] (`<data_dir>/tier2_assets` + adjacent pools) — instant offline.
    /// 2. **BitTorrent v2 P2P** (`magnet:?xt=urn:btmh:1220<asset_sha256>`) over `peers` / DHT.
    /// 3. **Curator & explicit HTTP(S)/Tor mirrors** (honoring `resolve_http_proxy_policy()` fail-closed
    ///    under I2P SAM), probing `<root>/tier2_assets/assets/<ab>/<sha>.<ext>`,
    ///    `<root>/assets/<ab>/<sha>.<ext>`, and `<root>/assets/<sha>.<ext>`.
    ///
    /// Verified blobs are atomically persisted into `<data_dir>/tier2_assets` so future offline opens,
    /// EPUB 3.3 / HTML5 exports, and KOReader Wi-Fi Sync immediately embed the asset.
    pub fn fetch_tier2_asset(
        &self,
        asset_sha256: &str,
        book_file_sha256: Option<&str>,
        rpk_path: Option<&Path>,
        edition_id: Option<&str>,
        peers: &[String],
        extra_mirror_urls: &[String],
    ) -> Result<FetchedTier2Asset, ReaderCoreError> {
        let norm_sha = normalize_sha256_hex(asset_sha256, "asset_sha256")?;

        // Load optional book context so we know exact MIME type, byte_len, and adjacent pools.
        let (asset_meta, adjacent_pools) = match self.load_canonical_book_context(
            book_file_sha256,
            rpk_path,
            edition_id,
        ) {
            Ok((book, book_path)) => {
                let meta = book
                    .assets
                    .iter()
                    .find(|a| a.sha256.eq_ignore_ascii_case(&norm_sha))
                    .cloned();
                let adj = book_path
                    .as_deref()
                    .map(discover_adjacent_asset_pools)
                    .unwrap_or_default();
                (meta, adj)
            }
            Err(_) => (None, Vec::new()),
        };

        let expected_len = asset_meta.as_ref().map(|a| a.byte_len).filter(|&l| l > 0);
        let fallback_mime = asset_meta.as_ref().map(|a| a.mime_type.as_str());
        let fallback_kind = asset_meta.as_ref().map(|a| a.kind);

        // 1. Local Tier 2 GlobalAssetPool fast path (+ adjacent pools + subscribed local shards).
        let primary_pool_dir = self.tier2_assets_dir();
        let mut candidate_pools: Vec<PathBuf> = vec![primary_pool_dir.clone()];
        for adj in adjacent_pools {
            if !candidate_pools.contains(&adj) {
                candidate_pools.push(adj);
            }
        }
        for sub in lock_unpoisoned(&self.subscriptions).subscriptions.iter() {
            if sub.enabled {
                if let Some(ref shard_dir) = sub.local_shard_dir {
                    let t2 = shard_dir.join("tier2_assets");
                    if !candidate_pools.contains(&t2) {
                        candidate_pools.push(t2);
                    }
                }
            }
        }
        for (idx, pool_dir) in candidate_pools.iter().enumerate() {
            if !GlobalAssetPool::has_pool(pool_dir) {
                continue;
            }
            if let Ok(Some(blob)) =
                GlobalAssetPool::read_asset_direct(pool_dir, &norm_sha, fallback_mime)
            {
                if idx > 0 {
                    // Mirror adjacent hit into primary Tier 2 pool for permanent offline access.
                    let _ = self.store_tier2_blob_in_primary_pool(
                        &norm_sha,
                        &blob.mime_type,
                        fallback_kind.unwrap_or(AssetKind::FigureImage),
                        &blob.bytes,
                    );
                }
                return Ok(FetchedTier2Asset {
                    sha256: norm_sha,
                    mime_type: blob.mime_type,
                    byte_len: blob.bytes.len() as u64,
                    data_base64: base64::engine::general_purpose::STANDARD.encode(&blob.bytes),
                    source_tier: "local-tier2-pool".to_owned(),
                });
            }
        }

        let mut errors: Vec<String> = Vec::new();
        let parsed_peers: Vec<SocketAddr> = peers.iter().filter_map(|s| s.parse().ok()).collect();
        let mirror_roots = self.collect_curator_mirror_roots(extra_mirror_urls);

        // 2. BitTorrent v2 P2P attempt (`btmh:1220<asset_sha256>`).
        let can_try_bt2 = !parsed_peers.is_empty() || !self.loopback_mode;
        if can_try_bt2 {
            if let Some(magnet) = build_v2_magnet_uri(&norm_sha, None, &[]) {
                let p2p_timeout = if mirror_roots.is_empty() {
                    Duration::from_secs(15)
                } else {
                    Duration::from_secs(6)
                };
                let job_tag = format!("tier2-{}", JOB_SEQ.fetch_add(1, Ordering::SeqCst));
                match self.download_via_magnet_uri(
                    &magnet,
                    &parsed_peers,
                    Some(&norm_sha),
                    fallback_mime.map(ext_for_asset_mime).unwrap_or(""),
                    &job_tag,
                    p2p_timeout,
                    None,
                ) {
                    Ok(bytes) => {
                        match self.verify_and_cache_tier2_blob(
                            &norm_sha,
                            expected_len,
                            fallback_mime,
                            fallback_kind,
                            &bytes,
                            "tier2-bt2-p2p",
                        ) {
                            Ok(asset) => return Ok(asset),
                            Err(err) => errors.push(format!("bt2-verify: {err}")),
                        }
                    }
                    Err(err) => {
                        errors.push(format!("bt2: {err}"));
                    }
                }
            }
        }

        // 3. Curator & explicit HTTP(S)/Tor mirrors (fail-closed under I2P SAM).
        if !mirror_roots.is_empty() || !extra_mirror_urls.is_empty() {
            match self.resolve_http_proxy_policy() {
                Ok(socks5_proxy) => {
                    let ab = &norm_sha[0..2];
                    let cd = &norm_sha[2..4];
                    let exts = ext_candidates_for_mime(fallback_mime);
                    let mut candidate_urls: Vec<String> = Vec::new();

                    // Direct blob URLs explicitly passed by caller (containing the asset digest).
                    for raw in extra_mirror_urls {
                        let clean = raw.trim();
                        if (clean.starts_with("http://") || clean.starts_with("https://"))
                            && clean.to_ascii_lowercase().contains(&norm_sha)
                            && !candidate_urls.iter().any(|u| u == clean)
                        {
                            candidate_urls.push(clean.to_owned());
                        }
                    }

                    for root in &mirror_roots {
                        let base = root.trim_end_matches('/');
                        for ext in &exts {
                            for rel in [
                                format!("tier2_assets/assets/{ab}/{cd}/{norm_sha}.{ext}"),
                                format!("assets/{ab}/{cd}/{norm_sha}.{ext}"),
                                format!("tier2_assets/assets/{ab}/{norm_sha}.{ext}"),
                                format!("assets/{ab}/{norm_sha}.{ext}"),
                                format!("assets/{norm_sha}.{ext}"),
                                format!("tier2_assets/{norm_sha}.{ext}"),
                            ] {
                                let url = format!("{base}/{rel}");
                                if !candidate_urls.iter().any(|u| u == &url) {
                                    candidate_urls.push(url);
                                }
                            }
                        }
                        let bare = format!("{base}/assets/{norm_sha}");
                        if !candidate_urls.iter().any(|u| u == &bare) {
                            candidate_urls.push(bare);
                        }
                    }

                    let max_bytes = expected_len
                        .map(|l| (l as usize).saturating_add(1024).min(MAX_TIER2_ASSET_BYTES))
                        .unwrap_or(MAX_TIER2_ASSET_BYTES);

                    for url in candidate_urls {
                        match fetch_url_bytes(
                            &url,
                            socks5_proxy.as_deref(),
                            Duration::from_secs(15),
                            max_bytes,
                            Some("image/*,application/octet-stream"),
                        ) {
                            Ok(bytes) => {
                                match self.verify_and_cache_tier2_blob(
                                    &norm_sha,
                                    expected_len,
                                    fallback_mime,
                                    fallback_kind,
                                    &bytes,
                                    "tier2-http-mirror",
                                ) {
                                    Ok(asset) => return Ok(asset),
                                    Err(err) => {
                                        warn!(
                                            url = %url,
                                            sha256 = %norm_sha,
                                            %err,
                                            "rejected invalid or tampered Tier 2 asset from mirror"
                                        );
                                        errors.push(format!("mirror({url})-verify: {err}"));
                                    }
                                }
                            }
                            Err(err) => {
                                errors.push(format!("mirror({url}): {err}"));
                            }
                        }
                    }
                }
                Err(err) => {
                    errors.push(err.to_string());
                }
            }
        }

        Err(ReaderCoreError::DownloadFailed(format!(
            "could not fetch verified Tier 2 asset '{norm_sha}' ({})",
            if errors.is_empty() {
                "no local Tier 2 pool, P2P peers, or curator mirrors configured".to_owned()
            } else {
                errors.into_iter().take(4).collect::<Vec<_>>().join("; ")
            }
        )))
    }

    /// Fetches and caches a single Tier 3 original scan facsimile page (`1`-indexed `facsimile_page`)
    /// for a low-OCR page break clicked inside `ReaderModal`.
    ///
    /// Resolution cascade:
    /// 1. Local Tier 3 facsimile cache (`<data_dir>/tier3_facsimiles/<book_key>/`) & local `GlobalAssetPool`.
    /// 2. Pinned single-page facsimile image (`FacsimilePageRef.facsimile_asset_sha256`) via
    ///    Tier 2/Tier 3 curator mirrors & BT v2 (strictly SHA-256 verified).
    /// 3. Local library shelf match for `provenance.source_sha256` or `provenance.tier3_facsimile_infohash`
    ///    (extracting the exact page from a CBZ or serving the PDF for PDF.js at `page_number`).
    /// 4. Curator HTTP(S)/Tor Tier 3 page mirror (`tier3_facsimiles/<source_id>/page-<N>.{png,jpg,webp,pdf}`).
    /// 5. Live BitTorrent v2/v1 swarm download of `provenance.tier3_facsimile_infohash` (CBZ/PDF/image).
    pub fn fetch_tier3_facsimile_page(
        &self,
        book_file_sha256: Option<&str>,
        rpk_path: Option<&Path>,
        edition_id: Option<&str>,
        facsimile_page: u32,
        peers: &[String],
        extra_mirror_urls: &[String],
    ) -> Result<FetchedFacsimilePage, ReaderCoreError> {
        if facsimile_page == 0 {
            return Err(ReaderCoreError::InvalidRequest(
                "facsimile_page must be >= 1 (1-indexed)".into(),
            ));
        }

        let (book, _book_path) =
            self.load_canonical_book_context(book_file_sha256, rpk_path, edition_id)?;
        let fallback_ref = book
            .facsimile_fallbacks
            .iter()
            .find(|f| f.page_number == facsimile_page);
        let print_label = fallback_ref.and_then(|f| f.print_label.clone());
        let confidence = fallback_ref.map(|f| f.confidence);
        let reason = fallback_ref
            .map(|f| f.reason.clone())
            .filter(|s| !s.trim().is_empty());
        let pinned_page_sha = fallback_ref
            .and_then(|f| f.facsimile_asset_sha256.as_deref())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));

        let book_cache_key = book
            .provenance
            .source_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| sanitize_export_stem(&book.edition_id));
        let book_t3_dir = self.tier3_facsimiles_dir().join(&book_cache_key);

        // 1. Local Tier 3 facsimile cache hit (single page image OR cached CBZ/PDF container).
        if book_t3_dir.is_dir() {
            for ext in ["png", "jpg", "webp", "gif", "svg", "pdf"] {
                let page_file = book_t3_dir.join(format!("page_{facsimile_page}.{ext}"));
                if page_file.is_file() {
                    if let Ok(bytes) = fs::read(&page_file) {
                        if verify_optional_sha256(&bytes, pinned_page_sha.as_deref()).is_ok() {
                            return build_facsimile_page_response(
                                facsimile_page,
                                print_label,
                                confidence,
                                reason,
                                &bytes,
                                "local-tier3-cache",
                            );
                        }
                    }
                }
            }
            let cached_cbz = book_t3_dir.join("source.cbz");
            if cached_cbz.is_file() {
                if let Ok(bytes) = fs::read(&cached_cbz) {
                    if let Ok(page) = read_cbz_page_bytes(&bytes, (facsimile_page - 1) as usize) {
                        return Ok(FetchedFacsimilePage {
                            page_number: facsimile_page,
                            print_label,
                            confidence,
                            reason,
                            kind: "image".to_owned(),
                            mime_type: page.mime_type,
                            byte_len: base64::engine::general_purpose::STANDARD
                                .decode(&page.data_base64)
                                .map(|b| b.len() as u64)
                                .unwrap_or(0),
                            data_base64: page.data_base64,
                            source_tier: "local-tier3-cache".to_owned(),
                        });
                    }
                }
            }
            let cached_pdf = book_t3_dir.join("source.pdf");
            if cached_pdf.is_file() {
                if let Ok(bytes) = fs::read(&cached_pdf) {
                    if bytes.starts_with(b"%PDF-") {
                        return Ok(FetchedFacsimilePage {
                            page_number: facsimile_page,
                            print_label,
                            confidence,
                            reason,
                            kind: "pdf".to_owned(),
                            mime_type: "application/pdf".to_owned(),
                            byte_len: bytes.len() as u64,
                            data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                            source_tier: "local-tier3-cache".to_owned(),
                        });
                    }
                }
            }
        }

        let mut errors: Vec<String> = Vec::new();
        let mirror_roots = self.collect_curator_mirror_roots(extra_mirror_urls);

        // 2. Pinned single-page facsimile asset (`FacsimilePageRef.facsimile_asset_sha256`).
        if let Some(ref page_sha) = pinned_page_sha {
            // 2a. Reuse Tier 2 pipeline (local GlobalAssetPool -> BT v2 -> `/tier2_assets/...` & `/assets/...`).
            match self.fetch_tier2_asset(
                page_sha,
                book_file_sha256,
                rpk_path,
                edition_id,
                peers,
                extra_mirror_urls,
            ) {
                Ok(asset) => {
                    let kind = if asset.mime_type == "application/pdf" {
                        "pdf"
                    } else {
                        "image"
                    };
                    let tier = if asset.source_tier == "local-tier2-pool" {
                        "local-tier3-cache"
                    } else {
                        "tier3-page-asset"
                    };
                    return Ok(FetchedFacsimilePage {
                        page_number: facsimile_page,
                        print_label,
                        confidence,
                        reason,
                        kind: kind.to_owned(),
                        mime_type: asset.mime_type,
                        data_base64: asset.data_base64,
                        byte_len: asset.byte_len,
                        source_tier: tier.to_owned(),
                    });
                }
                Err(err) => {
                    errors.push(format!("page-asset: {err}"));
                }
            }

            // 2b. Probe dedicated `/tier3_facsimiles/` mirror paths for this content-addressed scan blob.
            if !mirror_roots.is_empty() {
                match self.resolve_http_proxy_policy() {
                    Ok(socks5_proxy) => {
                        let ab = &page_sha[0..2];
                        let cd = &page_sha[2..4];
                        let mut urls: Vec<String> = Vec::new();
                        for root in &mirror_roots {
                            let base = root.trim_end_matches('/');
                            for ext in ["png", "jpg", "webp", "pdf"] {
                                for rel in [
                                    format!("tier3_facsimiles/assets/{ab}/{cd}/{page_sha}.{ext}"),
                                    format!("tier3_facsimiles/{ab}/{cd}/{page_sha}.{ext}"),
                                    format!("tier3_facsimiles/assets/{ab}/{page_sha}.{ext}"),
                                    format!("tier3_facsimiles/{ab}/{page_sha}.{ext}"),
                                    format!("tier3_facsimiles/{page_sha}.{ext}"),
                                ] {
                                    let url = format!("{base}/{rel}");
                                    if !urls.iter().any(|u| u == &url) {
                                        urls.push(url);
                                    }
                                }
                            }
                        }
                        for url in urls {
                            if let Ok(bytes) = fetch_url_bytes(
                                &url,
                                socks5_proxy.as_deref(),
                                Duration::from_secs(20),
                                MAX_TIER3_FACSIMILE_BYTES,
                                Some("image/*,application/pdf,application/octet-stream"),
                            ) {
                                if verify_optional_sha256(&bytes, Some(page_sha)).is_ok() {
                                    let (mime, kind) = infer_asset_mime_and_kind(
                                        &bytes,
                                        None,
                                        Some(AssetKind::Other),
                                    );
                                    let ext = ext_for_asset_mime(&mime);
                                    let _ = save_cached_tier3_file(
                                        &book_t3_dir,
                                        &format!("page_{facsimile_page}.{ext}"),
                                        &bytes,
                                    );
                                    let _ = self.store_tier2_blob_in_primary_pool(
                                        page_sha, &mime, kind, &bytes,
                                    );
                                    return build_facsimile_page_response(
                                        facsimile_page,
                                        print_label,
                                        confidence,
                                        reason,
                                        &bytes,
                                        "tier3-http-mirror",
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => errors.push(err.to_string()),
                }
            }
        }

        // 3. Check if the original Tier 3 PDF/CBZ facsimile is already on the user's local library shelf.
        let source_sha_norm = book
            .provenance
            .source_sha256
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64);
        let t3_ih_norm = book
            .provenance
            .tier3_facsimile_infohash
            .as_deref()
            .map(normalize_infohash_token)
            .filter(|s| !s.is_empty());

        let shelf_match = self.list_local_library().into_iter().find(|entry| {
            source_sha_norm
                .as_deref()
                .is_some_and(|s| entry.file_sha256.eq_ignore_ascii_case(s))
                || t3_ih_norm.as_deref().is_some_and(|ih| {
                    entry
                        .v2_infohash
                        .as_deref()
                        .is_some_and(|v| normalize_infohash_token(v) == ih)
                        || entry
                            .bt2_merkle_root
                            .as_deref()
                            .is_some_and(|v| normalize_infohash_token(v) == ih)
                })
        });
        if let Some(entry) = shelf_match {
            if entry.file_path.is_file() {
                if let Ok(bytes) = fs::read(&entry.file_path) {
                    if let Ok(resp) = extract_facsimile_from_container_bytes(
                        &bytes,
                        facsimile_page,
                        print_label.clone(),
                        confidence,
                        reason.clone(),
                        "local-library-facsimile",
                        None,
                    ) {
                        return Ok(resp);
                    }
                }
            }
        }

        // 4. Curator HTTP(S)/Tor Tier 3 page mirror (`tier3_facsimiles/<source_id>/page-<N>.<ext>`).
        if !mirror_roots.is_empty() {
            match self.resolve_http_proxy_policy() {
                Ok(socks5_proxy) => {
                    let mut source_ids: Vec<String> = Vec::new();
                    if let Some(ref s) = source_sha_norm {
                        source_ids.push(s.clone());
                    }
                    if let Some(ref ih) = t3_ih_norm {
                        if !source_ids.iter().any(|x| x == ih) {
                            source_ids.push(ih.clone());
                        }
                    }
                    let ed_key = sanitize_export_stem(&book.edition_id);
                    if !source_ids.iter().any(|x| x == &ed_key) {
                        source_ids.push(ed_key);
                    }

                    for root in &mirror_roots {
                        let base = root.trim_end_matches('/');
                        for sid in &source_ids {
                            for name in [
                                format!("page-{facsimile_page}"),
                                format!("page_{facsimile_page}"),
                            ] {
                                for ext in ["png", "jpg", "webp", "pdf"] {
                                    let url = format!("{base}/tier3_facsimiles/{sid}/{name}.{ext}");
                                    if let Ok(bytes) = fetch_url_bytes(
                                        &url,
                                        socks5_proxy.as_deref(),
                                        Duration::from_secs(15),
                                        MAX_TIER3_FACSIMILE_BYTES,
                                        Some("image/*,application/pdf"),
                                    ) {
                                        // Never downgrade a pinned page SHA-256 to unverified bytes.
                                        if verify_optional_sha256(&bytes, pinned_page_sha.as_deref())
                                            .is_err()
                                        {
                                            warn!(
                                                url = %url,
                                                page = facsimile_page,
                                                "rejected tampered Tier 3 facsimile page from mirror"
                                            );
                                            continue;
                                        }
                                        if let Ok(resp) = build_facsimile_page_response(
                                            facsimile_page,
                                            print_label.clone(),
                                            confidence,
                                            reason.clone(),
                                            &bytes,
                                            "tier3-http-mirror",
                                        ) {
                                            let save_ext = ext_for_asset_mime(&resp.mime_type);
                                            let _ = save_cached_tier3_file(
                                                &book_t3_dir,
                                                &format!("page_{facsimile_page}.{save_ext}"),
                                                &bytes,
                                            );
                                            return Ok(resp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Err(err) => errors.push(err.to_string()),
            }
        }

        // 5. Live BitTorrent v2/v1 Tier 3 original facsimile container (`provenance.tier3_facsimile_infohash`).
        let parsed_peers: Vec<SocketAddr> = peers.iter().filter_map(|s| s.parse().ok()).collect();
        if let Some(ref raw_ih) = book.provenance.tier3_facsimile_infohash {
            let can_try_bt = !parsed_peers.is_empty() || !self.loopback_mode;
            if can_try_bt {
                let magnet = build_v2_magnet_uri(raw_ih, None, &[])
                    .or_else(|| build_v1_magnet_uri(raw_ih, None, &[]));
                if let Some(magnet_uri) = magnet {
                    let job_tag = format!("tier3-{}", JOB_SEQ.fetch_add(1, Ordering::SeqCst));
                    match self.download_via_magnet_uri(
                        &magnet_uri,
                        &parsed_peers,
                        None,
                        &book.provenance.source_format,
                        &job_tag,
                        Duration::from_secs(20),
                        None,
                    ) {
                        Ok(bytes) => {
                            let tier = if bytes.starts_with(b"PK\x03\x04") {
                                "tier3-cbz-p2p"
                            } else if bytes.starts_with(b"%PDF-") {
                                "tier3-pdf-p2p"
                            } else {
                                "tier3-image-p2p"
                            };
                            match extract_facsimile_from_container_bytes(
                                &bytes,
                                facsimile_page,
                                print_label,
                                confidence,
                                reason,
                                tier,
                                Some(&book_t3_dir),
                            ) {
                                Ok(resp) => return Ok(resp),
                                Err(err) => errors.push(format!("bt-facsimile-parse: {err}")),
                            }
                        }
                        Err(err) => errors.push(format!("bt-facsimile: {err}")),
                    }
                }
            }
        }

        Err(ReaderCoreError::DownloadFailed(format!(
            "Tier 3 original scan for page {facsimile_page} is not available locally or from any reachable peer/mirror ({})",
            if errors.is_empty() {
                "no facsimile_asset_sha256 or tier3_facsimile_infohash source found".to_owned()
            } else {
                errors.into_iter().take(4).collect::<Vec<_>>().join("; ")
            }
        )))
    }

    fn load_canonical_book_context(
        &self,
        book_file_sha256: Option<&str>,
        rpk_path: Option<&Path>,
        edition_id: Option<&str>,
    ) -> Result<(CanonicalBook, Option<PathBuf>), ReaderCoreError> {
        if let (Some(rpk), Some(ed)) = (rpk_path, edition_id) {
            if !ed.trim().is_empty() {
                self.maybe_auto_fetch_codec_for_rpk(rpk);
                let codecs_dir = self.codecs_dir();
                let cas_dir = self.slicer_cas_dir();
                let (_, book) = extract_rbk_from_rpk(
                    rpk,
                    ed,
                    &[codecs_dir.as_path()],
                    Some(cas_dir.as_path()),
                )?;
                return Ok((book, Some(rpk.to_path_buf())));
            }
        }
        if let Some(sha) = book_file_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            let entry = lock_unpoisoned(&self.cache).touch(sha)?;
            let bytes = fs::read(&entry.file_path)?;
            if !is_rbk_bytes(&bytes) {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "book '{}' is not a canonical .rbk document",
                    entry.title
                )));
            }
            let book = canonical_ir::decode_rbook(&bytes)?;
            return Ok((book, Some(entry.file_path)));
        }
        Err(ReaderCoreError::InvalidRequest(
            "must specify either book_file_sha256 or (rpk_path, edition_id)".into(),
        ))
    }

    pub(super) fn collect_curator_mirror_roots(&self, extra_mirror_urls: &[String]) -> Vec<String> {
        let mut roots: Vec<String> = Vec::new();
        for raw in extra_mirror_urls {
            let trimmed = raw.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let (_, base) = derive_manifest_and_mirror_base(trimmed);
                push_mirror_root_variants(&mut roots, &base);
            }
        }
        let subs = lock_unpoisoned(&self.subscriptions).subscriptions.clone();
        for sub in subs.into_iter().filter(|s| s.enabled) {
            for raw in &sub.mirror_urls {
                let trimmed = raw.trim();
                if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                    let (_, base) = derive_manifest_and_mirror_base(trimmed);
                    push_mirror_root_variants(&mut roots, &base);
                }
            }
            if let Some(ref manifest) = sub.latest_manifest {
                for raw in &manifest.payload.bootstrap_relays {
                    let trimmed = raw.trim();
                    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                        let (_, base) = derive_manifest_and_mirror_base(trimmed);
                        push_mirror_root_variants(&mut roots, &base);
                    }
                }
            }
        }
        roots
    }

    fn verify_and_cache_tier2_blob(
        &self,
        expected_sha256: &str,
        expected_len: Option<u64>,
        fallback_mime: Option<&str>,
        fallback_kind: Option<AssetKind>,
        bytes: &[u8],
        source_tier: &str,
    ) -> Result<FetchedTier2Asset, ReaderCoreError> {
        if bytes.is_empty() {
            return Err(ReaderCoreError::DownloadFailed(
                "empty Tier 2 asset payload".into(),
            ));
        }
        if let Some(exp_len) = expected_len {
            if bytes.len() as u64 != exp_len {
                return Err(ReaderCoreError::DownloadFailed(format!(
                    "Tier 2 asset byte_len mismatch: expected {exp_len}, got {}",
                    bytes.len()
                )));
            }
        }
        let actual_sha = hex::encode(Sha256::digest(bytes));
        if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
            return Err(ReaderCoreError::DownloadFailed(format!(
                "Tier 2 asset SHA-256 mismatch: expected {expected_sha256}, got {actual_sha}"
            )));
        }

        let (mime_type, kind) = infer_asset_mime_and_kind(bytes, fallback_mime, fallback_kind);
        self.store_tier2_blob_in_primary_pool(&actual_sha, &mime_type, kind, bytes)?;
        Ok(FetchedTier2Asset {
            sha256: actual_sha,
            mime_type,
            byte_len: bytes.len() as u64,
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
            source_tier: source_tier.to_owned(),
        })
    }

    fn store_tier2_blob_in_primary_pool(
        &self,
        sha256: &str,
        mime_type: &str,
        kind: AssetKind,
        bytes: &[u8],
    ) -> Result<(), ReaderCoreError> {
        let mut pool = GlobalAssetPool::open(self.tier2_assets_dir())?;
        let extracted = ExtractedAsset {
            meta: AssetRef {
                sha256: sha256.to_ascii_lowercase(),
                mime_type: mime_type.to_owned(),
                kind,
                byte_len: bytes.len() as u64,
                width: None,
                height: None,
                original_name: None,
                font_family_token: None,
            },
            bytes: bytes.to_vec(),
        };
        pool.put_asset(&extracted)?;
        pool.flush()?;
        Ok(())
    }

    /// Inspects a locally cached `.cbz` comic/manga/scanned-book archive and returns its
    /// naturally ordered list of image pages.
    pub fn inspect_cbz_book(&self, file_sha256: &str) -> Result<ParsedComicBook, ReaderCoreError> {
        let entry = lock_unpoisoned(&self.cache).touch(file_sha256)?;
        inspect_cbz_file(&entry.file_path, &entry.title)
    }

    /// Extracts a single `0`-indexed page from a locally cached `.cbz` archive as Base64.
    pub fn read_cbz_page_base64(
        &self,
        file_sha256: &str,
        page_index: usize,
    ) -> Result<ComicPagePayload, ReaderCoreError> {
        let entry = lock_unpoisoned(&self.cache).touch(file_sha256)?;
        read_cbz_page_file(&entry.file_path, page_index)
    }

    /// Validates, touches, and returns the canonical local filesystem path of a cached book so the
    /// desktop shell can safely launch allowed non-executable book formats (`.djvu`, `.mobi`,
    /// `.azw3`, `.cbr`, `.pdf`, `.epub`, etc.) in the user's preferred native system viewer.
    pub fn book_file_path(&self, file_sha256: &str) -> Result<PathBuf, ReaderCoreError> {
        let mut cache = lock_unpoisoned(&self.cache);
        let books_dir = cache.books_dir().to_path_buf();
        let entry = cache
            .get(file_sha256)
            .ok_or_else(|| ReaderCoreError::BookNotFound(file_sha256.to_owned()))?
            .clone();
        let canonical =
            crate::formats::validate_external_book_file(&entry.file_path, &books_dir, &entry.format)?;
        cache.touch(file_sha256)?;
        Ok(canonical)
    }

    /// Returns Base64-encoded bytes of a locally cached `.pdf` for the built-in PDF.js canvas reader.
    ///
    /// Strictly verifies that the entry is a cached PDF inside `books_dir`, is a regular
    /// non-symlink file, fits within the safe IPC read bound, and starts with a `%PDF-` header so
    /// this endpoint can never be abused to exfiltrate arbitrary non-PDF files.
    pub fn read_pdf_base64(&self, file_sha256: &str) -> Result<String, ReaderCoreError> {
        let (canonical_path, entry_sha) = {
            let cache = lock_unpoisoned(&self.cache);
            let books_dir = cache.books_dir().to_path_buf();
            let entry = cache
                .get(file_sha256)
                .ok_or_else(|| ReaderCoreError::BookNotFound(file_sha256.to_owned()))?;
            if !entry.format.eq_ignore_ascii_case("pdf") {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "book '{}' has format '{}', not 'pdf'",
                    file_sha256, entry.format
                )));
            }
            let canonical = crate::formats::validate_external_book_file(
                &entry.file_path,
                &books_dir,
                "pdf",
            )?;
            (canonical, entry.file_sha256.clone())
        };

        const MAX_PDF_BASE64_BYTES: u64 = 256 * 1024 * 1024;
        let meta = fs::metadata(&canonical_path)?;
        if meta.len() > MAX_PDF_BASE64_BYTES {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "PDF exceeds maximum in-app IPC size ({MAX_PDF_BASE64_BYTES} bytes)"
            )));
        }

        let bytes = fs::read(&canonical_path)?;
        if !bytes.starts_with(b"%PDF-") {
            return Err(ReaderCoreError::InvalidRequest(
                "refusing to read cached book as PDF: file does not start with a valid %PDF- header"
                    .into(),
            ));
        }

        let _ = lock_unpoisoned(&self.cache).touch(&entry_sha);
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn save_reading_progress(
        &self,
        progress: ReadingProgress,
    ) -> Result<ReadingProgress, ReaderCoreError> {
        lock_unpoisoned(&self.cache).save_progress(progress)
    }

    pub fn get_reading_progress(&self, file_sha256: &str) -> Option<ReadingProgress> {
        lock_unpoisoned(&self.cache).get_progress(file_sha256)
    }

    /// Returns all saved per-book reading progress bookmarks keyed by lowercase `file_sha256`.
    pub fn list_reading_progress(&self) -> HashMap<String, ReadingProgress> {
        lock_unpoisoned(&self.cache).list_progress()
    }

    /// Returns all saved passage highlights and notes for `file_sha256`, sorted by chapter order.
    pub fn list_book_annotations(&self, file_sha256: &str) -> Vec<BookAnnotation> {
        lock_unpoisoned(&self.annotations).list_for_book(file_sha256)
    }

    /// Returns per-book highlight/note counts keyed by lowercase `file_sha256` for Library cards.
    pub fn list_annotation_counts(&self) -> HashMap<String, usize> {
        lock_unpoisoned(&self.annotations).counts_by_book()
    }

    /// Creates a new highlight/annotation or updates an existing one by `id`.
    pub fn save_book_annotation(
        &self,
        req: SaveAnnotationRequest,
    ) -> Result<BookAnnotation, ReaderCoreError> {
        lock_unpoisoned(&self.annotations).upsert(req)
    }

    /// Deletes a single annotation by `(file_sha256, annotation_id)`.
    pub fn delete_book_annotation(
        &self,
        file_sha256: &str,
        annotation_id: &str,
    ) -> Result<bool, ReaderCoreError> {
        lock_unpoisoned(&self.annotations)
            .delete(file_sha256, annotation_id)
    }

    /// Exports all highlights and notes for a book as Markdown (`.md`) or structured JSON (`.json`).
    pub fn export_book_annotations(
        &self,
        file_sha256: &str,
        format: &str,
        output_path: Option<&Path>,
        title_override: Option<&str>,
        author_override: Option<&str>,
    ) -> Result<ExportedAnnotationsResult, ReaderCoreError> {
        let cached = lock_unpoisoned(&self.cache).get(file_sha256).cloned();
        let title = title_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| cached.as_ref().map(|b| b.title.clone()))
            .unwrap_or_else(|| "Untitled Book".to_owned());
        let author = author_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| cached.and_then(|b| b.author));

        let annotations = lock_unpoisoned(&self.annotations).list_for_book(file_sha256);
        let norm_ext = match format.trim().to_ascii_lowercase().as_str() {
            "json" => "json",
            "md" | "markdown" => "md",
            other => {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "unsupported annotations export format '{other}' (expected 'md' or 'json')"
                )));
            }
        };
        let target_path = match output_path {
            Some(p) => p.to_path_buf(),
            None => {
                let stem = sanitize_export_stem(&title);
                self.exports_dir().join(format!("{stem}_notes.{norm_ext}"))
            }
        };

        write_annotations_export_file(
            file_sha256,
            &title,
            author.as_deref(),
            &annotations,
            norm_ext,
            &target_path,
        )
    }

    // =========================================================================
    // Personal Library: Metadata, Custom Shelves, Tags, Series & Bulk Import
    // =========================================================================

    /// Updates bibliographic or personal-library metadata (status, shelves, tags, series, ISBN/DOI)
    /// for a cached book, preserving omitted fields and clearing empty strings.
    pub fn update_book_metadata(
        &self,
        req: UpdateBookMetadataRequest,
    ) -> Result<CachedBookEntry, ReaderCoreError> {
        let updated = lock_unpoisoned(&self.cache).update_book_metadata(req)?;
        self.refresh_wifi_sync_catalog();
        Ok(updated)
    }

    pub fn list_shelves(&self) -> Vec<String> {
        lock_unpoisoned(&self.cache).list_shelves()
    }

    pub fn create_shelf(&self, name: &str) -> Result<Vec<String>, ReaderCoreError> {
        lock_unpoisoned(&self.cache).create_shelf(name)
    }

    pub fn rename_shelf(
        &self,
        old_name: &str,
        new_name: &str,
    ) -> Result<Vec<String>, ReaderCoreError> {
        lock_unpoisoned(&self.cache).rename_shelf(old_name, new_name)
    }

    pub fn delete_shelf(&self, name: &str) -> Result<Vec<String>, ReaderCoreError> {
        lock_unpoisoned(&self.cache).delete_shelf(name)
    }

    pub fn batch_assign_shelf(
        &self,
        file_sha256s: &[String],
        shelf: &str,
        add: bool,
    ) -> Result<usize, ReaderCoreError> {
        lock_unpoisoned(&self.cache).batch_assign_shelf(file_sha256s, shelf, add)
    }

    /// Scans a local folder or Calibre library (`metadata.db`), deduplicates cached SHA-256s,
    /// auto-pins and imports supported DRM-free personal books (preventing mid-import rolling
    /// cache eviction), applies discovered metadata, and flushes the index & Wi-Fi catalog once.
    pub fn bulk_import_folder(
        &self,
        req: BulkImportRequest,
    ) -> Result<BulkImportReport, ReaderCoreError> {
        const LARGE_FILE_STREAM_HASH_THRESHOLD: u64 = 32 * 1024 * 1024;
        const CHECKPOINT_EVERY: usize = 100;

        let (source_kind, candidates, mut warnings) =
            scan_library_folder_or_calibre(&req.folder_path)?;
        let scanned = candidates.len();
        let target_shelf = req
            .shelf
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref shelf_name) = target_shelf {
            let _ = self.create_shelf(shelf_name);
        }

        let max_books = req.max_books.unwrap_or(usize::MAX).max(1);
        let session = Arc::clone(&lock_unpoisoned(&self.session));
        let mut imported = 0usize;
        let mut skipped_existing = 0usize;
        let mut failed = 0usize;
        let mut imported_books = Vec::new();
        let mut dirty_since_checkpoint = 0usize;

        for candidate in candidates.into_iter().take(max_books) {
            let file_size = fs::metadata(&candidate.file_path)
                .map(|m| m.len())
                .unwrap_or(0);

            // For very large files (>32 MiB), stream-hash first so already-imported PDFs/CBZs
            // are skipped without allocating them into RAM; for normal ebooks, read and hash ONCE.
            let (bytes, sha_hex) = if file_size > LARGE_FILE_STREAM_HASH_THRESHOLD {
                let sha_hex = match compute_file_sha256_hex(&candidate.file_path) {
                    Ok(h) => h,
                    Err(err) => {
                        failed += 1;
                        warnings.push(format!(
                            "Failed to hash '{}': {err}",
                            candidate.file_path.display()
                        ));
                        continue;
                    }
                };
                if lock_unpoisoned(&self.cache).get(&sha_hex).is_some() {
                    skipped_existing += 1;
                    continue;
                }
                let bytes = match fs::read(&candidate.file_path) {
                    Ok(b) => b,
                    Err(err) => {
                        failed += 1;
                        warnings.push(format!(
                            "Failed to read '{}': {err}",
                            candidate.file_path.display()
                        ));
                        continue;
                    }
                };
                (bytes, sha_hex)
            } else {
                let bytes = match fs::read(&candidate.file_path) {
                    Ok(b) => b,
                    Err(err) => {
                        failed += 1;
                        warnings.push(format!(
                            "Failed to read '{}': {err}",
                            candidate.file_path.display()
                        ));
                        continue;
                    }
                };
                let sha_hex = hex::encode(Sha256::digest(&bytes));
                if lock_unpoisoned(&self.cache).get(&sha_hex).is_some() {
                    skipped_existing += 1;
                    continue;
                }
                (bytes, sha_hex)
            };

            let mut ext = normalize_format_hint("", &candidate.file_path);
            if is_rbk_bytes(&bytes) {
                ext = "rbk".to_owned();
            }
            if let Err(err) = crate::formats::validate_imported_book_magic(&bytes, &ext) {
                failed += 1;
                warnings.push(format!(
                    "Skipped '{}': {err}",
                    candidate.file_path.display()
                ));
                continue;
            }
            let (resolved_title, resolved_author, resolved_lang, resolved_year, work_cluster_id) =
                resolve_local_book_metadata(
                    &bytes,
                    &ext,
                    &candidate.file_path,
                    candidate.title.clone(),
                    candidate.author.clone(),
                    candidate.language.clone(),
                    candidate.year,
                );

            let (cache_dir, torrents_dir) = lock_unpoisoned(&self.cache).storage_dirs();
            let prepared = match crate::seeder::prepare_book_storage(
                &cache_dir,
                &torrents_dir,
                &bytes,
                &ext,
                &resolved_title,
                vec![],
                Some(&sha_hex),
            ) {
                Ok(p) => p,
                Err(err) => {
                    failed += 1;
                    warnings.push(format!(
                        "Failed to import '{}': {err}",
                        candidate.file_path.display()
                    ));
                    continue;
                }
            };

            let mut cache = lock_unpoisoned(&self.cache);
            let entry = match cache.commit_prepared_book(
                prepared,
                work_cluster_id,
                resolved_title,
                resolved_author,
                resolved_lang,
                resolved_year,
                "local-import".to_owned(),
                &session,
                crate::seeder::StorePromoteOptions {
                    precomputed_sha256: Some(sha_hex),
                    pin_by_default: true,
                    defer_persist: true,
                },
            ) {
                Ok((e, _)) => e,
                Err(err) => {
                    failed += 1;
                    warnings.push(format!(
                        "Failed to import '{}': {err}",
                        candidate.file_path.display()
                    ));
                    continue;
                }
            };

            let needs_meta_update = req.reading_status.is_some()
                || target_shelf.is_some()
                || !candidate.tags.is_empty()
                || candidate.series_name.is_some()
                || candidate.series_index.is_some()
                || candidate.isbn13.is_some()
                || candidate.doi.is_some();

            let final_entry = if needs_meta_update {
                let mut shelves = entry.shelves.clone();
                if let Some(ref sh) = target_shelf {
                    if !shelves.iter().any(|s| s.eq_ignore_ascii_case(sh)) {
                        shelves.push(sh.clone());
                    }
                }
                let meta_req = UpdateBookMetadataRequest {
                    file_sha256: entry.file_sha256.clone(),
                    title: None,
                    author: None,
                    language: None,
                    year: None,
                    clear_year: false,
                    reading_status: req.reading_status,
                    shelves: if target_shelf.is_some() {
                        Some(shelves)
                    } else {
                        None
                    },
                    tags: if !candidate.tags.is_empty() {
                        Some(candidate.tags)
                    } else {
                        None
                    },
                    series_name: candidate.series_name,
                    series_index: candidate.series_index,
                    clear_series_index: false,
                    isbn13: candidate.isbn13,
                    doi: candidate.doi,
                };
                cache.update_book_metadata_deferred(meta_req).unwrap_or(entry)
            } else {
                entry
            };

            imported += 1;
            dirty_since_checkpoint += 1;
            imported_books.push(final_entry);

            if dirty_since_checkpoint >= CHECKPOINT_EVERY {
                let _ = cache.flush_index();
                dirty_since_checkpoint = 0;
            }
        }

        if imported > 0 {
            let (used_bytes, budget_bytes) = {
                let mut cache = lock_unpoisoned(&self.cache);
                let _ = cache.enforce_rolling_budget(&session);
                cache.flush_index()?;
                (cache.total_used_bytes(), cache.budget_bytes())
            };
            if used_bytes > budget_bytes {
                warnings.push(format!(
                    "Imported personal books were auto-pinned to prevent eviction (library size {:.1} MiB exceeds rolling cache budget {:.1} MiB; you can raise the budget in Settings).",
                    used_bytes as f64 / (1024.0 * 1024.0),
                    budget_bytes as f64 / (1024.0 * 1024.0),
                ));
            }
            self.refresh_wifi_sync_catalog();
        }

        Ok(BulkImportReport {
            source_kind,
            scanned,
            imported,
            skipped_existing,
            failed,
            warnings,
            imported_books,
        })
    }
}

fn resolve_local_book_metadata(
    bytes: &[u8],
    ext: &str,
    source_path: &Path,
    title: Option<String>,
    author: Option<String>,
    language: Option<String>,
    year: Option<i64>,
) -> (String, Option<String>, Option<String>, Option<i64>, Option<String>) {
    if ext == "rbk" {
        match canonical_ir::decode_rbook(bytes) {
            Ok(book) => {
                let book_author = if book.metadata.authors.is_empty() {
                    None
                } else {
                    Some(book.metadata.authors.join(", "))
                };
                let wcid = if book.work_cluster_id.trim().is_empty() {
                    None
                } else {
                    Some(book.work_cluster_id)
                };
                (
                    title.unwrap_or(book.metadata.title),
                    author.or(book_author),
                    language.or(book.metadata.language),
                    year.or(book.metadata.year),
                    wcid,
                )
            }
            Err(_) => (
                title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                author,
                language,
                year,
                None,
            ),
        }
    } else if ext == "epub" {
        match crate::epub::parse_epub_bytes(bytes) {
            Ok(parsed) => (
                title.unwrap_or(parsed.title),
                author.or(parsed.author),
                language.or(parsed.language),
                year,
                None,
            ),
            Err(_) => (
                title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                author,
                language,
                year,
                None,
            ),
        }
    } else if ext == "fb2" {
        match parse_fb2_bytes(bytes) {
            Ok(parsed) => (
                title.unwrap_or(parsed.title),
                author.or(parsed.author),
                language.or(parsed.language),
                year,
                None,
            ),
            Err(_) => (
                title.unwrap_or_else(|| fallback_title_from_path(source_path)),
                author,
                language,
                year,
                None,
            ),
        }
    } else {
        (
            title.unwrap_or_else(|| fallback_title_from_path(source_path)),
            author,
            language,
            year,
            None,
        )
    }
}

pub(super) fn fallback_title_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported Book")
        .replace(['_', '-'], " ")
}

#[derive(Debug)]
pub(super) struct EngineCodecHttpFetcher {
    socks5_proxy: Option<String>,
    blocked_reason: Option<String>,
}

impl CodecHttpFetcher for EngineCodecHttpFetcher {
    fn fetch_url(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        if let Some(ref reason) = self.blocked_reason {
            return Err(reason.clone());
        }
        fetch_url_bytes(
            url,
            self.socks5_proxy.as_deref(),
            Duration::from_secs(60),
            max_bytes,
            Some("application/octet-stream"),
        )
        .map_err(|e| e.to_string())
    }
}

fn normalize_sha256_hex(raw: &str, field: &str) -> Result<String, ReaderCoreError> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.len() != 64 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "{field} must be a 64-character hex SHA-256 digest"
        )));
    }
    Ok(clean)
}

fn push_mirror_root_variants(out: &mut Vec<String>, base: &str) {
    let clean = base.trim().trim_end_matches('/').to_owned();
    if clean.is_empty() {
        return;
    }
    if !out.iter().any(|u| u == &clean) {
        out.push(clean.clone());
    }
    if let Some(parent) = clean.strip_suffix("/catalog") {
        if (parent.starts_with("http://") || parent.starts_with("https://"))
            && parent.len() > "https://".len()
            && !out.iter().any(|u| u == parent)
        {
            out.push(parent.to_owned());
        }
    }
}

fn normalize_infohash_token(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    trimmed
        .strip_prefix("urn:btmh:1220")
        .or_else(|| trimmed.strip_prefix("btmh:1220"))
        .or_else(|| trimmed.strip_prefix("urn:btih:"))
        .or_else(|| trimmed.strip_prefix("btih:"))
        .unwrap_or(&trimmed)
        .to_owned()
}

fn save_cached_tier3_file(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
) -> Result<PathBuf, ReaderCoreError> {
    fs::create_dir_all(dir)?;
    let dest = dir.join(filename);
    let tmp = dir.join(format!("{filename}.tmp"));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

fn build_facsimile_page_response(
    page_number: u32,
    print_label: Option<String>,
    confidence: Option<u8>,
    reason: Option<String>,
    bytes: &[u8],
    source_tier: &str,
) -> Result<FetchedFacsimilePage, ReaderCoreError> {
    if bytes.is_empty() {
        return Err(ReaderCoreError::DownloadFailed(
            "empty Tier 3 facsimile payload".into(),
        ));
    }
    let (mime_type, _) =
        infer_asset_mime_and_kind(bytes, None, Some(AssetKind::Other));
    let kind = if mime_type == "application/pdf" {
        "pdf"
    } else if mime_type.starts_with("image/") {
        "image"
    } else {
        return Err(ReaderCoreError::DownloadFailed(format!(
            "unrecognized Tier 3 facsimile content type '{mime_type}'"
        )));
    };
    Ok(FetchedFacsimilePage {
        page_number,
        print_label,
        confidence,
        reason,
        kind: kind.to_owned(),
        mime_type,
        byte_len: bytes.len() as u64,
        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        source_tier: source_tier.to_owned(),
    })
}

fn extract_facsimile_from_container_bytes(
    bytes: &[u8],
    page_number: u32,
    print_label: Option<String>,
    confidence: Option<u8>,
    reason: Option<String>,
    source_tier: &str,
    cache_dir: Option<&Path>,
) -> Result<FetchedFacsimilePage, ReaderCoreError> {
    if bytes.starts_with(b"PK\x03\x04") {
        if let Some(dir) = cache_dir {
            let _ = save_cached_tier3_file(dir, "source.cbz", bytes);
        }
        let page = read_cbz_page_bytes(bytes, (page_number - 1) as usize)?;
        let decoded_len = base64::engine::general_purpose::STANDARD
            .decode(&page.data_base64)
            .map(|b| b.len() as u64)
            .unwrap_or(0);
        return Ok(FetchedFacsimilePage {
            page_number,
            print_label,
            confidence,
            reason,
            kind: "image".to_owned(),
            mime_type: page.mime_type,
            data_base64: page.data_base64,
            byte_len: decoded_len,
            source_tier: source_tier.to_owned(),
        });
    }
    if bytes.starts_with(b"%PDF-") {
        if let Some(dir) = cache_dir {
            let _ = save_cached_tier3_file(dir, "source.pdf", bytes);
        }
        return build_facsimile_page_response(
            page_number,
            print_label,
            confidence,
            reason,
            bytes,
            source_tier,
        );
    }
    let resp = build_facsimile_page_response(
        page_number,
        print_label,
        confidence,
        reason,
        bytes,
        source_tier,
    )?;
    if let Some(dir) = cache_dir {
        let ext = ext_for_asset_mime(&resp.mime_type);
        let _ = save_cached_tier3_file(dir, &format!("page_{page_number}.{ext}"), bytes);
    }
    Ok(resp)
}

