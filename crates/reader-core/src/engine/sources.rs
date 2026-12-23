use super::*;

impl ReaderEngine {
    pub fn list_opds_catalogs(&self) -> Vec<OpdsCatalogView> {
        lock_unpoisoned(&self.opds_catalogs).views()
    }

    pub fn list_opds_presets(&self) -> Vec<OpdsCatalogPreset> {
        let store = lock_unpoisoned(&self.opds_catalogs);
        builtin_opds_presets(&store)
    }

    /// Probes (discovering OPDS 1.2 OpenSearch or OPDS 2.0 search templates) and subscribes
    /// to an external OPDS 1.2/2.0 library catalog.
    #[allow(clippy::too_many_arguments)]
    pub fn add_opds_catalog(
        &self,
        id: Option<String>,
        alias: Option<String>,
        url: String,
        search_template_hint: Option<String>,
        feed_format_hint: Option<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Vec<OpdsCatalogView>, ReaderCoreError> {
        let trimmed_url = url.trim().to_owned();
        if !trimmed_url.starts_with("http://") && !trimmed_url.starts_with("https://") {
            return Err(ReaderCoreError::InvalidRequest(
                "OPDS catalog URL must start with http:// or https://".into(),
            ));
        }
        let socks5_proxy = self.resolve_http_proxy_policy()?;

        let (resolved_title, resolved_format, resolved_template) = match probe_opds_catalog(
            &trimmed_url,
            username.as_deref(),
            password.as_deref(),
            socks5_proxy.as_deref(),
            Duration::from_secs(12),
        ) {
            Ok(probed) => (
                probed.detected_title,
                probed.feed_format,
                probed.search_template.or(search_template_hint),
            ),
            Err(err) => {
                // Allow pre-configured presets with a known search template only when no auth error
                let is_auth_err = err.to_string().contains("401") || err.to_string().contains("403");
                if !is_auth_err && search_template_hint.is_some() && id.is_some() {
                    warn!(url = %trimmed_url, %err, "OPDS probe failed for preset; saving with known search template");
                    (
                        None,
                        feed_format_hint.unwrap_or_else(|| "opds-1.2".to_owned()),
                        search_template_hint,
                    )
                } else {
                    return Err(err);
                }
            }
        };

        let final_alias = alias
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .or(resolved_title)
            .unwrap_or_else(|| {
                trimmed_url
                    .trim_start_matches("https://")
                    .trim_start_matches("http://")
                    .split('/')
                    .next()
                    .unwrap_or("OPDS Library")
                    .to_owned()
            });

        let sub = make_opds_subscription(
            id,
            final_alias,
            trimmed_url,
            resolved_template,
            resolved_format,
            username,
            password,
        );

        let mut store = lock_unpoisoned(&self.opds_catalogs);
        store.upsert(sub);
        store.save_atomic(&self.opds_path)?;
        Ok(store.views())
    }

    pub fn toggle_opds_catalog(
        &self,
        id_or_alias: &str,
        enabled: bool,
    ) -> Result<Vec<OpdsCatalogView>, ReaderCoreError> {
        let mut store = lock_unpoisoned(&self.opds_catalogs);
        let Some(cat) = store.find_mut(id_or_alias) else {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "OPDS catalog '{id_or_alias}' not found"
            )));
        };
        cat.enabled = enabled;
        store.save_atomic(&self.opds_path)?;
        Ok(store.views())
    }

    pub fn remove_opds_catalog(
        &self,
        id_or_alias: &str,
    ) -> Result<Vec<OpdsCatalogView>, ReaderCoreError> {
        let mut store = lock_unpoisoned(&self.opds_catalogs);
        store.remove(id_or_alias);
        store.save_atomic(&self.opds_path)?;
        Ok(store.views())
    }

    pub fn list_nostr_relays(&self) -> Vec<NostrRelaySubscription> {
        lock_unpoisoned(&self.nostr_relays).relays.clone()
    }

    pub fn list_nostr_relay_presets(&self) -> Vec<NostrRelayPreset> {
        let store = lock_unpoisoned(&self.nostr_relays);
        builtin_nostr_relay_presets(&store)
    }

    /// Returns the public view of the local Nostr publisher identity (generating one lazily if needed).
    pub fn nostr_identity(&self) -> Result<NostrIdentityView, ReaderCoreError> {
        let id = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        Ok(id.view())
    }

    /// Probes (via NIP-11 / WebSocket) and subscribes to a Nostr relay (`wss://`, `ws://`, or `.onion` over `SOCKS5h`).
    #[allow(clippy::too_many_arguments)]
    pub fn add_nostr_relay(
        &self,
        id: Option<String>,
        alias: Option<String>,
        url: String,
        nip35_enabled: bool,
        directory_enabled: bool,
        books_only: bool,
        supports_nip50_hint: Option<bool>,
    ) -> Result<Vec<NostrRelaySubscription>, ReaderCoreError> {
        let trimmed_url = url.trim().to_owned();
        if !trimmed_url.starts_with("wss://") && !trimmed_url.starts_with("ws://") {
            return Err(ReaderCoreError::InvalidRequest(
                "Nostr relay URL must start with wss:// or ws://".into(),
            ));
        }
        let socks5_proxy = self.resolve_http_proxy_policy()?;

        let (detected_name, detected_nip50) = match probe_nostr_relay(
            &trimmed_url,
            socks5_proxy.as_deref(),
            Duration::from_secs(8),
        ) {
            Ok(probed) => (
                probed.detected_name,
                probed.supports_nip50 || supports_nip50_hint.unwrap_or(false),
            ),
            Err(err) => {
                // Allow curated presets to be saved even if temporarily unreachable
                if id.is_some() {
                    warn!(url = %trimmed_url, %err, "Nostr relay probe failed for preset; saving with hint");
                    (None, supports_nip50_hint.unwrap_or(false))
                } else {
                    return Err(err);
                }
            }
        };

        let final_alias = alias
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .or(detected_name)
            .unwrap_or_else(|| {
                trimmed_url
                    .trim_start_matches("wss://")
                    .trim_start_matches("ws://")
                    .split('/')
                    .next()
                    .unwrap_or("Nostr Relay")
                    .to_owned()
            });

        let sub = make_nostr_relay_subscription(
            id,
            final_alias,
            trimmed_url,
            nip35_enabled,
            directory_enabled,
            detected_nip50,
            books_only,
        );

        let mut store = lock_unpoisoned(&self.nostr_relays);
        store.upsert(sub);
        store.save_atomic(&self.nostr_relays_path)?;
        Ok(store.relays.clone())
    }

    pub fn update_nostr_relay(
        &self,
        id: &str,
        enabled: Option<bool>,
        nip35_enabled: Option<bool>,
        directory_enabled: Option<bool>,
        books_only: Option<bool>,
    ) -> Result<Vec<NostrRelaySubscription>, ReaderCoreError> {
        let mut store = lock_unpoisoned(&self.nostr_relays);
        if !store.update_options(id, enabled, nip35_enabled, directory_enabled, books_only) {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "Nostr relay '{id}' not found"
            )));
        }
        store.save_atomic(&self.nostr_relays_path)?;
        Ok(store.relays.clone())
    }

    pub fn remove_nostr_relay(
        &self,
        id_or_url: &str,
    ) -> Result<Vec<NostrRelaySubscription>, ReaderCoreError> {
        let mut store = lock_unpoisoned(&self.nostr_relays);
        store.remove(id_or_url);
        store.save_atomic(&self.nostr_relays_path)?;
        Ok(store.relays.clone())
    }

    /// Queries all enabled Nostr directory relays for community-announced Raivo Curators (`kind: 30078`).
    pub fn discover_nostr_directory_curators(
        &self,
    ) -> Result<NostrDirectoryRefreshReport, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let relays = lock_unpoisoned(&self.nostr_relays).relays.clone();
        let subscribed_ids: HashSet<String> = lock_unpoisoned(&self.subscriptions)
            .subscriptions
            .iter()
            .filter_map(|s| s.curator_id().ok())
            .collect();
        Ok(discover_nostr_community_curators(
            &relays,
            &subscribed_ids,
            socks5_proxy.as_deref(),
            Duration::from_secs(7),
        ))
    }

    /// Publishes one of the user's subscribed Raivo Curators to all enabled Nostr directory relays (`kind: 30078`).
    pub fn publish_curator_to_nostr(
        &self,
        alias_or_id: &str,
        description_override: Option<String>,
    ) -> Result<NostrPublishReport, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let mut invite = {
            let store = lock_unpoisoned(&self.subscriptions);
            let sub = store
                .subscriptions
                .iter()
                .find(|s| {
                    s.alias == alias_or_id
                        || s.curator_id()
                            .map(|id| id == alias_or_id)
                            .unwrap_or(false)
                })
                .ok_or_else(|| {
                    ReaderCoreError::InvalidRequest(format!(
                        "subscribed curator '{alias_or_id}' not found"
                    ))
                })?;
            CuratorInvite::from_subscription(sub)?
        };
        if let Some(desc) = description_override.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
            invite.description = Some(desc);
        }
        let identity = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        let sk = identity.secret_key_bytes()?;
        let relays = lock_unpoisoned(&self.nostr_relays).relays.clone();
        publish_curator_to_nostr_directory(
            &sk,
            &invite,
            &relays,
            socks5_proxy.as_deref(),
            Duration::from_secs(8),
        )
    }

    /// Publishes a locally cached Hot BitTorrent v2 book as a signed NIP-35 (`kind: 2003`) event
    /// to all enabled Nostr NIP-35 relays so other peers can discover and swarm-download it.
    pub fn publish_book_to_nostr(
        &self,
        file_sha256: &str,
    ) -> Result<NostrPublishReport, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let book = lock_unpoisoned(&self.cache)
            .get(file_sha256)
            .cloned()
            .ok_or_else(|| {
                ReaderCoreError::BookNotFound(format!("book '{file_sha256}' not found in local shelf"))
            })?;
        let identity = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        let sk = identity.secret_key_bytes()?;
        let relays = lock_unpoisoned(&self.nostr_relays).relays.clone();
        publish_book_to_nostr_nip35(
            &sk,
            &book,
            &[],
            &relays,
            socks5_proxy.as_deref(),
            Duration::from_secs(8),
        )
    }

    /// Subscribes (or updates) an independent curator with a pinned Ed25519 / M-of-N policy.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_curator(
        &self,
        alias: String,
        governance: GovernancePolicy,
        trust_priority: u32,
        local_shard_dir: Option<PathBuf>,
        nostr_relays: Vec<String>,
        mirror_urls: Vec<String>,
        verified_manifest: Option<SignedRootManifest>,
    ) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        let mut store = lock_unpoisoned(&self.subscriptions);
        let mut sub = CuratorSubscription::new(&alias, governance, trust_priority)?;
        sub.local_shard_dir = local_shard_dir;
        sub.nostr_relays = nostr_relays;
        sub.mirror_urls = mirror_urls;
        let cid = sub.curator_id()?;
        store.upsert(sub)?;
        if let Some(m) = verified_manifest {
            store.apply_verified_manifest(&cid, m)?;
        }
        store.save_atomic(&self.subs_path)?;
        lock_unpoisoned(&self.shard_cache).remove(&cid);
        Ok(store.subscriptions.clone())
    }

    pub fn remove_curator(&self, alias_or_id: &str) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        let mut store = lock_unpoisoned(&self.subscriptions);
        let cid = store
            .find(alias_or_id)
            .and_then(|s| s.curator_id().ok());
        store.remove(alias_or_id);
        store.save_atomic(&self.subs_path)?;
        if let Some(id) = cid {
            lock_unpoisoned(&self.shard_cache).remove(&id);
        } else {
            lock_unpoisoned(&self.shard_cache).clear();
        }
        Ok(store.subscriptions.clone())
    }

    pub fn list_curators(&self) -> Vec<CuratorSubscription> {
        lock_unpoisoned(&self.subscriptions).subscriptions.clone()
    }

    /// Subscribes to a curator from a validated [`CuratorInvite`].
    pub fn subscribe_invite(
        &self,
        mut invite: CuratorInvite,
    ) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        invite.local_shard_dir = None;
        let sub = invite.to_subscription()?;
        let cid = sub.curator_id()?;
        let mut store = lock_unpoisoned(&self.subscriptions);
        store.upsert(sub)?;
        store.save_atomic(&self.subs_path)?;
        lock_unpoisoned(&self.shard_cache).remove(&cid);
        Ok(store.subscriptions.clone())
    }

    /// Parses and subscribes to a single `raivo://subscribe?...` invite URI.
    pub fn subscribe_invite_uri(
        &self,
        uri: &str,
    ) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        match parse_raivo_uri(uri)? {
            RaivoLink::Subscribe(invite) => self.subscribe_invite(invite),
            RaivoLink::PackInline(pack) => Ok(self.import_curator_pack(pack, None)?.subscriptions),
            RaivoLink::PackUrl { url, .. } => {
                let pack = self.fetch_curator_pack_url(&url)?;
                Ok(self.import_curator_pack(pack, None)?.subscriptions)
            }
        }
    }

    /// Imports selected (or all) curators from a shareable [`CuratorPack`].
    pub fn import_curator_pack(
        &self,
        pack: CuratorPack,
        selected_canonical_ids: Option<&[String]>,
    ) -> Result<PackImportReport, ReaderCoreError> {
        pack.validate()?;
        let mut store = lock_unpoisoned(&self.subscriptions);
        let mut imported = 0usize;
        let mut invalidate_ids = Vec::new();
        for invite in &pack.curators {
            let cid = invite.canonical_id()?;
            if let Some(selected) = selected_canonical_ids {
                if !selected.iter().any(|s| s == &cid) {
                    continue;
                }
            }
            let mut sanitized = invite.clone();
            sanitized.local_shard_dir = None;
            store.upsert(sanitized.to_subscription()?)?;
            invalidate_ids.push(cid);
            imported += 1;
        }
        store.save_atomic(&self.subs_path)?;
        let mut sc = lock_unpoisoned(&self.shard_cache);
        for id in invalidate_ids {
            sc.remove(&id);
        }
        Ok(PackImportReport {
            pack_name: pack.pack_name,
            curators_imported: imported,
            subscriptions: store.subscriptions.clone(),
        })
    }

    /// Downloads and validates a remote [`CuratorPack`] JSON URL, respecting configured SOCKS5 proxy.
    pub fn fetch_curator_pack_url(&self, url: &str) -> Result<CuratorPack, ReaderCoreError> {
        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let mut pack = fetch_curator_pack_from_url(
            url,
            socks5_proxy.as_deref(),
            Duration::from_secs(15),
        )?;
        for inv in &mut pack.curators {
            inv.local_shard_dir = None;
        }
        Ok(pack)
    }

    /// Generates a clickable `raivo://subscribe?...` invite link for an existing subscribed curator.
    pub fn export_curator_invite(&self, alias_or_id: &str) -> Result<String, ReaderCoreError> {
        let store = lock_unpoisoned(&self.subscriptions);
        let sub = store.find(alias_or_id).ok_or_else(|| {
            ReaderCoreError::InvalidRequest(format!("curator '{alias_or_id}' not found"))
        })?;
        Ok(CuratorInvite::from_subscription(sub)?.to_uri()?)
    }

    /// Exports all currently subscribed curators as a shareable OPML-style [`CuratorPack`].
    pub fn export_curator_pack(
        &self,
        pack_name: String,
        description: Option<String>,
    ) -> Result<CuratorPack, ReaderCoreError> {
        let store = lock_unpoisoned(&self.subscriptions);
        if store.subscriptions.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "subscribe to at least one curator before exporting a Curator Pack".into(),
            ));
        }
        Ok(CuratorPack::from_subscriptions(
            pack_name,
            description,
            None,
            &store.subscriptions,
        )?)
    }

    /// Lists sibling curators cryptographically vouched for by currently subscribed curators'
    /// verified manifests (Web-of-Trust discovery).
    pub fn list_recommended_curators(&self) -> Vec<DiscoveredCurator> {
        lock_unpoisoned(&self.subscriptions).recommended_curators()
    }

    /// One-click subscribes to a Web-of-Trust recommended curator by its canonical ID.
    pub fn subscribe_recommended_curator(
        &self,
        canonical_id: &str,
    ) -> Result<Vec<CuratorSubscription>, ReaderCoreError> {
        let (rec, all_vouchers_local_only) = {
            let store = lock_unpoisoned(&self.subscriptions);
            let recs = store.recommended_curators();
            let rec = recs
                .into_iter()
                .find(|r| r.canonical_id == canonical_id)
                .ok_or_else(|| {
                    ReaderCoreError::InvalidRequest(format!(
                        "recommended curator '{canonical_id}' not found in verified manifests"
                    ))
                })?;
            let all_local = !rec.recommended_by.is_empty()
                && rec.recommended_by.iter().all(|alias| {
                    store.subscriptions.iter().any(|s| {
                        s.alias == *alias
                            && s.local_shard_dir.is_some()
                            && s.mirror_urls.is_empty()
                            && s.nostr_relays.is_empty()
                    })
                });
            (rec, all_local)
        };

        let trusted_local_dir = if all_vouchers_local_only {
            rec.local_shard_dir.as_deref().and_then(|raw| {
                let canon_root = std::fs::canonicalize(&self.data_dir).ok()?;
                let canon_target = std::fs::canonicalize(raw).ok()?;
                if canon_target.starts_with(&canon_root) && canon_target != canon_root {
                    Some(canon_target.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
        } else {
            None
        };

        let invite = CuratorInvite {
            alias: rec.alias,
            governance: rec.governance,
            description: rec.description,
            trust_priority: rec.suggested_priority,
            dht_salt: BEP44_DEFAULT_SALT.to_owned(),
            nostr_relays: rec.nostr_relays,
            mirror_urls: rec.mirror_urls,
            local_shard_dir: trusted_local_dir,
        };
        if invite.local_shard_dir.is_some() {
            let sub = invite.to_subscription()?;
            let cid = sub.curator_id()?;
            let mut store = lock_unpoisoned(&self.subscriptions);
            store.upsert(sub)?;
            store.save_atomic(&self.subs_path)?;
            lock_unpoisoned(&self.shard_cache).remove(&cid);
            Ok(store.subscriptions.clone())
        } else {
            self.subscribe_invite(invite)
        }
    }

    /// Synchronizes all enabled remote curator subscriptions (resolving Ed25519 / M-of-N signed
    /// manifests via HTTP/HTTPS/Tor mirrors, Nostr relays, and Mainline DHT `BEP 44`, enforcing
    /// persisted anti-rollback watermarks, and SHA-256-verifying remote `index_manifest.json`).
    pub fn sync_curators(&self) -> CuratorSyncSummary {
        let subs = lock_unpoisoned(&self.subscriptions).subscriptions.clone();
        let mut results = Vec::new();
        let mut synced_count = 0usize;
        let mut failed_count = 0usize;

        for sub in subs {
            if !sub.enabled {
                continue;
            }
            if sub.local_shard_dir.as_ref().is_some_and(|d| d.join("index_manifest.json").is_file())
                && sub.mirror_urls.is_empty()
                && sub.nostr_relays.is_empty()
            {
                let cid = sub.curator_id().unwrap_or_else(|_| sub.alias.clone());
                results.push(CuratorSyncStatus {
                    alias: sub.alias,
                    curator_id: cid,
                    synced: true,
                    sequence: sub.last_seen_sequence,
                    winning_transport: Some("local-shard".to_owned()),
                    manifest_sha256: sub
                        .latest_manifest
                        .as_ref()
                        .map(|m| m.payload.base_manifest_sha256.clone()),
                    error: None,
                });
                synced_count += 1;
                continue;
            }

            match self.sync_curator(&sub.alias) {
                Ok(st) => {
                    synced_count += 1;
                    results.push(st);
                }
                Err(err) => {
                    failed_count += 1;
                    let cid = sub.curator_id().unwrap_or_else(|_| sub.alias.clone());
                    results.push(CuratorSyncStatus {
                        alias: sub.alias,
                        curator_id: cid,
                        synced: false,
                        sequence: sub.last_seen_sequence,
                        winning_transport: None,
                        manifest_sha256: None,
                        error: Some(err.to_string()),
                    });
                }
            }
        }

        CuratorSyncSummary {
            synced_count,
            failed_count,
            results,
        }
    }

    /// Synchronizes one subscribed curator by alias or canonical ID.
    pub fn sync_curator(&self, alias_or_id: &str) -> Result<CuratorSyncStatus, ReaderCoreError> {
        let sub = lock_unpoisoned(&self.subscriptions)
            .find(alias_or_id)
            .cloned()
            .ok_or_else(|| {
                ReaderCoreError::InvalidRequest(format!("curator '{alias_or_id}' not found"))
            })?;
        let curator_id = sub.curator_id()?;
        let socks5_proxy = self.resolve_http_proxy_policy()?;

        let mut resolver = MultiTransportResolver::new().with_watermark_store(&self.watermarks_path);

        let mut mirror_bases: Vec<String> = Vec::new();
        for raw_url in &sub.mirror_urls {
            let (manifest_url, base_url) = derive_manifest_and_mirror_base(raw_url);
            if !mirror_bases.iter().any(|u| u == &base_url) {
                mirror_bases.push(base_url);
            }
            let transport = match &socks5_proxy {
                Some(proxy) => {
                    TorOnionHttpTransport::via_socks5h(proxy, manifest_url, Duration::from_secs(15))
                }
                None => TorOnionHttpTransport::direct_http(manifest_url, Duration::from_secs(15)),
            };
            resolver = resolver.add_http_mirror(transport);
        }

        for relay_url in &sub.nostr_relays {
            let transport = match &socks5_proxy {
                Some(proxy) => NostrEnvelopeTransport::with_socks5_proxy(
                    relay_url,
                    proxy,
                    Duration::from_secs(10),
                ),
                None => NostrEnvelopeTransport::new(relay_url, Duration::from_secs(10)),
            };
            resolver = resolver.add_nostr_relay(transport);
        }

        // Attach BEP 44 Mainline DHT lookup when no mirrors/relays exist (or when non-loopback
        // and no fast static mirror is configured).
        let use_dht = !self.loopback_mode && sub.mirror_urls.is_empty();
        if use_dht {
            let session = Arc::clone(&lock_unpoisoned(&self.session));
            let salt = if sub.dht_salt.trim().is_empty() {
                BEP44_DEFAULT_SALT.to_owned()
            } else {
                sub.dht_salt.clone()
            };
            resolver = resolver.with_dht(LibtorrentBep44Transport::new(
                session,
                salt,
                Duration::from_secs(6),
            ));
        }

        let min_seq = if sub.last_seen_sequence > 0 {
            Some(sub.last_seen_sequence)
        } else {
            None
        };

        let resolution =
            resolver.resolve_with_rotation(&sub.governance, sub.active_key_rotation(), min_seq)?;
        let Some(verified_manifest) = resolution.manifest else {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "curator '{}' resolved sequence {} over {} without a full signed root manifest",
                sub.alias, resolution.winning_sequence, resolution.winning_transport
            )));
        };

        let base_manifest_sha256 = verified_manifest.payload.base_manifest_sha256.clone();

        // Collect any additional HTTP/HTTPS mirror bases published inside the verified manifest
        for relay in &verified_manifest.payload.bootstrap_relays {
            let trimmed = relay.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let (_, base) = derive_manifest_and_mirror_base(trimmed);
                if !mirror_bases.iter().any(|u| u == &base) {
                    mirror_bases.push(base);
                }
            }
        }

        // Ensure base `index_manifest.json` (and any delta manifests) are cached & SHA-256 verified
        let effective_curator_id = resolution.curator_id.clone();
        let cache_dir = self.remote_shard_cache_dir(&effective_curator_id);
        if !mirror_bases.is_empty() {
            ensure_verified_index_manifest(
                &cache_dir,
                &cache_dir.join("index_manifest.json"),
                &base_manifest_sha256,
                &mirror_bases,
                "index_manifest.json",
                socks5_proxy.as_deref(),
            )?;

            for delta in &verified_manifest.payload.delta_segments {
                if !manifest::is_safe_manifest_id(&delta.shard_id)
                    || !tantivy_p2p_vfs::is_safe_shard_id(&delta.shard_id)
                {
                    warn!(
                        curator = %sub.alias,
                        delta_id = %delta.shard_id,
                        "skipping unsafe delta shard_id in curator manifest"
                    );
                    continue;
                }
                let rel_path = format!("deltas/{}/index_manifest.json", delta.shard_id);
                let dest = cache_dir
                    .join("deltas")
                    .join(&delta.shard_id)
                    .join("index_manifest.json");
                if let Err(err) = ensure_verified_index_manifest(
                    &cache_dir,
                    &dest,
                    &delta.manifest_sha256,
                    &mirror_bases,
                    &rel_path,
                    socks5_proxy.as_deref(),
                ) {
                    warn!(
                        curator = %sub.alias,
                        delta_id = %delta.shard_id,
                        %err,
                        "failed to sync optional delta shard manifest"
                    );
                }
            }
        }

        {
            let mut store = lock_unpoisoned(&self.subscriptions);
            store.apply_verified_manifest(&curator_id, verified_manifest)?;
            store.save_atomic(&self.subs_path)?;
        }
        {
            let mut cache = lock_unpoisoned(&self.shard_cache);
            cache.remove(&curator_id);
            if effective_curator_id != curator_id {
                cache.remove(&effective_curator_id);
            }
        }

        info!(
            curator = %sub.alias,
            sequence = resolution.winning_sequence,
            transport = %resolution.winning_transport,
            "synchronized verified curator manifest"
        );

        Ok(CuratorSyncStatus {
            alias: sub.alias,
            curator_id: effective_curator_id,
            synced: true,
            sequence: resolution.winning_sequence,
            winning_transport: Some(resolution.winning_transport),
            manifest_sha256: Some(base_manifest_sha256),
            error: None,
        })
    }

    pub(super) fn remote_shard_cache_dir(&self, curator_id: &str) -> PathBuf {
        let safe: String = curator_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let slug = if safe.trim_matches('_').is_empty() {
            "unknown"
        } else {
            safe.as_str()
        };
        self.data_dir.join("shard_cache").join(slug)
    }

    pub(super) fn opds_credentials_for(
        &self,
        catalog_id: Option<&str>,
        target_url: &str,
    ) -> (Option<String>, Option<String>) {
        let Some(cid) = catalog_id else {
            return (None, None);
        };
        let store = lock_unpoisoned(&self.opds_catalogs);
        match store.find(cid) {
            Some(c) if crate::opds::opds_auth_allowed_for_url(&c.url, target_url) => {
                (c.username.clone(), c.password.clone())
            }
            _ => (None, None),
        }
    }

    fn load_and_filter_swarm_tracker(
        &self,
        input: &str,
        filter: &SwarmTrackerFilter,
    ) -> Result<(usize, Vec<SwarmTrackerEntry>), ReaderCoreError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "Paste a swarm tracker URL, JSON/NDJSON/CSV export, or magnet list.".into(),
            ));
        }
        let proxy = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            self.resolve_http_proxy_policy()?
        } else {
            None
        };
        let all = load_swarm_tracker_entries(trimmed, proxy.as_deref(), Duration::from_secs(20))?;
        let total_parsed = all.len();
        let matched = filter_swarm_tracker_entries(&all, filter);
        Ok((total_parsed, matched))
    }

    /// Parses and filters a swarm tracker feed (URL, local file, or pasted JSON/NDJSON/CSV/magnets)
    /// and returns a lightweight preview for the desktop Sources tab.
    pub fn preview_swarm_tracker_input(
        &self,
        input: &str,
        filter: &SwarmTrackerFilter,
    ) -> Result<SwarmTrackerPreview, ReaderCoreError> {
        let (total_parsed, matched) = self.load_and_filter_swarm_tracker(input, filter)?;
        let endangered_count = matched
            .iter()
            .filter(|e| e.seeders.is_some_and(|s| s <= 3))
            .count();
        let total_bytes = matched.iter().fold(0u64, |acc, e| acc.saturating_add(e.size_bytes));
        let sample_entries = matched.iter().take(25).cloned().collect();
        Ok(SwarmTrackerPreview {
            total_parsed,
            matched_count: matched.len(),
            endangered_count,
            total_bytes,
            sample_entries,
        })
    }

    /// Compiles a filtered swarm tracker feed into a local Phase 3 Tantivy search shard and
    /// attaches it as a local curator subscription so every torrent is immediately searchable
    /// in Discover and 1-click downloadable via BitTorrent + Hot v2 auto-promotion.
    pub fn import_swarm_tracker_as_curator(
        &self,
        alias: String,
        input: &str,
        filter: &SwarmTrackerFilter,
    ) -> Result<SwarmTrackerImportReport, ReaderCoreError> {
        let clean_alias = alias.trim();
        let final_alias = if clean_alias.is_empty() {
            "Imported Swarm Tracker".to_owned()
        } else {
            clean_alias.to_owned()
        };

        let (_, matched) = self.load_and_filter_swarm_tracker(input, filter)?;
        if matched.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "Zero swarm entries matched your filters; broaden filters and try again.".into(),
            ));
        }

        let docs: Vec<CatalogDocument> = matched
            .iter()
            .filter_map(|entry| swarm_entry_to_catalog_doc(entry, &final_alias))
            .collect();
        if docs.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "No valid torrent infohashes were found in the filtered swarm feed.".into(),
            ));
        }

        let slug = sanitize_shard_slug(&final_alias);
        let shard_dir = self.data_dir.join("imported_trackers").join(&slug);
        if shard_dir.exists() {
            let _ = fs::remove_dir_all(&shard_dir);
        }
        fs::create_dir_all(&shard_dir)?;

        compile_tantivy_shard(
            &docs,
            &shard_dir,
            &ShardCompileOptions {
                shard_id: format!("tracker-{slug}"),
                build_torrent: false,
                ..Default::default()
            },
        )
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("failed compiling tracker shard: {e}")))?;

        let governance = {
            let store = lock_unpoisoned(&self.subscriptions);
            store
                .subscriptions
                .iter()
                .find(|s| {
                    s.local_shard_dir.as_ref() == Some(&shard_dir)
                        && s.mirror_urls.is_empty()
                        && s.nostr_relays.is_empty()
                })
                .map(|s| s.governance.clone())
        };
        let governance = match governance {
            Some(gov) => gov,
            None => GovernancePolicy::single_key(&CuratorKeypair::generate()?.public_key_bytes()),
        };
        let subscriptions = self.upsert_curator(
            final_alias.clone(),
            governance,
            65,
            Some(shard_dir.clone()),
            vec![],
            vec![],
            None,
        )?;
        lock_unpoisoned(&self.shard_cache).clear();

        info!(
            alias = %final_alias,
            entries = docs.len(),
            shard_dir = %shard_dir.display(),
            "imported swarm tracker feed as searchable local shard"
        );

        Ok(SwarmTrackerImportReport {
            alias: final_alias,
            entries_imported: docs.len(),
            shard_dir,
            subscriptions,
        })
    }

    /// Converts a filtered swarm tracker feed into a `library-pin --catalog` [`PinCatalogFile`].
    pub fn export_swarm_tracker_pin_catalog(
        &self,
        input: &str,
        filter: &SwarmTrackerFilter,
    ) -> Result<PinCatalogFile, ReaderCoreError> {
        let (_, matched) = self.load_and_filter_swarm_tracker(input, filter)?;
        if matched.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "Zero swarm entries matched your filters; nothing to export.".into(),
            ));
        }
        Ok(pin_catalog_from_swarm_tracker_entries(&matched))
    }

    // =========================================================================
    // Turnkey Curator Publishing ("Publish a Shard in 5 Minutes")
    // =========================================================================

    /// Returns all saved local curator publisher identities/profiles, newest first.
    pub fn list_published_shards(&self) -> Vec<PublishedShardProfile> {
        load_publisher_profiles(&self.data_dir)
    }

    /// Dry-run ingests every configured source (Raivo Library, Calibre/book folders,
    /// CSV/TSV/JSON/NDJSON/Parquet/magnets, `.torrent` directories) and returns format,
    /// language, deduplication, and sample previews without signing or writing any output.
    pub fn preview_publish_shard(
        &self,
        req: &PublishShardRequest,
    ) -> Result<PublishPreview, ReaderCoreError> {
        let local_library = if req.include_local_library {
            self.list_local_library()
        } else {
            Vec::new()
        };
        let collection = ingest_publish_sources(req, &local_library)?;
        Ok(build_publish_preview(&collection))
    }

    /// Compiles, signs, self-verifies, and assembles a complete zero-CDN static curator shard
    /// site (`index.html`, `.nojekyll`, `catalog/*`, `curator-pack.json`, `raivo://subscribe?...`).
    ///
    /// - Reuses the persisted Ed25519 keypair and increments `sequence` monotonically whenever an
    ///   existing curator `slug` is re-published.
    /// - Optionally promotes local folder/Calibre books into live Hot BitTorrent v2 seeds
    ///   (`seed_local_books`) and embeds their live infohashes into the compiled search index.
    /// - Optionally subscribes this app locally (`subscribe_locally`) so Discover immediately
    ///   indexes the newly published shard, and optionally broadcasts to Nostr (`announce_nostr`).
    pub fn publish_curator_shard(
        &self,
        req: PublishShardRequest,
    ) -> Result<PublishShardResult, ReaderCoreError> {
        let clean_name = req.name.trim().to_owned();
        if clean_name.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "Curator / shard name cannot be empty.".into(),
            ));
        }

        let slug = req
            .slug
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sanitize_curator_slug)
            .unwrap_or_else(|| sanitize_curator_slug(&clean_name));

        let existing_profile = load_publisher_profiles(&self.data_dir)
            .into_iter()
            .find(|p| p.slug == slug);

        let key_path = req
            .key_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| existing_profile.as_ref().map(|p| p.key_path.clone()))
            .unwrap_or_else(|| {
                self.data_dir
                    .join("publisher")
                    .join("identities")
                    .join(format!("{slug}.key.json"))
            });

        let site_dir = req
            .output_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| existing_profile.as_ref().map(|p| p.output_dir.clone()))
            .unwrap_or_else(|| self.data_dir.join("published_shards").join(&slug));

        let keypair = load_or_create_keypair(&key_path, &clean_name)?;

        let local_library = if req.include_local_library {
            self.list_local_library()
        } else {
            Vec::new()
        };
        let mut ingested = ingest_publish_sources(&req, &local_library)?;
        if ingested.books.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "No books were found in the selected sources. Add a folder, catalog file, torrents folder, pasted list, or enable your local Raivo Library."
                    .into(),
            ));
        }

        let socks5_proxy = self.resolve_http_proxy_policy()?;
        let normalized_mirror = req
            .mirror_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_owned());

        let rpk_staging_dir = site_dir.join(".rpk_staging");
        let rpk_bundle = if req.distill_rpk {
            let bundle = distill_ingested_books_to_rpk(
                &mut ingested,
                &req,
                &slug,
                normalized_mirror.as_deref(),
                &rpk_staging_dir,
            )?;
            if let Some(ref b) = bundle {
                ingested.warnings.extend(b.warnings.clone());
            }
            bundle
        } else {
            None
        };

        let mut local_books_seeded = 0usize;
        if req.seed_local_books {
            for item in &mut ingested.books {
                let Some(ref local_path) = item.local_file_path else {
                    continue;
                };
                if !local_path.is_file() {
                    continue;
                }
                if item.doc.v2_infohash.is_some() {
                    continue;
                }
                match self.import_local_book(
                    local_path,
                    Some(item.doc.title.clone()),
                    item.doc.author.clone(),
                    item.doc.language.clone(),
                    item.doc.year,
                ) {
                    Ok(entry) => {
                        attach_seeded_book_infohash(&mut item.doc, &entry);
                        local_books_seeded += 1;
                    }
                    Err(err) => {
                        ingested.warnings.push(format!(
                            "Could not promote '{}' to Hot v2 seeder: {err}",
                            local_path.display()
                        ));
                    }
                }
            }
        }

        let sequence = resolve_next_sequence(
            req.sequence_override,
            existing_profile.as_ref().map(|p| p.last_sequence).unwrap_or(0),
            &site_dir,
            normalized_mirror.as_deref(),
            socks5_proxy.as_deref(),
        );

        let mut nostr_relays: Vec<String> = req
            .nostr_relays
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if req.announce_nostr && nostr_relays.is_empty() {
            nostr_relays = lock_unpoisoned(&self.nostr_relays)
                .relays
                .iter()
                .filter(|r| r.enabled && r.directory_enabled)
                .map(|r| r.url.clone())
                .collect();
        }

        let trust_priority = req
            .trust_priority
            .unwrap_or_else(default_publish_trust_priority)
            .clamp(1, 100);

        let docs: Vec<CatalogDocument> = ingested.books.iter().map(|b| b.doc.clone()).collect();
        let assembled_res = compile_sign_and_assemble_site_with_rpk(
            &docs,
            &keypair,
            &clean_name,
            req.description.as_deref(),
            req.maintainer.as_deref(),
            &slug,
            sequence,
            trust_priority,
            normalized_mirror.as_deref(),
            &nostr_relays,
            &req.recommend_invites,
            req.build_torrent,
            req.build_offline_sqlite,
            &site_dir,
            rpk_bundle.as_ref(),
        );
        if rpk_staging_dir.exists() {
            let _ = fs::remove_dir_all(&rpk_staging_dir);
        }
        let assembled = assembled_res?;

        let profile = PublishedShardProfile {
            slug: slug.clone(),
            name: clean_name.clone(),
            description: req
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            maintainer: req
                .maintainer
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            pkarr_uri: assembled.pkarr_uri.clone(),
            key_path: key_path.clone(),
            last_sequence: sequence,
            mirror_url: normalized_mirror.clone(),
            output_dir: assembled.site_dir.clone(),
            last_invite_uri: assembled.invite_uri.clone(),
            last_published_at: assembled.published_at,
            last_doc_count: docs.len(),
            last_chunk_count: assembled.chunk_count,
            last_index_bytes: assembled.total_index_bytes,
        };
        save_publisher_profile(&self.data_dir, &profile)?;

        let mut subscribed_locally = false;
        if req.subscribe_locally {
            let mirror_urls = normalized_mirror.clone().into_iter().collect::<Vec<_>>();
            self.upsert_curator(
                clean_name.clone(),
                assembled.policy.clone(),
                trust_priority,
                Some(assembled.catalog_dir.clone()),
                nostr_relays.clone(),
                mirror_urls,
                Some(assembled.signed_manifest.clone()),
            )?;
            lock_unpoisoned(&self.shard_cache).clear();
            subscribed_locally = true;
        }

        let mut nostr_publish = None;
        if req.announce_nostr {
            let publish_outcome = if subscribed_locally {
                self.publish_curator_to_nostr(&clean_name, profile.description.clone())
            } else {
                let invite = CuratorInvite {
                    alias: clean_name.clone(),
                    governance: assembled.policy.clone(),
                    description: profile.description.clone(),
                    trust_priority,
                    dht_salt: BEP44_DEFAULT_SALT.to_owned(),
                    nostr_relays: nostr_relays.clone(),
                    mirror_urls: normalized_mirror.clone().into_iter().collect(),
                    local_shard_dir: None,
                };
                NostrIdentityStore::load_or_generate(&self.nostr_identity_path)
                    .and_then(|id| id.secret_key_bytes())
                    .and_then(|sk| {
                        let relays = lock_unpoisoned(&self.nostr_relays).relays.clone();
                        publish_curator_to_nostr_directory(
                            &sk,
                            &invite,
                            &relays,
                            socks5_proxy.as_deref(),
                            Duration::from_secs(8),
                        )
                    })
            };
            match publish_outcome {
                Ok(report) => nostr_publish = Some(report),
                Err(err) => {
                    ingested
                        .warnings
                        .push(format!("Nostr announcement skipped/failed: {err}"));
                }
            }
        }

        info!(
            slug = %slug,
            curator = %clean_name,
            sequence = sequence,
            docs = docs.len(),
            seeded = local_books_seeded,
            site_dir = %assembled.site_dir.display(),
            "published signed curator shard"
        );

        Ok(PublishShardResult {
            profile,
            sequence,
            pkarr_uri: assembled.pkarr_uri,
            invite_uri: assembled.invite_uri,
            base_manifest_sha256: assembled.base_manifest_sha256,
            shard_bt2_uri: assembled.shard_bt2_uri,
            total_documents: docs.len(),
            duplicates_merged: ingested.duplicates_merged,
            chunk_count: assembled.chunk_count,
            total_index_bytes: assembled.total_index_bytes,
            site_dir: assembled.site_dir,
            catalog_dir: assembled.catalog_dir,
            index_html_path: assembled.index_html_path,
            root_manifest_path: assembled.root_manifest_path,
            pack_path: assembled.pack_path,
            shard_torrent_path: assembled.shard_torrent_path,
            offline_sqlite_path: assembled.offline_sqlite_path,
            library_pin_command: assembled.library_pin_command,
            local_books_seeded,
            subscribed_locally,
            nostr_publish,
            rpk_summary: assembled.rpk_summary,
            warnings: ingested.warnings,
        })
    }
}

