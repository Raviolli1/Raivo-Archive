//! Zero-file hoster onboarding: automatic multi-transport curator manifest resolution
//! for `library-pin --curator <pk:... | raivo://... | pack.json | policy.json>`.
//!
//! Resolves cryptographically verified root manifests via Mainline DHT (`BEP 44`),
//! Nostr relays (`kind: 30078`), and Tor `.onion` / HTTPS mirrors while strictly obeying
//! the daemon's fail-closed [`PrivacyTransport`] policy and persisted anti-rollback watermarks.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use libtorrent_bridge::LibtorrentSession;
use manifest::{
    fetch_curator_pack_from_url, normalize_bt2_hash, parse_ed25519_pubkey, parse_raivo_uri,
    CuratorPack, GovernancePolicy, LibtorrentBep44Transport, LocalFileMirrorTransport,
    MultiTransportResolver, NostrEnvelopeTransport, RaivoLink, TorOnionHttpTransport,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::balancer::{ShardTier, SwarmCandidate};
use crate::daemon::candidates_from_signed_manifest;
use crate::error::PinDaemonError;
use crate::privacy::PrivacyTransport;

/// Single curator target tracked automatically by [`CuratorCatalogResolver`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratorSeedSpec {
    pub alias: String,
    pub governance: GovernancePolicy,
    pub dht_salt: String,
    pub nostr_relays: Vec<String>,
    pub mirror_urls: Vec<String>,
}

impl CuratorSeedSpec {
    pub fn canonical_id(&self) -> Result<String, PinDaemonError> {
        Ok(self.governance.canonical_id()?)
    }
}

/// Outcome for one curator during a live multi-transport resolution pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedCuratorStatus {
    pub alias: String,
    pub curator_id: String,
    pub winning_transport: String,
    pub sequence: u64,
    pub candidate_count: usize,
}

/// Aggregated candidates and per-curator status from [`CuratorCatalogResolver::resolve_candidates`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuratorResolutionSummary {
    pub resolved: Vec<ResolvedCuratorStatus>,
    pub failures: Vec<String>,
    pub candidates: Vec<SwarmCandidate>,
}

