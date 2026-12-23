//! Phase 4: Serverless Naming, Multi-Curator Governance, and Federated Search.
//!
//! Replaces DNS domains and centralized servers with unseizable cryptographic pointers:
//! - [`CuratorKeypair`] & [`zbase32`]: OS-CSPRNG Ed25519 curator identities with PKARR `pk:<z-base-32>` URIs.
//! - [`SignedRootManifest`] & [`GovernancePolicy`]: Canonical domain-separated JSON manifests supporting
//!   both 1-of-1 (`SingleKey`) and M-of-N (`ThresholdQuorum`) multi-curator governance with strict
//!   Ed25519 verification (`verify_strict`) and monotonic anti-rollback protection.
//! - [`CompactDhtPointer`] & [`SignedBep44Record`]: `<1000`-byte canonical bencode Mainline DHT
//!   mutable items verified identically by `libtorrent-rasterbar` 2.0 and Rust.
//! - [`transport`]: Native `libtorrent-rasterbar` `BEP 44` DHT, NIP-01/NIP-33 Nostr relays (RFC 6455 WS),
//!   Tor `.onion` HTTP over RFC 1928 `SOCKS5h` (`ATYP=0x03`), and [`MultiTransportResolver`] with
//!   persisted anti-rollback watermarks.
//! - [`federation`]: Multi-curator [`CuratorSubscriptionStore`] (with signed key-rotation handoff)
//!   and [`FederatedCatalogSearcher`] merging Phase 3 shards deduplicated by `file_sha256`.

pub mod bep44;
pub mod discovery;
pub mod error;
pub mod federation;
pub mod keygen;
pub mod model;
pub mod nostr;
pub mod swarm_tracker;
pub mod transport;
pub mod zbase32;

pub use bep44::{
    bep44_signing_buffer, CompactDhtPointer, SignedBep44Record, BEP44_DEFAULT_SALT,
    BEP44_MAX_SALT_BYTES, BEP44_MAX_VALUE_BYTES,
};
pub use discovery::{
    fetch_curator_pack_from_url, parse_raivo_uri, CuratorInvite, CuratorPack, RaivoLink,
    CURATOR_PACK_SCHEMA_VERSION, MAX_CURATOR_PACK_BYTES,
};
pub use error::ManifestError;
pub use federation::{
    CuratorSubscription, CuratorSubscriptionStore, DiscoveredCurator, FederatedCatalogSearcher,
    FederatedSearchHit, FederatedSearchResponse, WorkMirrorSource,
};
pub use tantivy_p2p_vfs::FacetBucket;
pub use keygen::{verify_ed25519_strict, CuratorKeyFile, CuratorKeypair};
pub use model::{
    format_bt2_uri, is_safe_manifest_id, normalize_bt2_hash, CodecArtifactPin, CodecKind,
    CuratorSignature, DeltaPointer, GovernancePolicy, KeyRotationNotice, RecommendedCurator,
    RootManifestPayload, SignedRootManifest, VerifiedManifestReport, MANIFEST_SCHEMA_VERSION,
};
pub use nostr::{
    fetch_relay_nip11_info, generate_nostr_secret_key, nostr_pubkey_hex, sign_nostr_event,
    verify_nostr_event, NostrEvent, NostrNip11Info, NostrRelayClient,
};
pub use swarm_tracker::{
    filter_swarm_tracker_entries, load_swarm_tracker_entries, normalize_v1_hex, normalize_v2_hex,
    parse_human_size_bytes, parse_magnet_uri_entry, parse_swarm_tracker_bytes, SwarmTrackerEntry,
    SwarmTrackerFilter, MAX_SWARM_TRACKER_BYTES,
};
pub use transport::{
    fetch_http_bytes, fetch_url_bytes, fetch_url_bytes_with_auth, fetch_url_bytes_with_progress,
    fetch_url_range_bytes, AntiRollbackWatermarkStore, Bep44PublishReport, LibtorrentBep44Transport,
    LocalFileMirrorTransport, MultiTransportResolution, MultiTransportResolver,
    NostrEnvelopeTransport, NostrManifestEvent, TorOnionHttpTransport, TransportOutcome,
    NOSTR_MANIFEST_KIND,
};
pub use zbase32::{decode_zbase32, encode_zbase32, format_pkarr_uri, parse_ed25519_pubkey};