fn sanitize_shard_slug(alias: &str) -> String {
    let mut out = String::new();
    for ch in alias.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "swarm-feed".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn infer_format_from_swarm_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".fb2.zip") {
        return "fb2".to_owned();
    }
    if lower.ends_with(".rbook") {
        return "rbk".to_owned();
    }
    for ext in [
        "rbk", "rpk", "epub", "pdf", "fb2", "djvu", "mobi", "azw3", "cbz", "cbr", "txt", "zip",
        "tar",
    ] {
        if lower.ends_with(&format!(".{ext}")) {
            return ext.to_owned();
        }
    }
    "torrent".to_owned()
}

fn swarm_entry_to_catalog_doc(
    entry: &SwarmTrackerEntry,
    source_alias: &str,
) -> Option<CatalogDocument> {
    let primary_ih = entry.primary_infohash()?;
    let format = infer_format_from_swarm_name(&entry.name);
    let retrieval_json = if !entry.trackers.is_empty() || entry.seeders.is_some() {
        Some(
            serde_json::json!({
                "kind": "swarm_tracker_hint",
                "trackers": entry.trackers,
                "seeders": entry.seeders,
                "leechers": entry.leechers,
                "group": entry.group,
            })
            .to_string(),
        )
    } else {
        None
    };

    let demand_score = match entry.seeders {
        Some(s) => (100.0 / (1.0 + s as f64)).max(1.0),
        None => 20.0,
    };

    Some(CatalogDocument {
        work_cluster_id: format!("swarm:{primary_ih}"),
        title: entry.name.clone(),
        author: entry.group.clone().or_else(|| Some(source_alias.to_owned())),
        isbn13: None,
        doi: None,
        language: None,
        format,
        year: None,
        is_stem: false,
        filesize: entry.size_bytes,
        demand_score,
        file_sha256: None,
        file_md5: None,
        bt2_merkle_root: None,
        v1_infohash: entry.infohash_v1.clone(),
        v2_infohash: entry.infohash_v2.clone(),
        collection_name: entry.group.clone().or_else(|| Some(source_alias.to_owned())),
        oa_pdf_url: entry.web_seeds.first().cloned(),
        retrieval_json,
    })
}