/// Parses one curator specification passed to `library-pin --curator` / `LIBRARY_PIN_CURATOR`:
/// - `raivo://subscribe?...` (single key or M-of-N quorum, with embedded relays/mirrors/salt)
/// - `raivo://pack?data=...` or `raivo://pack?url=...` (Curator Pack)
/// - `http://...` or `https://...` (remote Curator Pack JSON URL, obeying `pack_socks5_proxy`)
/// - Local path to a `CuratorPack` JSON or `GovernancePolicy` JSON file
/// - Raw Ed25519 public key (`pk:...`, `ed25519:...`, or 64-char hex)
pub fn parse_curator_specs(
    raw: &str,
    default_dht_salt: &str,
    extra_relays: &[String],
    extra_mirrors: &[String],
    pack_socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<Vec<CuratorSeedSpec>, PinDaemonError> {
    parse_curator_specs_with_policy(
        raw,
        default_dht_salt,
        extra_relays,
        extra_mirrors,
        &PrivacyTransport::Clearnet {
            listen_interfaces: "0.0.0.0:0".into(),
            enable_dht: true,
            dht_loopback_mode: false,
        },
        pack_socks5_proxy,
        timeout,
    )
}

/// Parses one curator specification while strictly enforcing `transport` privacy isolation:
/// remote `http://` / `https://` and `raivo://pack?url=...` fetches fail closed under `I2pSam`
/// when no non-empty `manifest_proxy` is configured, and route via SOCKS5h in `Socks5` mode.
pub fn parse_curator_specs_with_policy(
    raw: &str,
    default_dht_salt: &str,
    extra_relays: &[String],
    extra_mirrors: &[String],
    transport: &PrivacyTransport,
    manifest_proxy: Option<&str>,
    timeout: Duration,
) -> Result<Vec<CuratorSeedSpec>, PinDaemonError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PinDaemonError::InvalidCatalog(
            "empty --curator specification".into(),
        ));
    }

    let clean_proxy = manifest_proxy
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let (allow_direct_http, effective_proxy): (bool, Option<String>) = match transport {
        PrivacyTransport::Clearnet { .. } | PrivacyTransport::WireGuardInterface { .. } => {
            (true, clean_proxy)
        }
        PrivacyTransport::Socks5 { host, port, .. } => (false, Some(format!("{host}:{port}"))),
        PrivacyTransport::I2pSam { .. } => (false, clean_proxy),
    };

    let fetch_pack_guarded = |url: &str| -> Result<CuratorPack, PinDaemonError> {
        if !allow_direct_http && effective_proxy.is_none() {
            return Err(PinDaemonError::PrivacyPreflightFailed(format!(
                "refusing clearnet HTTP fetch for remote --curator URL '{url}' while I2P SAM privacy isolation is active (configure --manifest-proxy <host:port> or pass a local file / raivo://subscribe URI)"
            )));
        }
        Ok(fetch_curator_pack_from_url(
            url,
            effective_proxy.as_deref(),
            timeout,
        )?)
    };

    let trimmed_low = trimmed.to_ascii_lowercase();
    let mut specs: Vec<CuratorSeedSpec> =
        if trimmed_low.starts_with("raivo://") {
            match parse_raivo_uri(trimmed)? {
                RaivoLink::Subscribe(inv) => vec![CuratorSeedSpec {
                    alias: inv.alias,
                    governance: inv.governance,
                    dht_salt: inv.dht_salt,
                    nostr_relays: inv.nostr_relays,
                    mirror_urls: inv.mirror_urls,
                }],
                RaivoLink::PackInline(pack) => specs_from_pack(pack),
                RaivoLink::PackUrl { url, .. } => specs_from_pack(fetch_pack_guarded(&url)?),
            }
        } else if trimmed_low.starts_with("http://") || trimmed_low.starts_with("https://") {
            specs_from_pack(fetch_pack_guarded(trimmed)?)
        } else if Path::new(trimmed).is_file() {
            let content = fs::read_to_string(trimmed)?;
            if let Ok(pack) = CuratorPack::from_json_str(&content) {
                specs_from_pack(pack)
            } else if let Ok(policy) = serde_json::from_str::<GovernancePolicy>(&content) {
                policy.validate()?;
                let cid = policy.canonical_id()?;
                vec![CuratorSeedSpec {
                    alias: Path::new(trimmed)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&cid)
                        .to_owned(),
                    governance: policy,
                    dht_salt: default_dht_salt.to_owned(),
                    nostr_relays: Vec::new(),
                    mirror_urls: Vec::new(),
                }]
            } else {
                return Err(PinDaemonError::InvalidCatalog(format!(
                    "file '{}' is neither a CuratorPack JSON nor a GovernancePolicy JSON",
                    trimmed
                )));
            }
        } else {
            let pk = parse_ed25519_pubkey(trimmed)?;
            let gov = GovernancePolicy::single_key(&pk);
            let cid = gov.canonical_id()?;
            vec![CuratorSeedSpec {
                alias: cid,
                governance: gov,
                dht_salt: default_dht_salt.to_owned(),
                nostr_relays: Vec::new(),
                mirror_urls: Vec::new(),
            }]
        };

    for spec in &mut specs {
        if spec.dht_salt.trim().is_empty() {
            spec.dht_salt = default_dht_salt.to_owned();
        }
        for r in extra_relays {
            let t = r.trim();
            if !t.is_empty() && !spec.nostr_relays.iter().any(|x| x == t) {
                spec.nostr_relays.push(t.to_owned());
            }
        }
        for m in extra_mirrors {
            let t = m.trim();
            if !t.is_empty() && !spec.mirror_urls.iter().any(|x| x == t) {
                spec.mirror_urls.push(t.to_owned());
            }
        }
    }

    Ok(specs)
}

