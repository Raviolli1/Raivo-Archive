use std::time::Duration;

use manifest::{CuratorInvite, NostrRelayClient};

use super::*;

impl ReaderEngine {
    // =========================================================================
    // Portable Reading State Backup & Encrypted Nostr NIP-78 Cross-Device Sync
    // =========================================================================

    /// Builds a portable, secret-free snapshot of reading progress, highlights/notes,
    /// library metadata (including pending metadata), shelves, curators, password-free
    /// OPDS catalogs, and Nostr relays.
    pub fn build_reading_state_backup(&self, device_label: Option<String>) -> ReadingStateBackup {
        let (reading_progress, book_metadata, custom_shelves) = {
            let cache = lock_unpoisoned(&self.cache);
            let progress = cache.list_progress();
            let (meta, shelves) = cache.export_metadata_map();
            (progress, meta, shelves)
        };
        let annotations = lock_unpoisoned(&self.annotations).all_annotations();
        let curators: Vec<CuratorInvite> = lock_unpoisoned(&self.subscriptions)
            .subscriptions
            .iter()
            .map(|sub| CuratorInvite {
                alias: sub.alias.clone(),
                governance: sub.governance.clone(),
                description: None,
                trust_priority: sub.trust_priority,
                dht_salt: sub.dht_salt.clone(),
                nostr_relays: sub.nostr_relays.clone(),
                mirror_urls: sub.mirror_urls.clone(),
                local_shard_dir: None,
            })
            .collect();
        let opds_catalogs: Vec<OpdsSyncEntry> = lock_unpoisoned(&self.opds_catalogs)
            .catalogs
            .iter()
            .map(|c| OpdsSyncEntry {
                id: c.id.clone(),
                alias: c.alias.clone(),
                url: c.url.clone(),
                search_template: c.search_template.clone(),
                feed_format: c.feed_format.clone(),
                enabled: c.enabled,
                trust_priority: c.trust_priority,
            })
            .collect();
        let nostr_relays = lock_unpoisoned(&self.nostr_relays).relays.clone();

        ReadingStateBackup {
            schema_version: SYNC_BACKUP_SCHEMA_VERSION,
            exported_at: now_unix_secs(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            device_label: device_label
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            reading_progress,
            annotations,
            book_metadata,
            custom_shelves,
            curators,
            opds_catalogs,
            nostr_relays,
        }
    }

    /// Exports reading state as plain pretty JSON or an authenticated encrypted envelope
    /// when `passphrase` is non-empty, optionally writing to `output_path`.
    pub fn export_reading_state_backup(
        &self,
        output_path: Option<&Path>,
        passphrase: Option<&str>,
        device_label: Option<String>,
    ) -> Result<BackupExportResult, ReaderCoreError> {
        let backup = self.build_reading_state_backup(device_label);
        let pw = passphrase.map(str::trim).filter(|s| !s.is_empty());
        let (content, encrypted) = if let Some(secret) = pw {
            let env = encrypt_backup_envelope(&backup, secret, DEFAULT_PBKDF2_ITERATIONS)?;
            (serde_json::to_string_pretty(&env)?, true)
        } else {
            (serde_json::to_string_pretty(&backup)?, false)
        };

        if let Some(dest) = output_path {
            if let Some(parent) = dest.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let tmp = dest.with_extension("json.tmp");
            fs::write(&tmp, content.as_bytes())?;
            fs::rename(&tmp, dest)?;
        }

        let annotation_count: usize = backup.annotations.values().map(Vec::len).sum();
        Ok(BackupExportResult {
            encrypted,
            output_path: output_path.map(Path::to_path_buf),
            byte_len: content.len() as u64,
            progress_count: backup.reading_progress.len(),
            annotation_count,
            metadata_count: backup.book_metadata.len(),
            shelf_count: backup.custom_shelves.len(),
            curator_count: backup.curators.len(),
            content,
        })
    }

    fn merge_reading_state_backup(
        &self,
        backup: ReadingStateBackup,
        was_encrypted: bool,
    ) -> Result<BackupImportReport, ReaderCoreError> {
        let (progress_merged, metadata_merged, shelves_total) = {
            let mut cache = lock_unpoisoned(&self.cache);
            let (pm, mm) = cache.merge_metadata_and_progress(
                &backup.reading_progress,
                &backup.book_metadata,
                &backup.custom_shelves,
            )?;
            (pm, mm, cache.list_shelves().len())
        };
        let annotations_merged =
            lock_unpoisoned(&self.annotations).merge_from(&backup.annotations)?;

        let mut curators_added = 0usize;
        if !backup.curators.is_empty() {
            let existing_ids: HashSet<String> = lock_unpoisoned(&self.subscriptions)
                .subscriptions
                .iter()
                .filter_map(|s| s.curator_id().ok())
                .collect();
            for mut invite in backup.curators {
                invite.local_shard_dir = None;
                let Ok(cid) = invite.canonical_id() else {
                    continue;
                };
                if existing_ids.contains(&cid) {
                    continue;
                }
                if self.subscribe_invite(invite).is_ok() {
                    curators_added += 1;
                }
            }
        }

        let mut opds_added = 0usize;
        if !backup.opds_catalogs.is_empty() {
            let mut store = lock_unpoisoned(&self.opds_catalogs);
            let mut changed = false;
            for entry in backup.opds_catalogs {
                let exists = store.catalogs.iter().any(|c| {
                    c.id == entry.id || c.url.trim().eq_ignore_ascii_case(entry.url.trim())
                });
                if exists {
                    continue;
                }
                let mut sub = make_opds_subscription(
                    Some(entry.id),
                    entry.alias,
                    entry.url,
                    entry.search_template,
                    entry.feed_format,
                    None,
                    None,
                );
                sub.trust_priority = entry.trust_priority;
                sub.enabled = entry.enabled;
                store.upsert(sub);
                opds_added += 1;
                changed = true;
            }
            if changed {
                let _ = store.save_atomic(&self.opds_path);
            }
        }

        let mut relays_added = 0usize;
        if !backup.nostr_relays.is_empty() {
            let mut store = lock_unpoisoned(&self.nostr_relays);
            let mut changed = false;
            for relay in backup.nostr_relays {
                let exists = store
                    .relays
                    .iter()
                    .any(|r| r.url.trim().eq_ignore_ascii_case(relay.url.trim()));
                if exists {
                    continue;
                }
                store.upsert(relay);
                relays_added += 1;
                changed = true;
            }
            if changed {
                let _ = store.save_atomic(&self.nostr_relays_path);
            }
        }

        self.refresh_wifi_sync_catalog();

        Ok(BackupImportReport {
            was_encrypted,
            progress_merged,
            annotations_merged,
            metadata_merged,
            shelves_total,
            curators_added,
            opds_added,
            relays_added,
        })
    }

    pub fn import_reading_state_backup_bytes(
        &self,
        bytes: &[u8],
        passphrase: Option<&str>,
    ) -> Result<BackupImportReport, ReaderCoreError> {
        let (backup, was_encrypted) = parse_backup_bytes(bytes, passphrase)?;
        self.merge_reading_state_backup(backup, was_encrypted)
    }

    pub fn import_reading_state_backup_file(
        &self,
        path: &Path,
        passphrase: Option<&str>,
    ) -> Result<BackupImportReport, ReaderCoreError> {
        let bytes = fs::read(path)?;
        self.import_reading_state_backup_bytes(&bytes, passphrase)
    }

    /// Publishes an encrypted NIP-78 (`kind: 30078`) reading-state snapshot to enabled Nostr relays.
    pub fn push_reading_state_to_nostr(
        &self,
        passphrase: Option<&str>,
        device_label: Option<String>,
    ) -> Result<NostrSyncPushReport, ReaderCoreError> {
        let proxy = self.resolve_http_proxy_policy()?;
        let relays: Vec<NostrRelaySubscription> = lock_unpoisoned(&self.nostr_relays)
            .relays
            .iter()
            .filter(|r| r.enabled)
            .cloned()
            .collect();
        if relays.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "enable at least one Nostr relay before pushing reading state".into(),
            ));
        }

        let id_store = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        let sk = id_store.secret_key_bytes()?;
        let backup = self.build_reading_state_backup(device_label);
        let (event, byte_len) = build_nostr_sync_event(
            &sk,
            &backup,
            passphrase,
            DEFAULT_PBKDF2_ITERATIONS,
            now_unix_secs(),
        )?;

        let mut accepted_relays = Vec::new();
        let mut rejected_relays = Vec::new();
        for relay in &relays {
            let client = if let Some(ref p) = proxy {
                NostrRelayClient::with_socks5_proxy(&relay.url, p, Duration::from_secs(12))
            } else {
                NostrRelayClient::new(&relay.url, Duration::from_secs(12))
            };
            match client.publish_event(&event) {
                Ok(_) => accepted_relays.push(relay.url.clone()),
                Err(err) => rejected_relays.push(format!("{}: {err}", relay.url)),
            }
        }

        Ok(NostrSyncPushReport {
            event_id: event.id,
            publisher_pubkey: id_store.pubkey_hex,
            byte_len,
            accepted_relays,
            rejected_relays,
        })
    }

    /// Queries enabled Nostr relays for the newest NIP-78 reading-state event under the local
    /// identity, verifies and decrypts it, and merges it into local state.
    pub fn pull_reading_state_from_nostr(
        &self,
        passphrase: Option<&str>,
    ) -> Result<NostrSyncPullReport, ReaderCoreError> {
        let proxy = self.resolve_http_proxy_policy()?;
        let relays: Vec<NostrRelaySubscription> = lock_unpoisoned(&self.nostr_relays)
            .relays
            .iter()
            .filter(|r| r.enabled)
            .cloned()
            .collect();
        if relays.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "enable at least one Nostr relay before pulling reading state".into(),
            ));
        }

        let id_store = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        let sk = id_store.secret_key_bytes()?;
        let filter = serde_json::json!({
            "kinds": [NOSTR_SYNC_KIND],
            "authors": [id_store.pubkey_hex],
            "#d": [NOSTR_SYNC_D_TAG],
            "limit": 5,
        });

        let mut relays_failed = Vec::new();
        let mut newest: Option<manifest::NostrEvent> = None;
        for relay in &relays {
            let client = if let Some(ref p) = proxy {
                NostrRelayClient::with_socks5_proxy(&relay.url, p, Duration::from_secs(12))
            } else {
                NostrRelayClient::new(&relay.url, Duration::from_secs(12))
            };
            match client.query_events(std::slice::from_ref(&filter), 20) {
                Ok(events) => {
                    for ev in events {
                        if ev.kind != NOSTR_SYNC_KIND {
                            continue;
                        }
                        if !ev.pubkey.eq_ignore_ascii_case(&id_store.pubkey_hex) {
                            continue;
                        }
                        if ev.first_tag_value("d") != Some(NOSTR_SYNC_D_TAG) {
                            continue;
                        }
                        if manifest::verify_nostr_event(&ev).is_err() {
                            continue;
                        }
                        let replace = newest.as_ref().is_none_or(|cur| {
                            ev.created_at > cur.created_at
                                || (ev.created_at == cur.created_at && ev.id < cur.id)
                        });
                        if replace {
                            newest = Some(ev);
                        }
                    }
                }
                Err(err) => relays_failed.push(format!("{}: {err}", relay.url)),
            }
        }

        let Some(event) = newest else {
            return Ok(NostrSyncPullReport {
                relays_queried: relays.len(),
                relays_failed,
                event_id: None,
                event_created_at: None,
                import_report: None,
            });
        };

        let backup = decode_nostr_sync_event(&event, &sk, passphrase)?;
        let report = self.merge_reading_state_backup(backup, true)?;
        Ok(NostrSyncPullReport {
            relays_queried: relays.len(),
            relays_failed,
            event_id: Some(event.id),
            event_created_at: Some(event.created_at),
            import_report: Some(report),
        })
    }

    /// Exports the local Nostr sync secret key bundle for linking another device.
    pub fn export_nostr_sync_secret(&self) -> Result<NostrSyncKeyBundle, ReaderCoreError> {
        let store = NostrIdentityStore::load_or_generate(&self.nostr_identity_path)?;
        Ok(NostrSyncKeyBundle {
            pubkey_hex: store.pubkey_hex,
            secret_key_hex: store.secret_key_hex,
        })
    }

    /// Imports an existing 64-hex Nostr secret key so multiple devices share one sync identity.
    pub fn import_nostr_sync_secret(
        &self,
        secret_key_hex: &str,
    ) -> Result<NostrIdentityView, ReaderCoreError> {
        let cleaned = secret_key_hex.trim().to_ascii_lowercase();
        let bytes = hex::decode(&cleaned).map_err(|e| {
            ReaderCoreError::InvalidRequest(format!("invalid hex Nostr secret key: {e}"))
        })?;
        let arr: [u8; 32] = bytes.try_into().map_err(|_| {
            ReaderCoreError::InvalidRequest(
                "Nostr sync secret key must be 32 bytes (64 hex characters)".into(),
            )
        })?;
        let pubkey_hex = manifest::nostr_pubkey_hex(&arr)?;
        let store = NostrIdentityStore {
            schema_version: 1,
            secret_key_hex: cleaned,
            pubkey_hex,
        };
        store.save_atomic(&self.nostr_identity_path)?;
        Ok(store.view())
    }
}