pub(super) fn derive_manifest_and_mirror_base(raw_url: &str) -> (String, String) {
    let trimmed = raw_url.trim().trim_end_matches('/');
    if trimmed.to_ascii_lowercase().ends_with(".json") {
        let base = trimmed
            .rsplit_once('/')
            .map(|(prefix, _)| prefix.to_owned())
            .unwrap_or_else(|| trimmed.to_owned());
        (trimmed.to_owned(), base)
    } else {
        (format!("{trimmed}/root_manifest.json"), trimmed.to_owned())
    }
}

fn validate_rel_manifest_path(rel_path: &str) -> Result<(), ReaderCoreError> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.contains('\\')
        || rel_path.contains('\0')
        || rel_path.contains("..")
    {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "unsafe manifest relative path '{rel_path}'"
        )));
    }
    Ok(())
}

fn validate_dest_under_cache_root(
    cache_root: &Path,
    dest_path: &Path,
) -> Result<(), ReaderCoreError> {
    let rel = dest_path.strip_prefix(cache_root).map_err(|_| {
        ReaderCoreError::InvalidRequest(format!(
            "manifest destination '{}' is outside cache root '{}'",
            dest_path.display(),
            cache_root.display()
        ))
    })?;
    let mut saw_normal = false;
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(_) => saw_normal = true,
            _ => {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "manifest destination '{}' contains disallowed path component",
                    dest_path.display()
                )));
            }
        }
    }
    if !saw_normal {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "manifest destination '{}' cannot equal cache root",
            dest_path.display()
        )));
    }
    Ok(())
}