fn specs_from_pack(pack: CuratorPack) -> Vec<CuratorSeedSpec> {
    pack.curators
        .into_iter()
        .map(|inv| CuratorSeedSpec {
            alias: inv.alias,
            governance: inv.governance,
            dht_salt: inv.dht_salt,
            nostr_relays: inv.nostr_relays,
            mirror_urls: inv.mirror_urls,
        })
        .collect()
}

/// Fail-closed multi-transport curator resolver with persisted anti-rollback watermarks
/// and local verified-manifest caching for headless `library-pin` nodes.
pub struct CuratorCatalogResolver {
    storage_dir: PathBuf,
    specs: Vec<CuratorSeedSpec>,
    transport: PrivacyTransport,
    manifest_proxy: Option<String>,
    timeout: Duration,
}

impl CuratorCatalogResolver {
    pub fn new(
        storage_dir: impl Into<PathBuf>,
        specs: Vec<CuratorSeedSpec>,
        transport: PrivacyTransport,
        manifest_proxy: Option<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            storage_dir: storage_dir.into(),
            specs,
            transport,
            manifest_proxy,
            timeout,
        }
    }

    pub fn specs(&self) -> &[CuratorSeedSpec] {
        &self.specs
    }

    fn watermark_path(&self) -> PathBuf {
        self.storage_dir.join("curator_watermarks.json")
    }

    fn cached_manifest_path(&self, curator_id: &str) -> PathBuf {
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
        self.storage_dir
            .join("resolved_manifests")
            .join(format!("{safe}.json"))
    }

    /// Resolves all configured curators respecting strict privacy isolation:
    /// - `Clearnet` / `WireGuardInterface`: uses live `libtorrent` BEP 44 DHT + Nostr + HTTP/HTTPS mirrors + cached manifest.
    /// - `Socks5`: skips clearnet UDP DHT; routes Nostr + HTTP/HTTPS/`.onion` mirrors strictly via SOCKS5h + cached manifest.
    /// - `I2pSam`: skips clearnet UDP DHT; never makes direct clearnet HTTP/Nostr connections (uses explicit `--manifest-proxy` if provided + cached manifest).
    pub fn resolve_candidates(
        &self,
        session: &Arc<LibtorrentSession>,
    ) -> Result<CuratorResolutionSummary, PinDaemonError> {
        self.resolve_candidates_optional_session(Some(session))
    }

    /// Resolves all configured curators, optionally using a live `libtorrent` session for
    /// BEP 44 DHT lookups (omitted in external `--watch-dir` / `--qbittorrent-url` modes).
    pub fn resolve_candidates_optional_session(
        &self,
        session: Option<&Arc<LibtorrentSession>>,
    ) -> Result<CuratorResolutionSummary, PinDaemonError> {
        let manifests_dir = self.storage_dir.join("resolved_manifests");
        fs::create_dir_all(&manifests_dir)?;

        let clean_proxy = self
            .manifest_proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let (allow_dht, allow_direct_net, effective_proxy): (bool, bool, Option<String>) =
            match &self.transport {
                PrivacyTransport::Clearnet { enable_dht, .. } => {
                    (*enable_dht, true, clean_proxy)
                }
                PrivacyTransport::WireGuardInterface { enable_dht, .. } => {
                    (*enable_dht, true, clean_proxy)
                }
                PrivacyTransport::Socks5 { host, port, .. } => {
                    (false, false, Some(format!("{host}:{port}")))
                }
                PrivacyTransport::I2pSam { .. } => (false, false, clean_proxy),
            };

        let mut resolved = Vec::new();
        let mut failures = Vec::new();
        let mut all_candidates = Vec::new();
        let mut seen_infohashes = HashSet::new();

        for spec in &self.specs {
            let cid = spec.canonical_id()?;
            let cache_file = self.cached_manifest_path(&cid);

            let mut resolver = MultiTransportResolver::new()
                .with_watermark_store(self.watermark_path());

            if allow_dht {
                if let Some(sess) = session {
                    resolver = resolver.with_dht(LibtorrentBep44Transport::new(
                        Arc::clone(sess),
                        spec.dht_salt.clone(),
                        self.timeout,
                    ));
                }
            }

            if allow_direct_net || effective_proxy.is_some() {
                for relay in &spec.nostr_relays {
                    let tr = match &effective_proxy {
                        Some(proxy) => NostrEnvelopeTransport::with_socks5_proxy(
                            relay.clone(),
                            proxy.clone(),
                            self.timeout,
                        ),
                        None => NostrEnvelopeTransport::new(relay.clone(), self.timeout),
                    };
                    resolver = resolver.add_nostr_relay(tr);
                }
                for mirror in &spec.mirror_urls {
                    let tr = match &effective_proxy {
                        Some(proxy) => TorOnionHttpTransport::via_socks5h(
                            proxy.clone(),
                            mirror.clone(),
                            self.timeout,
                        ),
                        None => TorOnionHttpTransport::direct_http(mirror.clone(), self.timeout),
                    };
                    resolver = resolver.add_http_mirror(tr);
                }
            }

            if cache_file.is_file() {
                resolver = resolver.add_file_mirror(LocalFileMirrorTransport::new(&cache_file));
            }

            match resolver.resolve(&spec.governance, None) {
                Ok(res) => {
                    let mut curator_candidates = Vec::new();
                    if let Some(ref manifest) = res.manifest {
                        if let Err(err) = manifest.save_json(&cache_file) {
                            warn!(curator = %spec.alias, %err, "failed to cache verified manifest");
                        }
                        curator_candidates.extend(candidates_from_signed_manifest(manifest)?);
                    }
                    // If Mainline DHT carried an even newer verified pointer than mirrors (or no mirror existed),
                    // pin the verified BEP 44 `base_index_bt2` swarm directly!
                    if let Some(ref dht_bt2) = res.dht_base_index_bt2 {
                        let base_hex = hex::encode(normalize_bt2_hash(dht_bt2)?);
                        let seq = res.dht_sequence.unwrap_or(res.winning_sequence);
                        if !curator_candidates
                            .iter()
                            .any(|c| c.infohash.eq_ignore_ascii_case(&base_hex))
                        {
                            curator_candidates.push(SwarmCandidate {
                                shard_id: format!("{}-dht-base-seq{seq}", spec.alias),
                                infohash: base_hex.clone(),
                                size_bytes: 512 * 1024 * 1024,
                                tier: ShardTier::SearchIndex,
                                torrent_path: None,
                                magnet_uri: Some(format!("magnet:?xt=urn:btmh:1220{base_hex}")),
                                web_seeds: vec![],
                                direct_peers: vec![],
                                tracker_seeders: None,
                            });
                        }
                    }

                    let count = curator_candidates.len();
                    for cand in curator_candidates {
                        if seen_infohashes.insert(cand.infohash.to_ascii_lowercase()) {
                            all_candidates.push(cand);
                        }
                    }

                    info!(
                        curator = %spec.alias,
                        transport = %res.winning_transport,
                        sequence = res.winning_sequence,
                        candidates = count,
                        "resolved verified curator catalog"
                    );
                    resolved.push(ResolvedCuratorStatus {
                        alias: spec.alias.clone(),
                        curator_id: cid,
                        winning_transport: res.winning_transport,
                        sequence: res.winning_sequence,
                        candidate_count: count,
                    });
                }
                Err(err) => {
                    warn!(curator = %spec.alias, %err, "failed to resolve curator manifest");
                    failures.push(format!("{} ({}): {}", spec.alias, cid, err));
                }
            }
        }

        Ok(CuratorResolutionSummary {
            resolved,
            failures,
            candidates: all_candidates,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::thread;

    use libtorrent_bridge::loopback_dht_session_config;
    use manifest::{
        CuratorInvite, CuratorKeypair, DeltaPointer, RootManifestPayload, SignedRootManifest,
        BEP44_DEFAULT_SALT, MANIFEST_SCHEMA_VERSION,
    };

    use super::*;

    fn signed_manifest(
        kp: &CuratorKeypair,
        seq: u64,
        base_fill: u8,
        delta_fill: Option<u8>,
    ) -> SignedRootManifest {
        let deltas = delta_fill
            .map(|f| {
                vec![DeltaPointer {
                    shard_id: format!("delta-seq-{seq}"),
                    bt2_infohash: format!("btmh:1220{}", hex::encode([f; 32])),
                    manifest_sha256: hex::encode([f.wrapping_add(1); 32]),
                    published_at: 1_797_724_800 + seq,
                    description: None,
                }]
            })
            .unwrap_or_default();
        SignedRootManifest::sign_new(
            RootManifestPayload {
                schema_version: MANIFEST_SCHEMA_VERSION,
                curator_pubkey: kp.ed25519_uri(),
                curator_name: "Auto-Resolve Curator".into(),
                sequence: seq,
                timestamp: 1_797_724_800 + seq,
                base_index_bt2: format!("btmh:1220{}", hex::encode([base_fill; 32])),
                base_manifest_sha256: hex::encode([base_fill.wrapping_add(1); 32]),
                delta_segments: deltas,
                offline_sqlite_bt2: None,
                bootstrap_relays: vec![],
                key_rotation: None,
                recommended_curators: vec![],
                codec_artifacts: vec![],
            },
            kp,
        )
        .unwrap()
    }

    #[test]
    fn curator_resolver_parses_raivo_invite_upgrades_manifest_rejects_rollback_and_caches() {
        let dir = tempfile::tempdir().unwrap();
        let kp = CuratorKeypair::generate().unwrap();
        let m1 = signed_manifest(&kp, 1, 0x11, None);
        let m2 = signed_manifest(&kp, 2, 0x11, Some(0x22));

        let served_body = Arc::new(Mutex::new(serde_json::to_string(&m1).unwrap()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let body_srv = Arc::clone(&served_body);
        let srv = thread::spawn(move || {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = sock.read(&mut req);
                let payload = body_srv.lock().unwrap().clone();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                sock.write_all(resp.as_bytes()).unwrap();
            }
        });

        let invite = CuratorInvite {
            alias: "Auto-Resolve Curator".into(),
            governance: GovernancePolicy::single_key(&kp.public_key_bytes()),
            description: None,
            trust_priority: 80,
            dht_salt: BEP44_DEFAULT_SALT.into(),
            nostr_relays: vec![],
            mirror_urls: vec![format!("http://{addr}/manifest.json")],
            local_shard_dir: None,
        };
        let uri = invite.to_uri().unwrap();

        let specs = parse_curator_specs(
            &uri,
            BEP44_DEFAULT_SALT,
            &[],
            &[],
            None,
            Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].alias, "Auto-Resolve Curator");

        let session = Arc::new(LibtorrentSession::new(&loopback_dht_session_config()).unwrap());
        let resolver = CuratorCatalogResolver::new(
            dir.path(),
            specs,
            PrivacyTransport::Clearnet {
                listen_interfaces: "127.0.0.1:0".into(),
                enable_dht: false,
                dht_loopback_mode: true,
            },
            None,
            Duration::from_secs(3),
        );

        // 1. Resolve seq 1 -> 1 base candidate
        let r1 = resolver.resolve_candidates(&session).unwrap();
        assert_eq!(r1.resolved.len(), 1);
        assert_eq!(r1.resolved[0].sequence, 1);
        assert_eq!(r1.candidates.len(), 1);

        // 2. Curator publishes seq 2 with a new delta shard -> auto-upgrades to 2 candidates!
        *served_body.lock().unwrap() = serde_json::to_string(&m2).unwrap();
        let r2 = resolver.resolve_candidates(&session).unwrap();
        assert_eq!(r2.resolved[0].sequence, 2);
        assert_eq!(r2.candidates.len(), 2);

        // 3. Compromised mirror attempts rollback to seq 1 -> rejected, cached verified seq 2 wins!
        *served_body.lock().unwrap() = serde_json::to_string(&m1).unwrap();
        let r3 = resolver.resolve_candidates(&session).unwrap();
        assert_eq!(r3.resolved[0].sequence, 2);
        assert_eq!(r3.candidates.len(), 2);

        srv.join().unwrap();

        // 4. Mirror goes completely offline -> cached verified seq 2 still resolves cleanly!
        let r4 = resolver.resolve_candidates(&session).unwrap();
        assert_eq!(r4.resolved[0].sequence, 2);
        assert_eq!(r4.candidates.len(), 2);
    }

    #[test]
    fn i2p_parse_curator_specs_fails_closed_for_remote_urls_but_allows_offline_specs() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let kp = CuratorKeypair::generate().unwrap();
        let invite = CuratorInvite {
            alias: "Offline Curator".into(),
            governance: GovernancePolicy::single_key(&kp.public_key_bytes()),
            description: None,
            trust_priority: 80,
            dht_salt: BEP44_DEFAULT_SALT.into(),
            nostr_relays: vec![],
            mirror_urls: vec![],
            local_shard_dir: None,
        };
        let uri = invite.to_uri().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let hit_bg = Arc::clone(&hit);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok(_) => hit_bg.store(true, Ordering::SeqCst),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let i2p = PrivacyTransport::I2pSam {
            sam_host: "127.0.0.1".into(),
            sam_port: 7656,
            inbound_quantity: 2,
            outbound_quantity: 2,
            inbound_length: 2,
            outbound_length: 2,
        };

        // Remote HTTP URL with None and Some("") proxy MUST fail closed without connecting!
        for proxy in [None, Some(""), Some("   ")] {
            let err = parse_curator_specs_with_policy(
                &format!("http://{addr}/pack.json"),
                BEP44_DEFAULT_SALT,
                &[],
                &[],
                &i2p,
                proxy,
                Duration::from_secs(2),
            )
            .unwrap_err();
            assert!(
                matches!(err, PinDaemonError::PrivacyPreflightFailed(_)),
                "expected PrivacyPreflightFailed, got {err:?}"
            );

            let pack_url = format!("raivo://pack?url=http%3A%2F%2F{addr}%2Fpack.json");
            let err2 = parse_curator_specs_with_policy(
                &pack_url,
                BEP44_DEFAULT_SALT,
                &[],
                &[],
                &i2p,
                proxy,
                Duration::from_secs(2),
            )
            .unwrap_err();
            assert!(
                matches!(err2, PinDaemonError::PrivacyPreflightFailed(_)),
                "expected PrivacyPreflightFailed for raivo://pack?url, got {err2:?}"
            );
        }

        // Inline subscribe URI and raw pk: key continue to work offline under I2P.
        assert!(parse_curator_specs_with_policy(
            &uri,
            BEP44_DEFAULT_SALT,
            &[],
            &[],
            &i2p,
            None,
            Duration::from_secs(2),
        )
        .is_ok());
        assert!(parse_curator_specs_with_policy(
            &kp.ed25519_uri(),
            BEP44_DEFAULT_SALT,
            &[],
            &[],
            &i2p,
            None,
            Duration::from_secs(2),
        )
        .is_ok());

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        assert!(!hit.load(Ordering::SeqCst), "I2P mode leaked HTTP request before preflight");
    }
}