pub(super) fn ensure_verified_index_manifest(
    cache_root: &Path,
    dest_path: &Path,
    expected_sha256: &str,
    mirror_bases: &[String],
    rel_path: &str,
    socks5_proxy: Option<&str>,
) -> Result<(), ReaderCoreError> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if !tantivy_p2p_vfs::is_valid_sha256_hex(&expected) {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "invalid expected SHA-256 for index manifest '{rel_path}'"
        )));
    }
    validate_rel_manifest_path(rel_path)?;
    validate_dest_under_cache_root(cache_root, dest_path)?;

    fs::create_dir_all(cache_root)?;
    let canon_root = fs::canonicalize(cache_root)?;

    // Reject symlinked ancestors or destination before any read/create/write.
    let rel = dest_path.strip_prefix(cache_root).map_err(|_| {
        ReaderCoreError::InvalidRequest("manifest destination escaped cache root".into())
    })?;
    let mut walk = cache_root.to_path_buf();
    for comp in rel.components() {
        walk.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&walk) {
            if meta.file_type().is_symlink() {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "refusing symlink in manifest cache path '{}'",
                    walk.display()
                )));
            }
        }
    }

    if let Ok(meta) = fs::symlink_metadata(dest_path) {
        if meta.is_file() {
            let canon_dest = fs::canonicalize(dest_path)?;
            if !canon_dest.starts_with(&canon_root) || canon_dest == canon_root {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "manifest destination '{}' escaped canonical cache root",
                    dest_path.display()
                )));
            }
            if let Ok(existing) = fs::read(&canon_dest) {
                let actual = hex::encode(Sha256::digest(&existing));
                if actual == expected {
                    return Ok(());
                }
            }
        }
    }

    let mut last_err = None;
    for base in mirror_bases {
        let url = format!("{}/{}", base.trim_end_matches('/'), rel_path.trim_start_matches('/'));
        match fetch_url_bytes(
            &url,
            socks5_proxy,
            Duration::from_secs(20),
            MAX_INDEX_MANIFEST_BYTES,
            Some("application/json"),
        ) {
            Ok(bytes) => {
                let actual = hex::encode(Sha256::digest(&bytes));
                if actual != expected {
                    warn!(
                        url = %url,
                        expected = %expected,
                        actual = %actual,
                        "mirror served index_manifest.json with mismatched SHA-256; rejecting"
                    );
                    last_err = Some(ReaderCoreError::InvalidRequest(format!(
                        "index_manifest.json SHA-256 mismatch from '{url}': expected {expected}, got {actual}"
                    )));
                    continue;
                }
                let parent = dest_path.parent().ok_or_else(|| {
                    ReaderCoreError::InvalidRequest(format!(
                        "manifest destination '{}' has no parent directory",
                        dest_path.display()
                    ))
                })?;
                fs::create_dir_all(parent)?;
                let canon_parent = fs::canonicalize(parent)?;
                if !canon_parent.starts_with(&canon_root) {
                    return Err(ReaderCoreError::InvalidRequest(format!(
                        "manifest parent directory '{}' escaped canonical cache root",
                        parent.display()
                    )));
                }
                if fs::symlink_metadata(dest_path).is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err(ReaderCoreError::InvalidRequest(format!(
                        "refusing to overwrite symlink '{}'",
                        dest_path.display()
                    )));
                }
                let tmp = canon_parent.join(format!(".index_manifest.{}.tmp", std::process::id()));
                fs::write(&tmp, &bytes)?;
                fs::rename(&tmp, dest_path)?;
                return Ok(());
            }
            Err(err) => {
                warn!(url = %url, %err, "failed downloading remote index_manifest.json");
                last_err = Some(err.into());
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        ReaderCoreError::InvalidRequest(format!(
            "could not download verified '{rel_path}' from any mirror"
        ))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn ensure_verified_index_manifest_rejects_traversal_symlinks_and_bad_hash() {
        let tmp = tempdir().unwrap();
        let cache_root = tmp.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let valid_sha = "a".repeat(64);

        let escape_dest = cache_root.join("deltas/../../escape/index_manifest.json");
        assert!(ensure_verified_index_manifest(
            &cache_root,
            &escape_dest,
            &valid_sha,
            &[],
            "deltas/ok/index_manifest.json",
            None,
        )
        .is_err());

        assert!(ensure_verified_index_manifest(
            &cache_root,
            &cache_root.join("index_manifest.json"),
            "not-a-hex-sha",
            &[],
            "index_manifest.json",
            None,
        )
        .is_err());

        assert!(ensure_verified_index_manifest(
            &cache_root,
            &cache_root.join("deltas/ok/index_manifest.json"),
            &valid_sha,
            &[],
            "deltas/../escape/index_manifest.json",
            None,
        )
        .is_err());

        #[cfg(unix)]
        {
            let deltas_dir = cache_root.join("deltas");
            fs::create_dir_all(&deltas_dir).unwrap();
            let sym_dir = deltas_dir.join("sym");
            std::os::unix::fs::symlink(&outside, &sym_dir).unwrap();
            let err = ensure_verified_index_manifest(
                &cache_root,
                &sym_dir.join("index_manifest.json"),
                &valid_sha,
                &[],
                "deltas/sym/index_manifest.json",
                None,
            );
            assert!(err.is_err(), "symlinked parent must be rejected");
        }
    }
}

