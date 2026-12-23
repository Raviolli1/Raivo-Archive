//! Turnkey Curator Publishing ("Publish a Shard in 5 Minutes").
//!
//! Pure-Rust end-to-end pipeline powering both the in-app **Publish a Shard** studio
//! wizard and `curator-cli publish-shard`:
//! - Ingests books from any combination of:
//!   - **Calibre libraries** (`metadata.db` + book files on disk)
//!   - **Local book folders** (`.epub`, `.pdf`, `.fb2`, `.fb2.zip`, `.cbz`, `.djvu`, `.mobi`, `.azw3`, `.cbr`, `.txt`)
//!   - **Bibliographic CSV / TSV / JSON / NDJSON / Parquet** files or pasted text
//!   - **Magnet lists & Swarm Tracker exports** (ATor JSON, NDJSON, CSV, raw infohashes)
//!   - **Existing `.torrent` folders** (extracting exact BitTorrent v1/v2 infohashes, trackers & web seeds)
//!   - **The user's local Raivo Library** (carrying live Hot BitTorrent v2 infohashes)
//! - Compiles a single-segment `128 KiB` content-addressed `multilingual_v1` Tantivy shard
//!   (plus optional piece-aligned `shard.torrent` and air-gapped Offline SQLite FTS5 bundle)
//! - Manages persistent Ed25519 curator identities with automatic monotonic `sequence` increments
//! - Strictly self-verifies `root_manifest.json`, builds `raivo://subscribe?...` + `curator-pack.json`,
//!   and assembles a ready-to-deploy static hosting site (`index.html`, `.nojekyll`, `catalog/*`)
//!   for GitHub Pages, Cloudflare Pages, Netlify Drop, IPFS, or Tor Onion mirrors.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use canonical_ir::{decode_rbook, encode_rbook, ingest_book_file, CanonicalBook, ExtractedAsset};
use container_index::bencode::parse as parse_bencode;
use container_index::{index_torrent, IndexOptions, TorrentMeta};
use corpus_pack::{
    build_rpk_file, train_domain_dictionary, train_immutable_domain_dictionary, ExternalCodecDict,
    GlobalAssetPool, RpkBuildOptions, DEFAULT_RPK_PIECE_LENGTH,
};
use index_compiler::{
    build_offline_sqlite_bundle, compile_tantivy_shard, load_documents_from_parquet,
    ShardCompileOptions,
};
use libtorrent_bridge::create_torrent;
use manifest::{
    fetch_url_bytes, format_bt2_uri, normalize_bt2_hash, parse_raivo_uri,
    parse_swarm_tracker_bytes, CodecArtifactPin, CodecKind, CuratorInvite, CuratorKeypair,
    CuratorPack, GovernancePolicy, RaivoLink, RecommendedCurator, RootManifestPayload,
    SignedRootManifest, SwarmTrackerEntry, BEP44_DEFAULT_SALT, CURATOR_PACK_SCHEMA_VERSION,
    MANIFEST_SCHEMA_VERSION,
};
use md5::Md5;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tantivy_p2p_vfs::{normalize_language_code, CatalogDocument};
use walkdir::WalkDir;

use crate::epub::parse_epub_file;
use crate::error::ReaderCoreError;
use crate::formats::{normalize_format_hint, parse_fb2_file};
use crate::nostr::NostrPublishReport;
use crate::seeder::CachedBookEntry;

const MAX_PUBLISHER_FILE_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_PUBLISH_TRUST_PRIORITY: u32 = 60;
const PROFILES_SCHEMA_VERSION: u32 = 1;

/// Request payload driving both `preview_publish_shard` and `publish_curator_shard`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PublishShardRequest {
    /// Human-readable Curator / Shard title (e.g. `"Latin American Classics"`).
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub maintainer: Option<String>,
    /// Stable profile slug; reusing an existing slug reuses its Ed25519 key & increments sequence.
    #[serde(default)]
    pub slug: Option<String>,
    /// Public static mirror base URL (e.g. `https://alice.github.io/my-books/catalog`).
    #[serde(default)]
    pub mirror_url: Option<String>,
    #[serde(default)]
    pub trust_priority: Option<u32>,
    /// Include books from the user's local Raivo Library shelf.
    #[serde(default)]
    pub include_local_library: bool,
    /// When `include_local_library` is true, include only user-pinned favorites.
    #[serde(default)]
    pub pinned_only: bool,
    /// Local book directories and/or Calibre libraries (auto-detects `metadata.db`).
    #[serde(default)]
    pub books_dirs: Vec<String>,
    /// Local CSV, TSV, JSON, NDJSON, Parquet, or magnet/swarm tracker files.
    #[serde(default)]
    pub catalog_files: Vec<String>,
    /// Inline pasted CSV, TSV, JSON, NDJSON, or magnet/infohash list.
    #[serde(default)]
    pub inline_catalog_text: Option<String>,
    /// Directories containing existing `.torrent` files.
    #[serde(default)]
    pub torrents_dirs: Vec<String>,
    /// In desktop mode, import & seed local folder books as live Hot BitTorrent v2 torrents.
    #[serde(default)]
    pub seed_local_books: bool,
    /// Opt-in: semantically deconstruct local books (`.epub`, `.pdf`, `.fb2`, `.txt`, `.rbk`)
    /// into canonical `.rbk` ASTs packed inside piece-aligned seekable `.rpk` solid packs,
    /// deduplicate Tier 2 figures/covers into `catalog/tier2_assets/`, and pin Stage A `.zdict`
    /// codec artifacts inside `catalog/root_manifest.json`.
    #[serde(default)]
    pub distill_rpk: bool,
    /// Piece length in bytes for distilled `.rpk` packs (power of two >= 16384; default `262144`).
    #[serde(default)]
    pub rpk_piece_size: Option<u32>,
    /// When `distill_rpk` is true, train & pin a Stage A `ZstdDict` dictionary in `root_manifest.json`.
    #[serde(default = "default_true")]
    pub rpk_use_zstd_dict: bool,
    /// Optional immutable Stage A codec ID (e.g. `"raivo-dict-en-prose-v1"`); auto-derived if omitted.
    #[serde(default)]
    pub rpk_codec_id: Option<String>,
    /// Enable intra-frame "Git for Books" structural `EditionDelta` coding inside `.rpk` frames.
    #[serde(default = "default_true")]
    pub rpk_enable_edition_deltas: bool,
    /// Maximum canonical books packed into each seekable solid `.rpk` frame (default `8`).
    #[serde(default)]
    pub rpk_max_books_per_frame: Option<usize>,
    /// Package a 128 KiB piece-aligned hybrid BitTorrent v2 `shard.torrent`.
    #[serde(default = "default_true")]
    pub build_torrent: bool,
    /// Also compile an air-gapped zstd-compressed SQLite FTS5 offline bundle.
    #[serde(default)]
    pub build_offline_sqlite: bool,
    /// Immediately subscribe to the published shard inside this app's Discover tab.
    #[serde(default = "default_true")]
    pub subscribe_locally: bool,
    /// Also announce the published curator to connected Nostr relays (`NIP-78` `kind: 30078`).
    #[serde(default)]
    pub announce_nostr: bool,
    /// Optional Nostr relay URLs embedded in the signed manifest and `raivo://` invite.
    #[serde(default)]
    pub nostr_relays: Vec<String>,
    /// Optional `raivo://subscribe?...` invites of sibling curators to vouch for (Web of Trust).
    #[serde(default)]
    pub recommend_invites: Vec<String>,
    /// Output directory where the static site (`index.html`, `.nojekyll`, `catalog/*`) is written.
    #[serde(default)]
    pub output_dir: Option<String>,
    /// Explicit Ed25519 keypair file path (primarily for `curator-cli`; auto-generated if absent).
    #[serde(default)]
    pub key_path: Option<String>,
    /// Explicit manifest sequence override; when `None`, auto-increments monotonically.
    #[serde(default)]
    pub sequence_override: Option<u64>,
}

fn default_true() -> bool {
    true
}

/// Telemetry & artifact inventory emitted when `PublishShardRequest::distill_rpk` is enabled.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RpkPublishSummary {
    pub packs_built: usize,
    pub books_packed: usize,
    pub edition_deltas_coded: u32,
    pub solid_frames_built: u32,
    pub piece_length: u32,
    pub total_source_bytes: u64,
    pub total_raw_rbk_bytes: u64,
    pub total_final_rpk_bytes: u64,
    pub compression_ratio: f64,
    pub tier2_unique_assets: u64,
    pub tier2_dedup_bytes_saved: u64,
    pub pinned_codecs: Vec<CodecArtifactPin>,
    /// Relative paths under `catalog/` (e.g. `packs/my-shard-en-prose-0001.rpk`).
    pub pack_files: Vec<String>,
}

/// Saved local publishing identity & metadata so repeat publishes increment `sequence` smoothly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedShardProfile {
    pub slug: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintainer: Option<String>,
    pub pkarr_uri: String,
    pub key_path: PathBuf,
    pub last_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_url: Option<String>,
    pub output_dir: PathBuf,
    pub last_invite_uri: String,
    pub last_published_at: u64,
    pub last_doc_count: usize,
    pub last_chunk_count: usize,
    pub last_index_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProfilesStoreFile {
    schema_version: u32,
    profiles: Vec<PublishedShardProfile>,
}

/// Per-source ingestion breakdown shown in the preview step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishPreviewSourceStat {
    pub source_label: String,
    pub source_kind: String,
    pub count: usize,
}

/// Lightweight book preview row for the studio wizard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishPreviewSample {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    pub filesize: u64,
    pub has_p2p: bool,
    pub has_web_seed: bool,
}

/// Dry-run preview returned before compiling & signing a curator shard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishPreview {
    pub total_documents: usize,
    pub duplicates_merged: usize,
    pub detected_calibre: bool,
    pub local_files_count: usize,
    pub format_counts: BTreeMap<String, usize>,
    pub language_counts: BTreeMap<String, usize>,
    pub source_stats: Vec<PublishPreviewSourceStat>,
    pub samples: Vec<PublishPreviewSample>,
    pub warnings: Vec<String>,
}

/// Full receipt returned after compiling, signing, verifying, and assembling a static curator site.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishShardResult {
    pub profile: PublishedShardProfile,
    pub sequence: u64,
    pub pkarr_uri: String,
    pub invite_uri: String,
    pub base_manifest_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard_bt2_uri: Option<String>,
    pub total_documents: usize,
    pub duplicates_merged: usize,
    pub chunk_count: usize,
    pub total_index_bytes: u64,
    pub site_dir: PathBuf,
    pub catalog_dir: PathBuf,
    pub index_html_path: PathBuf,
    pub root_manifest_path: PathBuf,
    pub pack_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard_torrent_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_sqlite_path: Option<PathBuf>,
    pub library_pin_command: String,
    pub local_books_seeded: usize,
    pub subscribed_locally: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nostr_publish: Option<NostrPublishReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpk_summary: Option<RpkPublishSummary>,
    pub warnings: Vec<String>,
}

/// Internal ingested document paired with optional local disk path for optional Hot v2 seeding.
#[derive(Debug, Clone)]
pub struct IngestedBook {
    pub doc: CatalogDocument,
    pub local_file_path: Option<PathBuf>,
}

/// Result of ingesting all configured sources from a [`PublishShardRequest`].
#[derive(Debug, Clone)]
pub struct IngestedCollection {
    pub books: Vec<IngestedBook>,
    pub duplicates_merged: usize,
    pub detected_calibre: bool,
    pub source_stats: Vec<PublishPreviewSourceStat>,
    pub warnings: Vec<String>,
}

/// Normalizes a curator display name into a safe filesystem & URL slug.
pub fn sanitize_curator_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "my-curator-shard".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

/// Loads saved local publisher profiles from `<data_dir>/publisher/profiles.json`.
pub fn load_publisher_profiles(data_dir: &Path) -> Vec<PublishedShardProfile> {
    let path = data_dir.join("publisher").join("profiles.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(file) = serde_json::from_str::<ProfilesStoreFile>(&raw) else {
        return Vec::new();
    };
    file.profiles
}

/// Persists (upserts by `slug`) a [`PublishedShardProfile`] atomically under `<data_dir>/publisher/profiles.json`.
pub fn save_publisher_profile(
    data_dir: &Path,
    profile: &PublishedShardProfile,
) -> Result<Vec<PublishedShardProfile>, ReaderCoreError> {
    let pub_dir = data_dir.join("publisher");
    fs::create_dir_all(&pub_dir)?;
    let mut profiles = load_publisher_profiles(data_dir);
    if let Some(existing) = profiles.iter_mut().find(|p| p.slug == profile.slug) {
        *existing = profile.clone();
    } else {
        profiles.push(profile.clone());
    }
    profiles.sort_by_key(|p| std::cmp::Reverse(p.last_published_at));

    let store = ProfilesStoreFile {
        schema_version: PROFILES_SCHEMA_VERSION,
        profiles: profiles.clone(),
    };
    let path = pub_dir.join("profiles.json");
    let tmp = pub_dir.join("profiles.json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&store)?)?;
    fs::rename(&tmp, &path)?;
    Ok(profiles)
}

/// Resolves or creates the Ed25519 [`CuratorKeypair`] for a publish request.
pub fn load_or_create_keypair(
    key_path: &Path,
    label: &str,
) -> Result<CuratorKeypair, ReaderCoreError> {
    if key_path.is_file() {
        CuratorKeypair::load_key_file(key_path)
            .map(|(kp, _)| kp)
            .map_err(ReaderCoreError::from)
    } else {
        if let Some(parent) = key_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let kp = CuratorKeypair::generate()?;
        kp.save_key_file(key_path, label)?;
        Ok(kp)
    }
}

/// Computes the next strictly monotonic sequence number by checking:
/// 1. `sequence_override` (if provided and >= 1)
/// 2. Previous profile `last_sequence`
/// 3. Existing local `<site_dir>/catalog/root_manifest.json`
/// 4. Optional live remote `<mirror_url>/root_manifest.json` (best-effort, non-fatal if unreachable)
pub fn resolve_next_sequence(
    sequence_override: Option<u64>,
    profile_last_sequence: u64,
    site_dir: &Path,
    mirror_url: Option<&str>,
    socks5_proxy: Option<&str>,
) -> u64 {
    if let Some(seq) = sequence_override {
        if seq >= 1 {
            return seq;
        }
    }
    let mut max_seen = profile_last_sequence;

    let local_manifest = site_dir.join("catalog").join("root_manifest.json");
    if let Ok(existing) = SignedRootManifest::load_json(&local_manifest) {
        max_seen = max_seen.max(existing.payload.sequence);
    }

    if let Some(base) = mirror_url.map(str::trim).filter(|s| !s.is_empty()) {
        let manifest_url = if base.ends_with("/root_manifest.json") {
            base.to_owned()
        } else {
            format!("{}/root_manifest.json", base.trim_end_matches('/'))
        };
        if let Ok(bytes) = fetch_url_bytes(
            &manifest_url,
            socks5_proxy,
            Duration::from_secs(8),
            2 * 1024 * 1024,
            Some("application/json"),
        ) {
            if let Ok(remote) = serde_json::from_slice::<SignedRootManifest>(&bytes) {
                max_seen = max_seen.max(remote.payload.sequence);
            }
        }
    }

    max_seen.saturating_add(1).max(1)
}

/// Ingests all book/catalog/torrent/library sources specified in `req` and deduplicates them.
pub fn ingest_publish_sources(
    req: &PublishShardRequest,
    local_library: &[CachedBookEntry],
) -> Result<IngestedCollection, ReaderCoreError> {
    let default_collection = if req.name.trim().is_empty() {
        "community".to_owned()
    } else {
        sanitize_curator_slug(&req.name)
    };

    let mut raw_books: Vec<IngestedBook> = Vec::new();
    let mut source_stats: Vec<PublishPreviewSourceStat> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut detected_calibre = false;

    // 1. Local Raivo Library shelf
    if req.include_local_library {
        let mut count = 0usize;
        for entry in local_library {
            if req.pinned_only && !entry.pinned_by_user {
                continue;
            }
            raw_books.push(book_from_cached_entry(entry, &default_collection));
            count += 1;
        }
        source_stats.push(PublishPreviewSourceStat {
            source_label: if req.pinned_only {
                "Raivo Library (Pinned)".to_owned()
            } else {
                "Raivo Library".to_owned()
            },
            source_kind: "library".to_owned(),
            count,
        });
    }

    // 2. Local books folders / Calibre libraries
    for raw_dir in &req.books_dirs {
        let trimmed = raw_dir.trim();
        if trimmed.is_empty() {
            continue;
        }
        let dir = Path::new(trimmed);
        if !dir.is_dir() {
            warnings.push(format!("Skipped missing books folder: {trimmed}"));
            continue;
        }
        let (items, is_calibre, mut dir_warnings) =
            ingest_books_directory(dir, &default_collection)?;
        if is_calibre {
            detected_calibre = true;
        }
        warnings.append(&mut dir_warnings);
        source_stats.push(PublishPreviewSourceStat {
            source_label: dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| trimmed.to_owned()),
            source_kind: if is_calibre {
                "calibre".to_owned()
            } else {
                "folder".to_owned()
            },
            count: items.len(),
        });
        raw_books.extend(items);
    }

    // 3. Local catalog files (Parquet, CSV, TSV, JSON, NDJSON, magnet lists)
    for raw_file in &req.catalog_files {
        let trimmed = raw_file.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = Path::new(trimmed);
        if !path.is_file() {
            warnings.push(format!("Skipped missing catalog file: {trimmed}"));
            continue;
        }
        let label = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| trimmed.to_owned());
        let (items, kind, mut file_warnings) =
            ingest_catalog_file(path, &default_collection)?;
        warnings.append(&mut file_warnings);
        source_stats.push(PublishPreviewSourceStat {
            source_label: label,
            source_kind: kind,
            count: items.len(),
        });
        raw_books.extend(items);
    }

    // 4. Inline pasted catalog text (CSV/JSON/NDJSON/magnets)
    if let Some(ref inline) = req.inline_catalog_text {
        let trimmed = inline.trim();
        if !trimmed.is_empty() {
            let (items, kind, mut inline_warnings) =
                ingest_catalog_str(trimmed, None, &default_collection)?;
            warnings.append(&mut inline_warnings);
            source_stats.push(PublishPreviewSourceStat {
                source_label: "Pasted Catalog / Magnets".to_owned(),
                source_kind: kind,
                count: items.len(),
            });
            raw_books.extend(items);
        }
    }

    // 5. Existing `.torrent` folders
    for raw_dir in &req.torrents_dirs {
        let trimmed = raw_dir.trim();
        if trimmed.is_empty() {
            continue;
        }
        let dir = Path::new(trimmed);
        if !dir.is_dir() {
            warnings.push(format!("Skipped missing torrents folder: {trimmed}"));
            continue;
        }
        let (items, mut t_warnings) = ingest_torrents_directory(dir, &default_collection)?;
        warnings.append(&mut t_warnings);
        source_stats.push(PublishPreviewSourceStat {
            source_label: dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| trimmed.to_owned()),
            source_kind: "torrents".to_owned(),
            count: items.len(),
        });
        raw_books.extend(items);
    }

    let before_dedup = raw_books.len();
    let books = deduplicate_ingested_books(raw_books);
    let duplicates_merged = before_dedup.saturating_sub(books.len());

    Ok(IngestedCollection {
        books,
        duplicates_merged,
        detected_calibre,
        source_stats,
        warnings,
    })
}

/// Builds a [`PublishPreview`] summary from an [`IngestedCollection`].
pub fn build_publish_preview(collection: &IngestedCollection) -> PublishPreview {
    let mut format_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut language_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut local_files_count = 0usize;

    for item in &collection.books {
        if item.local_file_path.is_some() {
            local_files_count += 1;
        }
        let fmt = if item.doc.format.trim().is_empty() {
            "unknown".to_owned()
        } else {
            item.doc.format.to_ascii_lowercase()
        };
        *format_counts.entry(fmt).or_insert(0) += 1;

        let lang = item
            .doc
            .language
            .as_deref()
            .and_then(normalize_language_code)
            .unwrap_or_else(|| "und".to_owned());
        *language_counts.entry(lang).or_insert(0) += 1;
    }

    let samples = collection
        .books
        .iter()
        .take(25)
        .map(|item| {
            let (has_p2p, has_web_seed) = inspect_retrieval_flags(&item.doc);
            PublishPreviewSample {
                title: item.doc.title.clone(),
                author: item.doc.author.clone(),
                format: item.doc.format.clone(),
                language: item.doc.language.clone(),
                year: item.doc.year,
                filesize: item.doc.filesize,
                has_p2p,
                has_web_seed,
            }
        })
        .collect();

    PublishPreview {
        total_documents: collection.books.len(),
        duplicates_merged: collection.duplicates_merged,
        detected_calibre: collection.detected_calibre,
        local_files_count,
        format_counts,
        language_counts,
        source_stats: collection.source_stats.clone(),
        samples,
        warnings: collection.warnings.clone(),
    }
}

/// Staged canonical `.rpk` solid packs, Tier 2 `GlobalAssetPool`, and pinned Stage A codec
/// artifacts produced by [`distill_ingested_books_to_rpk`] before static site assembly.
#[derive(Debug, Clone)]
pub struct DistilledRpkBundle {
    pub staging_dir: PathBuf,
    pub summary: RpkPublishSummary,
    pub warnings: Vec<String>,
}

/// Semantically deconstructs eligible local books in `collection` into canonical `.rbk` ASTs,
/// deduplicates Tier 2 figures/covers into `tier2_assets/`, optionally trains & pins a Stage A
/// `ZstdDict` dictionary, packs piece-aligned seekable `.rpk` solid packs + hybrid `.torrent`s
/// (with BEP 19 HTTP WebSeeds when `mirror_url` is set), and rewrites each distilled book's
/// [`CatalogDocument`] to point to its exact 1-piece `.rpk` slice (`ContainerType::RaivoPack`).
pub fn distill_ingested_books_to_rpk(
    collection: &mut IngestedCollection,
    req: &PublishShardRequest,
    slug: &str,
    mirror_url: Option<&str>,
    staging_dir: &Path,
) -> Result<Option<DistilledRpkBundle>, ReaderCoreError> {
    let piece_length = req.rpk_piece_size.unwrap_or(DEFAULT_RPK_PIECE_LENGTH);
    if piece_length < 16_384 || !piece_length.is_power_of_two() {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "rpk_piece_size must be a power of two >= 16384 bytes (e.g. 262144), got {piece_length}"
        )));
    }
    let max_books_per_frame = req.rpk_max_books_per_frame.unwrap_or(8).clamp(1, 64);
    let normalized_mirror = mirror_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned());

    if staging_dir.exists() {
        let _ = fs::remove_dir_all(staging_dir);
    }
    let packs_dir = staging_dir.join("packs");
    let codecs_dir = staging_dir.join("codecs");
    let tier2_dir = staging_dir.join("tier2_assets");
    fs::create_dir_all(&packs_dir)?;
    fs::create_dir_all(&codecs_dir)?;

    let mut asset_pool = GlobalAssetPool::open(&tier2_dir).map_err(|e| {
        ReaderCoreError::InvalidRequest(format!("open Tier 2 GlobalAssetPool failed: {e}"))
    })?;

    struct PreparedCanonical {
        book_idx: usize,
        book: CanonicalBook,
        rbk_bytes: Vec<u8>,
        rbk_sha256: String,
        source_bytes: u64,
    }

    let mut prepared: Vec<PreparedCanonical> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut scanned_vlm_ocr_count = 0usize;

    for (idx, item) in collection.books.iter().enumerate() {
        let Some(ref local_path) = item.local_file_path else {
            continue;
        };
        if !local_path.is_file() || !is_canonical_rpk_input(local_path) {
            continue;
        }
        let source_bytes = fs::metadata(local_path).map(|m| m.len()).unwrap_or(0);
        match ingest_book_file(local_path, None, Some(&item.doc.title)) {
            Ok(mut ingested_book) => {
                // Enrich canonical book metadata from publisher's Calibre/CSV/folder metadata when absent.
                if ingested_book.book.metadata.title.trim().is_empty()
                    && !item.doc.title.trim().is_empty()
                {
                    ingested_book.book.metadata.title = item.doc.title.clone();
                }
                if ingested_book.book.metadata.authors.is_empty() {
                    if let Some(ref auth) = item.doc.author {
                        if !auth.trim().is_empty() {
                            ingested_book.book.metadata.authors = vec![auth.clone()];
                        }
                    }
                }
                if ingested_book.book.metadata.language.is_none() {
                    ingested_book.book.metadata.language = item.doc.language.clone();
                }
                if ingested_book.book.metadata.year.is_none() {
                    ingested_book.book.metadata.year = item.doc.year;
                }
                if ingested_book.book.metadata.isbn13.is_none() {
                    ingested_book.book.metadata.isbn13 = item.doc.isbn13.clone();
                }
                if ingested_book.book.metadata.doi.is_none() {
                    ingested_book.book.metadata.doi = item.doc.doi.clone();
                }
                if item.doc.is_stem {
                    ingested_book.book.metadata.is_stem = true;
                    if ingested_book.book.metadata.domain.is_none() {
                        ingested_book.book.metadata.domain = Some("stem".to_owned());
                    }
                }
                let _ = ingested_book.book.finalize_edition_id();

                if ingested_book.book.provenance.needs_vlm_ocr {
                    scanned_vlm_ocr_count += 1;
                }

                // Store extracted Tier 2 images/figures/covers in GlobalAssetPool.
                for asset in &ingested_book.assets {
                    let _ = asset_pool.put_asset(asset);
                }
                // Also merge adjacent Tier 2 assets if input was a pre-compiled `.rbk`.
                merge_adjacent_publisher_tier2_assets(
                    local_path,
                    &ingested_book.book,
                    &mut asset_pool,
                );

                match encode_rbook(&ingested_book.book) {
                    Ok(rbk_bytes) => {
                        let rbk_sha256 = hex::encode(Sha256::digest(&rbk_bytes));
                        prepared.push(PreparedCanonical {
                            book_idx: idx,
                            book: ingested_book.book,
                            rbk_bytes,
                            rbk_sha256,
                            source_bytes: source_bytes.max(1),
                        });
                    }
                    Err(err) => {
                        warnings.push(format!(
                            "Could not encode canonical .rbk for '{}': {err}",
                            local_path.display()
                        ));
                    }
                }
            }
            Err(err) => {
                warnings.push(format!(
                    "Skipped .rpk distillation for '{}' (kept original format): {err}",
                    local_path.display()
                ));
            }
        }
    }

    if scanned_vlm_ocr_count > 0 {
        warnings.push(format!(
            "{scanned_vlm_ocr_count} PDF(s) appeared raster-scanned (`needs_vlm_ocr: true`); run `raivo-ocr-worker` first for maximum Tier 1 text compression."
        ));
    }

    if prepared.is_empty() {
        warnings.push(
            "Distill to .rpk was enabled, but no local canonical-supported books (.epub, .pdf, .fb2, .txt, .rbk) were found to pack."
                .to_owned(),
        );
        let _ = fs::remove_dir_all(staging_dir);
        return Ok(None);
    }

    asset_pool.flush().map_err(|e| {
        ReaderCoreError::InvalidRequest(format!("flush Tier 2 GlobalAssetPool failed: {e}"))
    })?;

    // Group canonical books by `(language, domain)` for high-locality solid packing.
    let mut buckets: BTreeMap<(String, String), Vec<PreparedCanonical>> = BTreeMap::new();
    for item in prepared {
        let lang = item
            .book
            .metadata
            .language
            .as_deref()
            .and_then(normalize_language_code)
            .unwrap_or_else(|| "und".to_owned());
        let dom = item
            .book
            .metadata
            .domain
            .as_deref()
            .map(sanitize_curator_slug)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if item.book.metadata.is_stem {
                    "stem".to_owned()
                } else {
                    "prose".to_owned()
                }
            });
        buckets.entry((lang, dom)).or_default().push(item);
    }

    let mut summary = RpkPublishSummary {
        piece_length,
        ..Default::default()
    };

    let multiple_buckets = buckets.len() > 1;

    for ((lang, domain), items) in buckets {
        let shard_name = format!("{slug}-{lang}-{domain}-0001");
        let pack_filename = format!("{shard_name}.rpk");
        let pack_path = packs_dir.join(&pack_filename);

        let mut sha_to_book_idx: HashMap<String, usize> = HashMap::new();
        let mut books_vec: Vec<CanonicalBook> = Vec::with_capacity(items.len());
        let mut raw_payloads: Vec<Vec<u8>> = Vec::with_capacity(items.len());
        let mut bucket_source_bytes = 0u64;
        let mut bucket_raw_rbk_bytes = 0u64;

        for item in items {
            sha_to_book_idx.insert(item.rbk_sha256, item.book_idx);
            bucket_source_bytes += item.source_bytes;
            bucket_raw_rbk_bytes += item.rbk_bytes.len() as u64;
            raw_payloads.push(item.rbk_bytes);
            books_vec.push(item.book);
        }

        // Train & pin Stage A immutable ZstdDict artifact when enabled and corpus is large enough.
        let mut external_dict: Option<ExternalCodecDict> = None;
        if req.rpk_use_zstd_dict {
            let payload_refs: Vec<&[u8]> = raw_payloads.iter().map(Vec::as_slice).collect();
            let target_dict_bytes = ((bucket_raw_rbk_bytes / 10) as usize).clamp(16_384, 114_688);
            let trained_opt = train_immutable_domain_dictionary(&payload_refs, target_dict_bytes)
                .or_else(|| train_domain_dictionary(&payload_refs, 32_768));

            if let Some(trained) = trained_opt {
                let codec_id = match req
                    .rpk_codec_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(custom) if !multiple_buckets => sanitize_codec_id(custom),
                    Some(custom) => format!("{}-{lang}-{domain}", sanitize_codec_id(custom)),
                    None => format!("raivo-dict-{lang}-{domain}-v1"),
                };
                let sha_filename = format!("{}.zdict", trained.sha256_hex);
                let id_filename = format!("{codec_id}.zdict");
                let sha_path = codecs_dir.join(&sha_filename);
                let id_path = codecs_dir.join(&id_filename);
                fs::write(&sha_path, &trained.bytes)?;
                if id_path != sha_path {
                    fs::write(&id_path, &trained.bytes)?;
                }

                let mut codec_mirrors = Vec::new();
                if let Some(ref m) = normalized_mirror {
                    codec_mirrors.push(format!("{m}/codecs/{id_filename}"));
                    codec_mirrors.push(format!("{m}/codecs/{sha_filename}"));
                }

                // Generate BEP 52 BitTorrent v2 torrent for the pinned codec artifact.
                let bt2_infohash = match create_torrent(
                    &id_path,
                    16_384,
                    true,
                    codec_mirrors.clone(),
                    format!("raivo-codec:{codec_id} sha256:{}", trained.sha256_hex),
                ) {
                    Ok(created) => {
                        let tpath = codecs_dir.join(format!("{codec_id}.zdict.v2.torrent"));
                        fs::write(&tpath, &created.torrent_bytes)?;
                        let raw_ih = normalize_bt2_hash(&created.v2_infohash)?;
                        format_bt2_uri(&raw_ih)
                    }
                    Err(err) => {
                        warnings.push(format!(
                            "Could not create BEP 52 torrent for codec '{codec_id}': {err}"
                        ));
                        format_bt2_uri(&trained.sha256)
                    }
                };

                let pin = CodecArtifactPin {
                    codec: CodecKind::ZstdDict,
                    codec_id: codec_id.clone(),
                    artifact_sha256: trained.sha256_hex.clone(),
                    bt2_infohash,
                    byte_len: trained.bytes.len() as u64,
                    language: lang.clone(),
                    domain: domain.clone(),
                    mirror_urls: codec_mirrors,
                    description: Some(format!(
                        "Stage A Zstd dictionary trained over {shard_name} ({} books)",
                        books_vec.len()
                    )),
                };
                let pin_path = codecs_dir.join(format!("{codec_id}.pin.json"));
                fs::write(&pin_path, serde_json::to_vec_pretty(&pin)?)?;

                if !summary
                    .pinned_codecs
                    .iter()
                    .any(|p| p.artifact_sha256 == pin.artifact_sha256)
                {
                    summary.pinned_codecs.push(pin);
                }

                external_dict = Some(ExternalCodecDict {
                    codec_id,
                    dict_bytes: trained.bytes,
                });
            } else {
                warnings.push(format!(
                    "Shard '{shard_name}' had too few bytes ({bucket_raw_rbk_bytes} B) to train a Stage A ZstdDict; packed with self-contained solid Zstd instead."
                ));
            }
        }

        let rpk_report = build_rpk_file(
            &pack_path,
            books_vec,
            &RpkBuildOptions {
                piece_length,
                max_books_per_frame,
                zstd_level: 6,
                use_zstd_dict: external_dict.is_some(),
                external_dict,
                external_neural: None,
                enable_edition_deltas: req.rpk_enable_edition_deltas,
                ..Default::default()
            },
        )
        .map_err(|e| {
            ReaderCoreError::InvalidRequest(format!("build .rpk pack '{shard_name}' failed: {e}"))
        })?;

        let web_seeds = normalized_mirror
            .as_ref()
            .map(|m| vec![format!("{m}/packs/{pack_filename}")])
            .unwrap_or_default();

        let created_torrent = create_torrent(
            &pack_path,
            piece_length as i32,
            false, // hybrid v1+v2 so both BEP 3 1-piece wire slicing and BEP 52 v2 work
            web_seeds.clone(),
            format!("Raivo Pack ({shard_name})"),
        )
        .map_err(|e| {
            ReaderCoreError::InvalidRequest(format!(
                "create .rpk torrent for '{shard_name}' failed: {e}"
            ))
        })?;

        let torrent_filename = format!("{pack_filename}.torrent");
        let torrent_path = packs_dir.join(&torrent_filename);
        fs::write(&torrent_path, &created_torrent.torrent_bytes)?;

        // Index exact piece-aligned frame offsets for every book inside the `.rpk`.
        let meta = TorrentMeta::from_bytes(&created_torrent.torrent_bytes).map_err(|e| {
            ReaderCoreError::InvalidRequest(format!("parse .rpk torrent meta failed: {e}"))
        })?;
        let (indexed_records, _index_summary) =
            index_torrent(&meta, Some(&packs_dir), &IndexOptions::default()).map_err(|e| {
                ReaderCoreError::InvalidRequest(format!("index .rpk pack '{shard_name}' failed: {e}"))
            })?;

        let pack_http_url = web_seeds.first().cloned();
        let pack_v2_btmh = if !created_torrent.v2_infohash.is_empty() {
            normalize_bt2_hash(&created_torrent.v2_infohash)
                .ok()
                .map(|b| format_bt2_uri(&b))
        } else {
            None
        };

        for rec in indexed_records {
            if let Some(ref rec_sha) = rec.file_sha256 {
                if let Some(&book_idx) = sha_to_book_idx.get(rec_sha) {
                    let entry = &mut collection.books[book_idx];
                    entry.doc.format = "rbk".to_owned();
                    entry.doc.file_sha256 = Some(rec_sha.clone());
                    entry.doc.file_md5 = rec.file_md5.clone();
                    entry.doc.bt2_merkle_root = rec.bt2_merkle_root.clone();
                    entry.doc.filesize = rec.uncompressed_length;
                    entry.doc.v1_infohash = rec.v1_infohash.clone();
                    entry.doc.v2_infohash =
                        pack_v2_btmh.clone().or_else(|| rec.v2_infohash.clone());
                    entry.doc.collection_name = Some(shard_name.clone());
                    if let Some(ref url) = pack_http_url {
                        entry.doc.oa_pdf_url = Some(url.clone());
                    }
                    entry.doc.retrieval_json = Some(serde_json::to_string(&rec)?);
                }
            }
        }

        summary.packs_built += 1;
        summary.books_packed += rpk_report.index.stats.book_count as usize;
        summary.edition_deltas_coded += rpk_report.index.stats.delta_book_count;
        summary.solid_frames_built += rpk_report.index.stats.frame_count;
        summary.total_source_bytes += bucket_source_bytes;
        summary.total_raw_rbk_bytes += bucket_raw_rbk_bytes;
        summary.total_final_rpk_bytes += rpk_report.index.stats.final_rpk_bytes;
        summary.pack_files.push(format!("packs/{pack_filename}"));
    }

    let pool_stats = asset_pool.stats();
    summary.tier2_unique_assets = pool_stats.unique_assets;
    summary.tier2_dedup_bytes_saved = pool_stats.dedup_bytes_saved;
    summary.compression_ratio = if summary.total_final_rpk_bytes > 0 {
        (summary.total_source_bytes as f64 / summary.total_final_rpk_bytes as f64 * 100.0).round()
            / 100.0
    } else {
        0.0
    };

    Ok(Some(DistilledRpkBundle {
        staging_dir: staging_dir.to_path_buf(),
        summary,
        warnings,
    }))
}

fn is_canonical_rpk_input(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.ends_with(".epub")
        || lower.ends_with(".pdf")
        || lower.ends_with(".fb2")
        || lower.ends_with(".fb2.zip")
        || lower.ends_with(".txt")
        || lower.ends_with(".md")
        || lower.ends_with(".markdown")
        || lower.ends_with(".rbk")
        || lower.ends_with(".rbook")
}

fn sanitize_codec_id(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    while out.contains("..") {
        out = out.replace("..", "-");
    }
    let clean: String = out
        .trim_matches(|c| c == '-' || c == '_' || c == '.')
        .chars()
        .take(64)
        .collect();
    if corpus_pack::is_safe_codec_id(&clean) {
        clean
    } else {
        "raivo-dict-v1".to_owned()
    }
}

fn merge_adjacent_publisher_tier2_assets(
    book_path: &Path,
    book: &CanonicalBook,
    dest_pool: &mut GlobalAssetPool,
) {
    if book.assets.is_empty() {
        return;
    }
    let mut candidate_dirs = Vec::new();
    if let Some(parent) = book_path.parent() {
        candidate_dirs.push(parent.join("tier2_assets"));
        if let Some(grandparent) = parent.parent() {
            candidate_dirs.push(grandparent.join("tier2_assets"));
        }
    }
    for pool_dir in candidate_dirs {
        if !GlobalAssetPool::has_pool(&pool_dir) {
            continue;
        }
        let Ok(src_pool) = GlobalAssetPool::open(&pool_dir) else {
            continue;
        };
        for meta in &book.assets {
            if let Ok(Some(blob)) = src_pool.get_asset(&meta.sha256) {
                let _ = dest_pool.put_asset(&ExtractedAsset {
                    meta: meta.clone(),
                    bytes: blob.bytes,
                });
            }
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), ReaderCoreError> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in WalkDir::new(src).follow_links(false) {
        let entry = entry.map_err(|e| ReaderCoreError::Io(std::io::Error::other(e.to_string())))?;
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(|e| ReaderCoreError::Io(std::io::Error::other(e.to_string())))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)?;
        } else if entry.file_type().is_file() {
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with(".sqlite-wal")
                    || name.ends_with(".sqlite-shm")
                    || name.ends_with(".sqlite-journal")
                    || name.ends_with(".tmp")
                {
                    continue;
                }
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Compiles `docs` into a 128 KiB `multilingual_v1` Tantivy shard, signs `root_manifest.json`
/// with `keypair`, strictly verifies it, exports `curator-pack.json`, and writes a complete
/// zero-CDN static site under `site_dir`.
#[allow(clippy::too_many_arguments)]
pub fn compile_sign_and_assemble_site(
    docs: &[CatalogDocument],
    keypair: &CuratorKeypair,
    curator_name: &str,
    description: Option<&str>,
    maintainer: Option<&str>,
    slug: &str,
    sequence: u64,
    trust_priority: u32,
    mirror_url: Option<&str>,
    nostr_relays: &[String],
    recommend_invites: &[String],
    build_torrent: bool,
    build_offline_sqlite: bool,
    site_dir: &Path,
) -> Result<AssembledSiteArtifact, ReaderCoreError> {
    compile_sign_and_assemble_site_with_rpk(
        docs,
        keypair,
        curator_name,
        description,
        maintainer,
        slug,
        sequence,
        trust_priority,
        mirror_url,
        nostr_relays,
        recommend_invites,
        build_torrent,
        build_offline_sqlite,
        site_dir,
        None,
    )
}

/// Variant of [`compile_sign_and_assemble_site`] that also packages a distilled
/// [`DistilledRpkBundle`] (`catalog/packs/*`, `catalog/codecs/*`, `catalog/tier2_assets/*`)
/// and cryptographically pins its Stage A/B codec artifacts inside `root_manifest.json`.
#[allow(clippy::too_many_arguments)]
pub fn compile_sign_and_assemble_site_with_rpk(
    docs: &[CatalogDocument],
    keypair: &CuratorKeypair,
    curator_name: &str,
    description: Option<&str>,
    maintainer: Option<&str>,
    slug: &str,
    sequence: u64,
    trust_priority: u32,
    mirror_url: Option<&str>,
    nostr_relays: &[String],
    recommend_invites: &[String],
    build_torrent: bool,
    build_offline_sqlite: bool,
    site_dir: &Path,
    rpk_bundle: Option<&DistilledRpkBundle>,
) -> Result<AssembledSiteArtifact, ReaderCoreError> {
    if docs.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "Cannot publish an empty shard: add at least one book, folder, catalog file, or torrent."
                .into(),
        ));
    }

    let clean_name = curator_name.trim();
    if clean_name.is_empty() {
        return Err(ReaderCoreError::InvalidRequest(
            "Curator / shard name cannot be empty.".into(),
        ));
    }

    let normalized_mirror = mirror_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned());

    // Build cleanly into a fresh staging directory, then install into site_dir/catalog
    let catalog_dir = site_dir.join("catalog");
    let staging_catalog = site_dir.join(".catalog_staging");
    if staging_catalog.exists() {
        let _ = fs::remove_dir_all(&staging_catalog);
    }
    fs::create_dir_all(&staging_catalog)?;

    let shard_id = format!("{slug}-seq{sequence}");
    let compiled = compile_tantivy_shard(
        docs,
        &staging_catalog,
        &ShardCompileOptions {
            shard_id,
            build_torrent,
            ..Default::default()
        },
    )
    .map_err(|e| ReaderCoreError::InvalidRequest(format!("shard compilation failed: {e}")))?;

    // Normalize compiled `<shard_id>.torrent` to canonical `catalog/shard.torrent`
    if let Some(ref src_torrent) = compiled.torrent_path {
        let canonical_torrent = staging_catalog.join("shard.torrent");
        if src_torrent != &canonical_torrent && src_torrent.is_file() {
            fs::rename(src_torrent, &canonical_torrent)?;
        }
    }

    // Copy optional distilled `.rpk` solid packs, Stage A/B codecs, and Tier 2 asset pool
    let mut codec_artifacts: Vec<CodecArtifactPin> = Vec::new();
    let rpk_summary = if let Some(bundle) = rpk_bundle {
        copy_dir_recursive(&bundle.staging_dir.join("packs"), &staging_catalog.join("packs"))?;
        copy_dir_recursive(&bundle.staging_dir.join("codecs"), &staging_catalog.join("codecs"))?;
        copy_dir_recursive(
            &bundle.staging_dir.join("tier2_assets"),
            &staging_catalog.join("tier2_assets"),
        )?;
        codec_artifacts = bundle.summary.pinned_codecs.clone();
        Some(bundle.summary.clone())
    } else {
        None
    };

    // Compute exact SHA-256 of index_manifest.json
    let index_manifest_bytes = fs::read(&compiled.manifest_path)?;
    let base_manifest_sha256 = hex::encode(Sha256::digest(&index_manifest_bytes));

    // Determine base_index_bt2 (real shard torrent v2 infohash if built, else deterministic placeholder)
    let shard_bt2_uri = if let Some(ref bt2_hex) = compiled.manifest.chunks_v2_infohash {
        let raw = normalize_bt2_hash(bt2_hex)?;
        Some(format_bt2_uri(&raw))
    } else {
        None
    };
    let manifest_base_bt2 = shard_bt2_uri.clone().unwrap_or_else(|| {
        let digest: [u8; 32] = Sha256::digest(&index_manifest_bytes).into();
        format_bt2_uri(&digest)
    });

    // Optional offline SQLite FTS5 + trained Zstandard dictionary bundle
    let mut offline_sqlite_rel: Option<String> = None;
    let mut offline_sqlite_bt2: Option<String> = None;
    if build_offline_sqlite {
        let offline_dir = staging_catalog.join("offline");
        let built = build_offline_sqlite_bundle(docs, &offline_dir, 3).map_err(|e| {
            ReaderCoreError::InvalidRequest(format!("offline SQLite build failed: {e}"))
        })?;
        let zst_dest = staging_catalog.join("offline_catalog.sqlite.zst");
        fs::copy(&built.compressed_path, &zst_dest)?;
        if let Some(ref dict_src) = built.dict_path {
            if dict_src.is_file() {
                fs::copy(dict_src, staging_catalog.join("catalog.zdict"))?;
            }
        }
        let zst_sha: [u8; 32] = Sha256::digest(fs::read(&zst_dest)?).into();
        offline_sqlite_bt2 = Some(format_bt2_uri(&zst_sha));
        offline_sqlite_rel = Some("offline_catalog.sqlite.zst".to_owned());
        let _ = fs::remove_dir_all(&offline_dir);
    }

    // Parse optional Web-of-Trust recommended peer curator invites
    let mut recommended_curators = Vec::new();
    for raw_uri in recommend_invites {
        let trimmed = raw_uri.trim();
        if trimmed.is_empty() {
            continue;
        }
        match parse_raivo_uri(trimmed)? {
            RaivoLink::Subscribe(inv) => {
                recommended_curators.push(RecommendedCurator {
                    alias: inv.alias,
                    governance: inv.governance,
                    description: inv.description,
                    suggested_priority: inv.trust_priority,
                    nostr_relays: inv.nostr_relays,
                    mirror_urls: inv.mirror_urls,
                    local_shard_dir: inv.local_shard_dir,
                });
            }
            RaivoLink::PackInline(_) | RaivoLink::PackUrl { .. } => {
                return Err(ReaderCoreError::InvalidRequest(format!(
                    "recommended invite must be a raivo://subscribe?... URI, got: {trimmed}"
                )));
            }
        }
    }

    // Bootstrap relays embedded inside the signed root manifest
    let mut bootstrap_relays: Vec<String> = Vec::new();
    if let Some(ref m) = normalized_mirror {
        bootstrap_relays.push(m.clone());
    }
    for r in nostr_relays {
        let trimmed = r.trim();
        if !trimmed.is_empty() && !bootstrap_relays.iter().any(|x| x == trimmed) {
            bootstrap_relays.push(trimmed.to_owned());
        }
    }

    let now = now_unix_secs();
    let payload = RootManifestPayload {
        schema_version: MANIFEST_SCHEMA_VERSION,
        curator_name: clean_name.to_owned(),
        curator_pubkey: keypair.pkarr_uri(),
        sequence,
        timestamp: now,
        base_index_bt2: manifest_base_bt2,
        base_manifest_sha256: base_manifest_sha256.clone(),
        delta_segments: Vec::new(),
        offline_sqlite_bt2,
        bootstrap_relays,
        recommended_curators,
        key_rotation: None,
        codec_artifacts,
    };

    let policy = GovernancePolicy::single_key(&keypair.public_key_bytes());
    let signed_manifest = SignedRootManifest::sign_new(payload, keypair)?;
    signed_manifest.verify(&policy, None)?;

    let root_manifest_staging = staging_catalog.join("root_manifest.json");
    signed_manifest.save_json(&root_manifest_staging)?;

    // Generate 1-click `raivo://subscribe?...` invite URI and shareable `curator-pack.json`
    let mirror_urls = normalized_mirror.clone().into_iter().collect::<Vec<_>>();
    let clean_nostr: Vec<String> = nostr_relays
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    let invite = CuratorInvite {
        alias: clean_name.to_owned(),
        governance: policy.clone(),
        description: description
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        trust_priority,
        dht_salt: BEP44_DEFAULT_SALT.to_owned(),
        nostr_relays: clean_nostr,
        mirror_urls: mirror_urls.clone(),
        local_shard_dir: None,
    };
    let invite_uri = invite.to_uri()?;

    let pack = CuratorPack {
        schema_version: CURATOR_PACK_SCHEMA_VERSION,
        pack_name: format!("{clean_name} Pack"),
        description: description
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        maintainer: maintainer
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        updated_at: Some(now),
        curators: vec![invite],
    };
    let pack_staging = staging_catalog.join("curator-pack.json");
    fs::write(&pack_staging, pack.to_json_pretty()?)?;

    // Promote staging -> site_dir/catalog cleanly
    if catalog_dir.exists() {
        fs::remove_dir_all(&catalog_dir)?;
    }
    fs::rename(&staging_catalog, &catalog_dir)?;

    // Write `.nojekyll` and static dark archival `index.html`
    fs::write(site_dir.join(".nojekyll"), "")?;

    let mut format_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut language_counts: BTreeMap<String, usize> = BTreeMap::new();
    for d in docs {
        let fmt = if d.format.trim().is_empty() {
            "other".to_owned()
        } else {
            d.format.to_ascii_lowercase()
        };
        *format_counts.entry(fmt).or_insert(0) += 1;
        let lang = d
            .language
            .as_deref()
            .and_then(normalize_language_code)
            .unwrap_or_else(|| "und".to_owned());
        *language_counts.entry(lang).or_insert(0) += 1;
    }

    let chunk_count = compiled.manifest.unique_chunks as usize;
    let total_index_bytes = compiled.manifest.total_index_bytes;
    let has_torrent = catalog_dir.join("shard.torrent").is_file();
    let has_offline_sqlite = offline_sqlite_rel
        .as_deref()
        .is_some_and(|rel| catalog_dir.join(rel).is_file());

    let display_mirror_base = normalized_mirror
        .as_deref()
        .unwrap_or("./catalog");

    let library_pin_command = if let Some(ref m) = normalized_mirror {
        format!(
            "library-pin --curator \"{}/curator-pack.json\" --disk-budget 50GB",
            m.trim_end_matches('/')
        )
    } else {
        format!("library-pin --curator \"{invite_uri}\" --disk-budget 50GB")
    };

    let html = render_curator_site_html(
        clean_name,
        description.map(str::trim).filter(|s| !s.is_empty()),
        maintainer.map(str::trim).filter(|s| !s.is_empty()),
        &keypair.pkarr_uri(),
        sequence,
        &base_manifest_sha256,
        &invite_uri,
        display_mirror_base,
        &library_pin_command,
        docs.len(),
        &format_counts,
        &language_counts,
        chunk_count,
        total_index_bytes,
        has_torrent,
        has_offline_sqlite,
        rpk_summary.as_ref(),
        now,
    );
    let index_html_path = site_dir.join("index.html");
    fs::write(&index_html_path, html)?;

    Ok(AssembledSiteArtifact {
        signed_manifest,
        policy,
        pkarr_uri: keypair.pkarr_uri(),
        invite_uri,
        base_manifest_sha256,
        shard_bt2_uri,
        chunk_count,
        total_index_bytes,
        site_dir: site_dir.to_path_buf(),
        catalog_dir: catalog_dir.clone(),
        index_html_path,
        root_manifest_path: catalog_dir.join("root_manifest.json"),
        pack_path: catalog_dir.join("curator-pack.json"),
        shard_torrent_path: has_torrent.then(|| catalog_dir.join("shard.torrent")),
        offline_sqlite_path: has_offline_sqlite
            .then(|| catalog_dir.join("offline_catalog.sqlite.zst")),
        library_pin_command,
        rpk_summary,
        published_at: now,
    })
}

/// Low-level output returned by [`compile_sign_and_assemble_site`].
#[derive(Debug, Clone)]
pub struct AssembledSiteArtifact {
    pub signed_manifest: SignedRootManifest,
    pub policy: GovernancePolicy,
    pub pkarr_uri: String,
    pub invite_uri: String,
    pub base_manifest_sha256: String,
    pub shard_bt2_uri: Option<String>,
    pub chunk_count: usize,
    pub total_index_bytes: u64,
    pub site_dir: PathBuf,
    pub catalog_dir: PathBuf,
    pub index_html_path: PathBuf,
    pub root_manifest_path: PathBuf,
    pub pack_path: PathBuf,
    pub shard_torrent_path: Option<PathBuf>,
    pub offline_sqlite_path: Option<PathBuf>,
    pub library_pin_command: String,
    pub rpk_summary: Option<RpkPublishSummary>,
    pub published_at: u64,
}

/// Default trust priority helper exposed for CLI & UI consistency.
pub fn default_publish_trust_priority() -> u32 {
    DEFAULT_PUBLISH_TRUST_PRIORITY
}

// ============================================================================
// Source Ingesters: Raivo Library, Calibre metadata.db, Book Folders,
// CSV / TSV / JSON / NDJSON / Parquet / Magnets, and `.torrent` folders
// ============================================================================

fn book_from_cached_entry(entry: &CachedBookEntry, collection: &str) -> IngestedBook {
    let mut retrieval = serde_json::Map::new();
    retrieval.insert("source_kind".to_owned(), Value::String("raivo_library".to_owned()));
    if let Some(ref btmh) = entry.v2_infohash {
        retrieval.insert("hot_v2_btmh".to_owned(), Value::String(btmh.clone()));
    }
    if let Some(ref root) = entry.bt2_merkle_root {
        retrieval.insert("bt2_merkle_root".to_owned(), Value::String(root.clone()));
    }
    let work_id = entry
        .work_cluster_id
        .clone()
        .unwrap_or_else(|| format!("sha256:{}", entry.file_sha256));
    IngestedBook {
        doc: CatalogDocument {
            work_cluster_id: work_id,
            title: entry.title.clone(),
            author: entry.author.clone(),
            isbn13: None,
            doi: None,
            format: normalize_format_hint(&entry.format, &entry.file_path),
            language: entry
                .language
                .as_deref()
                .and_then(normalize_language_code),
            year: entry.year,
            filesize: entry.size_bytes,
            is_stem: entry.format.eq_ignore_ascii_case("pdf"),
            demand_score: if entry.pinned_by_user { 200.0 } else { 100.0 },
            file_sha256: Some(entry.file_sha256.clone()),
            file_md5: None,
            bt2_merkle_root: entry.bt2_merkle_root.clone(),
            v1_infohash: None,
            v2_infohash: entry.v2_infohash.clone(),
            collection_name: Some(collection.to_owned()),
            oa_pdf_url: None,
            retrieval_json: Some(Value::Object(retrieval).to_string()),
        },
        local_file_path: entry.file_path.is_file().then(|| entry.file_path.clone()),
    }
}

fn ingest_books_directory(
    dir: &Path,
    collection: &str,
) -> Result<(Vec<IngestedBook>, bool, Vec<String>), ReaderCoreError> {
    let mut books = Vec::new();
    let mut warnings = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut is_calibre = false;

    let calibre_db = dir.join("metadata.db");
    if calibre_db.is_file() {
        match ingest_calibre_database(dir, &calibre_db, collection) {
            Ok((calibre_books, mut cal_warnings)) => {
                is_calibre = true;
                for b in &calibre_books {
                    if let Some(ref p) = b.local_file_path {
                        if let Ok(canon) = fs::canonicalize(p) {
                            seen_paths.insert(canon);
                        }
                    }
                }
                books.extend(calibre_books);
                warnings.append(&mut cal_warnings);
            }
            Err(e) => {
                warnings.push(format!(
                    "Found metadata.db in '{}' but could not read Calibre schema ({e}); falling back to folder scan.",
                    dir.display()
                ));
            }
        }
    }

    // Walk remaining loose book files inside `dir`
    for entry in WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with('.') {
                continue;
            }
        }
        let Some(fmt) = detect_supported_book_format(path) else {
            continue;
        };
        if let Ok(canon) = fs::canonicalize(path) {
            if seen_paths.contains(&canon) {
                continue;
            }
            seen_paths.insert(canon);
        }
        match ingest_single_local_book_file(path, &fmt, collection) {
            Ok(item) => books.push(item),
            Err(e) => warnings.push(format!("Skipped '{}': {e}", path.display())),
        }
    }

    Ok((books, is_calibre, warnings))
}

fn ingest_calibre_database(
    lib_dir: &Path,
    db_path: &Path,
    collection: &str,
) -> Result<(Vec<IngestedBook>, Vec<String>), ReaderCoreError> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("Calibre DB open error: {e}")))?;

    // Verify Calibre's core `books` and `data` tables exist
    let has_books: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='books'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let has_data: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='data'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_books || !has_data {
        return Err(ReaderCoreError::InvalidRequest(
            "SQLite database is missing Calibre 'books'/'data' tables".into(),
        ));
    }

    // Load author map (book_id -> joined authors)
    let mut authors_by_book: HashMap<i64, Vec<String>> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT bal.book, a.name \
         FROM books_authors_link bal \
         JOIN authors a ON a.id = bal.author \
         ORDER BY bal.id",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        {
            for (bid, name) in rows.flatten() {
                let clean = name.trim();
                if !clean.is_empty() {
                    authors_by_book.entry(bid).or_default().push(clean.to_owned());
                }
            }
        }
    }

    // Load language map (book_id -> normalized ISO code)
    let mut lang_by_book: HashMap<i64, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT bll.book, l.lang_code \
         FROM books_languages_link bll \
         JOIN languages l ON l.id = bll.lang_code \
         ORDER BY bll.item_order, bll.id",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        {
            for (bid, code) in rows.flatten() {
                if let Some(norm) = normalize_language_code(&code) {
                    lang_by_book.entry(bid).or_insert(norm);
                }
            }
        }
    }

    // Load ISBN / DOI identifiers map
    let mut isbn_by_book: HashMap<i64, String> = HashMap::new();
    let mut doi_by_book: HashMap<i64, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT book, type, val FROM identifiers") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (bid, kind, val) in rows.flatten() {
                match kind.trim().to_ascii_lowercase().as_str() {
                    "isbn" | "isbn13" | "isbn-13" => {
                        if let Some(norm) = normalize_isbn_str(&val) {
                            isbn_by_book.entry(bid).or_insert(norm);
                        }
                    }
                    "doi" => {
                        if let Some(norm) = normalize_doi_str(&val) {
                            doi_by_book.entry(bid).or_insert(norm);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let canon_lib_dir = fs::canonicalize(lib_dir)
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("Invalid Calibre directory: {e}")))?;

    let mut stmt = conn
        .prepare(
            "SELECT b.id, b.title, COALESCE(b.pubdate, ''), COALESCE(b.path, ''), \
                    d.format, d.name, COALESCE(d.uncompressed_size, 0) \
             FROM books b \
             JOIN data d ON d.book = b.id \
             ORDER BY b.id, d.id",
        )
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("Calibre query failed: {e}")))?;

    let mut books = Vec::new();
    let mut warnings = Vec::new();

    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("Calibre row error: {e}")))?;

    for row in rows.flatten() {
        let (bid, title, pubdate, rel_dir, raw_fmt, file_stem, db_size) = row;
        let fmt = normalize_format_hint(&raw_fmt, Path::new(""));
        if !is_supported_book_format_name(&fmt) {
            continue;
        }
        let file_path = match crate::library_import::resolve_calibre_book_path(
            &canon_lib_dir,
            &rel_dir,
            &file_stem,
            &raw_fmt,
        ) {
            Ok(opt) => opt,
            Err(reason) => {
                warnings.push(format!("Skipped unsafe Calibre path for '{title}': {reason}"));
                continue;
            }
        };

        let (sha256_hex, md5_hex, actual_size) = if let Some(ref p) = file_path {
            match hash_file_sha256_md5(p) {
                Ok(h) => (Some(h.0), Some(h.1), h.2),
                Err(e) => {
                    warnings.push(format!("Could not hash Calibre file '{}': {e}", p.display()));
                    (None, None, db_size.max(0) as u64)
                }
            }
        } else {
            (None, None, db_size.max(0) as u64)
        };

        let author = authors_by_book
            .get(&bid)
            .filter(|v| !v.is_empty())
            .map(|v| v.join(", "));
        let year = extract_year_from_str(&pubdate);
        let isbn13 = isbn_by_book.get(&bid).cloned();
        let doi = doi_by_book.get(&bid).cloned();
        let language = lang_by_book.get(&bid).cloned();

        let work_cluster_id = isbn13
            .as_ref()
            .map(|i| format!("isbn:{i}"))
            .or_else(|| doi.as_ref().map(|d| format!("doi:{d}")))
            .or_else(|| sha256_hex.as_ref().map(|s| format!("sha256:{s}")))
            .unwrap_or_else(|| format!("calibre:{bid}:{fmt}"));

        let retrieval_json = Some(
            json!({
                "source_kind": "calibre",
                "calibre_id": bid,
            })
            .to_string(),
        );

        let is_stem = fmt == "pdf" || doi.is_some();
        books.push(IngestedBook {
            doc: CatalogDocument {
                work_cluster_id,
                title: title.trim().to_owned(),
                author,
                isbn13,
                doi,
                format: fmt,
                language,
                year,
                filesize: actual_size,
                is_stem,
                demand_score: 100.0,
                file_sha256: sha256_hex,
                file_md5: md5_hex,
                bt2_merkle_root: None,
                v1_infohash: None,
                v2_infohash: None,
                collection_name: Some(collection.to_owned()),
                oa_pdf_url: None,
                retrieval_json,
            },
            local_file_path: file_path,
        });
    }

    Ok((books, warnings))
}

fn ingest_single_local_book_file(
    path: &Path,
    fmt: &str,
    collection: &str,
) -> Result<IngestedBook, ReaderCoreError> {
    let (sha256_hex, md5_hex, filesize) = hash_file_sha256_md5(path)?;

    let stem = strip_book_extension(path);
    let (fn_author, fn_title, fn_year) = parse_filename_metadata(&stem);

    let mut title = fn_title;
    let mut author = fn_author;
    let mut language: Option<String> = None;
    let mut year = fn_year;
    let mut isbn13: Option<String> = None;
    let mut doi: Option<String> = None;
    let mut is_stem = fmt == "pdf";

    if fmt == "epub" {
        if let Ok(parsed) = parse_epub_file(path) {
            if !parsed.title.trim().is_empty() && parsed.title != "Untitled EPUB" {
                title = parsed.title;
            }
            if parsed.author.is_some() {
                author = parsed.author;
            }
            language = parsed.language.as_deref().and_then(normalize_language_code);
        }
    } else if fmt == "fb2" || fmt == "fb2.zip" {
        if let Ok(parsed) = parse_fb2_file(path) {
            if !parsed.title.trim().is_empty() && parsed.title != "Untitled FictionBook" {
                title = parsed.title;
            }
            if parsed.author.is_some() {
                author = parsed.author;
            }
            language = parsed.language.as_deref().and_then(normalize_language_code);
        }
    } else if fmt == "rbk" || fmt == "rbook" {
        if let Ok(bytes) = fs::read(path) {
            if let Ok(book) = decode_rbook(&bytes) {
                if !book.metadata.title.trim().is_empty() {
                    title = book.metadata.title;
                }
                if !book.metadata.authors.is_empty() {
                    author = Some(book.metadata.authors.join(", "));
                }
                language = book
                    .metadata
                    .language
                    .as_deref()
                    .and_then(normalize_language_code);
                if book.metadata.year.is_some() {
                    year = book.metadata.year;
                }
                isbn13 = book.metadata.isbn13;
                doi = book.metadata.doi;
                is_stem = book.metadata.is_stem;
            }
        }
    }

    let retrieval_json = Some(
        json!({
            "source_kind": "local_folder",
            "filename": path.file_name().map(|n| n.to_string_lossy().into_owned()),
        })
        .to_string(),
    );

    Ok(IngestedBook {
        doc: CatalogDocument {
            work_cluster_id: format!("sha256:{sha256_hex}"),
            title,
            author,
            isbn13,
            doi,
            format: if fmt == "rbook" {
                "rbk".to_owned()
            } else {
                fmt.to_owned()
            },
            language,
            year,
            filesize,
            is_stem,
            demand_score: 100.0,
            file_sha256: Some(sha256_hex),
            file_md5: Some(md5_hex),
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some(collection.to_owned()),
            oa_pdf_url: None,
            retrieval_json,
        },
        local_file_path: Some(path.to_path_buf()),
    })
}

fn ingest_catalog_file(
    path: &Path,
    collection: &str,
) -> Result<(Vec<IngestedBook>, String, Vec<String>), ReaderCoreError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "parquet" {
        let docs = load_documents_from_parquet(path, None).map_err(|e| {
            ReaderCoreError::InvalidRequest(format!("Parquet load error '{}': {e}", path.display()))
        })?;
        let books = docs
            .into_iter()
            .map(|doc| IngestedBook {
                doc,
                local_file_path: None,
            })
            .collect();
        return Ok((books, "parquet".to_owned(), Vec::new()));
    }

    let meta = fs::metadata(path)?;
    if meta.len() as usize > MAX_PUBLISHER_FILE_BYTES {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "Catalog file '{}' exceeds 64 MiB limit.",
            path.display()
        )));
    }
    let raw = fs::read_to_string(path)?;
    ingest_catalog_str(&raw, Some(&ext), collection)
}

/// Parses CSV/TSV, JSON, NDJSON, or magnet/swarm tracker text into [`IngestedBook`] entries.
pub fn ingest_catalog_str(
    raw: &str,
    ext_hint: Option<&str>,
    collection: &str,
) -> Result<(Vec<IngestedBook>, String, Vec<String>), ReaderCoreError> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Ok((Vec::new(), "empty".to_owned(), Vec::new()));
    }

    // 1. JSON array or wrapper object
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(items) = try_parse_bibliographic_json(&val, collection) {
                if !items.is_empty() {
                    return Ok((items, "json".to_owned(), Vec::new()));
                }
            }
        }
        // Try NDJSON bibliographic records line-by-line
        let ndjson_items = try_parse_bibliographic_ndjson(trimmed, collection);
        if !ndjson_items.is_empty() {
            return Ok((ndjson_items, "ndjson".to_owned(), Vec::new()));
        }
    }

    // 2. CSV / TSV bibliographic table (checks header row for `title` / `book_title`)
    let looks_tabular = matches!(ext_hint, Some("csv" | "tsv"))
        || trimmed
            .lines()
            .next()
            .is_some_and(looks_like_bibliographic_header);
    if looks_tabular {
        let (items, warnings) = parse_bibliographic_delimited(trimmed, ext_hint, collection);
        if !items.is_empty() {
            let kind = if ext_hint == Some("tsv") {
                "tsv"
            } else {
                "csv"
            };
            return Ok((items, kind.to_owned(), warnings));
        }
    }

    // 3. Universal Swarm Tracker / Magnet / Infohash list fallback
    match parse_swarm_tracker_bytes(trimmed.as_bytes(), ext_hint) {
        Ok(entries) if !entries.is_empty() => {
            let books = entries
                .iter()
                .map(|e| book_from_swarm_entry(e, collection))
                .collect();
            Ok((books, "swarm_tracker".to_owned(), Vec::new()))
        }
        Ok(_) => Ok((
            Vec::new(),
            "unknown".to_owned(),
            vec!["No catalog entries or magnets could be parsed from input.".to_owned()],
        )),
        Err(e) => Err(ReaderCoreError::InvalidRequest(format!(
            "Failed to parse catalog input as CSV, JSON, NDJSON, or magnet/swarm tracker feed: {e}"
        ))),
    }
}

fn ingest_torrents_directory(
    dir: &Path,
    collection: &str,
) -> Result<(Vec<IngestedBook>, Vec<String>), ReaderCoreError> {
    let mut books = Vec::new();
    let mut warnings = Vec::new();

    for entry in WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_none_or(|e| !e.eq_ignore_ascii_case("torrent"))
        {
            continue;
        }
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                warnings.push(format!("Could not read '{}': {e}", path.display()));
                continue;
            }
        };
        let meta = match TorrentMeta::from_bytes(&bytes) {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!("Skipped invalid torrent '{}': {e}", path.display()));
                continue;
            }
        };
        let (trackers, web_seeds) = extract_torrent_trackers_and_webseeds(&bytes);

        let v1_hex = meta.v1_infohash_hex();
        let v2_hex = meta.v2_infohash_hex();
        let total_size: u64 = meta.real_files().map(|f| f.length).sum();

        // Infer dominant book format from files inside the torrent
        let fmt = meta
            .real_files()
            .find_map(|f| detect_supported_book_format(Path::new(&f.path)))
            .or_else(|| detect_supported_book_format(Path::new(&meta.name)))
            .unwrap_or_else(|| "epub".to_owned());

        let (author, title, year) = parse_filename_metadata(&strip_extension_str(&meta.name));

        let mut retrieval = serde_json::Map::new();
        retrieval.insert("source_kind".to_owned(), Value::String("torrent_file".to_owned()));
        if let Some(ref v2) = v2_hex {
            retrieval.insert("hot_v2_btmh".to_owned(), Value::String(v2.clone()));
            retrieval.insert("v2_infohash".to_owned(), Value::String(v2.clone()));
        }
        if let Some(ref v1) = v1_hex {
            retrieval.insert("v1_infohash".to_owned(), Value::String(v1.clone()));
        }
        if !trackers.is_empty() {
            retrieval.insert(
                "trackers".to_owned(),
                Value::Array(trackers.into_iter().map(Value::String).collect()),
            );
        }
        let first_web_seed = web_seeds.first().cloned();
        if !web_seeds.is_empty() {
            retrieval.insert(
                "web_seeds".to_owned(),
                Value::Array(web_seeds.into_iter().map(Value::String).collect()),
            );
        }
        let primary_id = v2_hex
            .as_ref()
            .map(|h| format!("bt2:{h}"))
            .or_else(|| v1_hex.as_ref().map(|h| format!("bt1:{h}")))
            .unwrap_or_else(|| format!("torrent:{}", sanitize_curator_slug(&meta.name)));

        books.push(IngestedBook {
            doc: CatalogDocument {
                work_cluster_id: primary_id,
                title,
                author,
                isbn13: None,
                doi: None,
                format: fmt.clone(),
                language: None,
                year,
                filesize: total_size,
                is_stem: fmt == "pdf",
                demand_score: 100.0,
                file_sha256: None,
                file_md5: None,
                bt2_merkle_root: None,
                v1_infohash: v1_hex,
                v2_infohash: v2_hex,
                collection_name: Some(collection.to_owned()),
                oa_pdf_url: first_web_seed,
                retrieval_json: Some(Value::Object(retrieval).to_string()),
            },
            local_file_path: None,
        });
    }

    Ok((books, warnings))
}

fn extract_torrent_trackers_and_webseeds(raw: &[u8]) -> (Vec<String>, Vec<String>) {
    let mut trackers = Vec::new();
    let mut web_seeds = Vec::new();
    let Ok(root) = parse_bencode(raw) else {
        return (trackers, web_seeds);
    };
    let mut seen_tr = HashSet::new();
    if let Some(s) = root.dict_get(b"announce").and_then(|n| n.as_str()) {
        let t = s.trim();
        if !t.is_empty() && seen_tr.insert(t.to_owned()) {
            trackers.push(t.to_owned());
        }
    }
    if let Some(tiers) = root.dict_get(b"announce-list").and_then(|n| n.as_list()) {
        for tier in tiers {
            if let Some(urls) = tier.as_list() {
                for u in urls {
                    if let Some(s) = u.as_str() {
                        let t = s.trim();
                        if !t.is_empty() && seen_tr.insert(t.to_owned()) {
                            trackers.push(t.to_owned());
                        }
                    }
                }
            }
        }
    }
    let mut seen_ws = HashSet::new();
    if let Some(ws_node) = root.dict_get(b"url-list") {
        if let Some(s) = ws_node.as_str() {
            let w = s.trim();
            if (w.starts_with("http://") || w.starts_with("https://"))
                && seen_ws.insert(w.to_owned())
            {
                web_seeds.push(w.to_owned());
            }
        } else if let Some(list) = ws_node.as_list() {
            for u in list {
                if let Some(s) = u.as_str() {
                    let w = s.trim();
                    if (w.starts_with("http://") || w.starts_with("https://"))
                        && seen_ws.insert(w.to_owned())
                    {
                        web_seeds.push(w.to_owned());
                    }
                }
            }
        }
    }
    (trackers, web_seeds)
}

fn try_parse_bibliographic_json(val: &Value, collection: &str) -> Option<Vec<IngestedBook>> {
    let arr: &[Value] = match val {
        Value::Array(a) => a,
        Value::Object(map) => {
            let mut found = None;
            for key in ["books", "works", "documents", "records", "items", "catalog"] {
                if let Some(Value::Array(a)) = map.get(key) {
                    found = Some(a.as_slice());
                    break;
                }
            }
            found?
        }
        _ => return None,
    };

    let mut books = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if let Some(book) = json_object_to_ingested_book(obj, collection) {
            books.push(book);
        }
    }
    if books.is_empty() {
        None
    } else {
        Some(books)
    }
}

fn try_parse_bibliographic_ndjson(raw: &str, collection: &str) -> Vec<IngestedBook> {
    let mut books = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if !t.starts_with('{') {
            continue;
        }
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(t) {
            if let Some(book) = json_object_to_ingested_book(&obj, collection) {
                books.push(book);
            }
        }
    }
    books
}

fn json_object_to_ingested_book(
    obj: &serde_json::Map<String, Value>,
    default_collection: &str,
) -> Option<IngestedBook> {
    // Only treat as bibliographic record when it carries a `title` (or `book_title`) field
    let title = json_str(obj, &["title", "book_title"])?;
    let mut row: HashMap<String, String> = HashMap::new();
    row.insert("title".to_owned(), title);

    for (k, v) in obj {
        let key = k.trim().to_ascii_lowercase();
        match v {
            Value::String(s) => {
                if !s.trim().is_empty() {
                    row.insert(key, s.trim().to_owned());
                }
            }
            Value::Number(n) => {
                row.insert(key, n.to_string());
            }
            Value::Bool(b) => {
                row.insert(key, b.to_string());
            }
            Value::Array(arr) => {
                let joined: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(|s| s.trim().to_owned()))
                    .filter(|s| !s.is_empty())
                    .collect();
                if !joined.is_empty() {
                    row.insert(key, joined.join("|"));
                }
            }
            _ => {}
        }
    }
    row_map_to_ingested_book(&row, default_collection)
}

fn json_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(Value::String(s)) = obj.get(*k) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn looks_like_bibliographic_header(first_line: &str) -> bool {
    let low = first_line.to_ascii_lowercase();
    (low.contains(',') || low.contains('\t'))
        && (low.contains("title") || low.contains("book_title"))
}

fn parse_bibliographic_delimited(
    raw: &str,
    ext_hint: Option<&str>,
    default_collection: &str,
) -> (Vec<IngestedBook>, Vec<String>) {
    let first_line = raw.lines().next().unwrap_or("");
    let delimiter = if ext_hint == Some("tsv")
        || (first_line.contains('\t') && !first_line.contains(','))
    {
        '\t'
    } else {
        ','
    };

    let records = parse_rfc4180_records(raw, delimiter);
    if records.len() < 2 {
        return (Vec::new(), Vec::new());
    }
    let headers: Vec<String> = records[0]
        .iter()
        .map(|h| h.trim().trim_start_matches('\u{feff}').to_ascii_lowercase())
        .collect();
    if !headers.iter().any(|h| h == "title" || h == "book_title") {
        return (Vec::new(), Vec::new());
    }

    let mut books = Vec::new();
    let mut warnings = Vec::new();
    for (idx, cols) in records.iter().skip(1).enumerate() {
        if cols.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let mut map = HashMap::new();
        for (i, h) in headers.iter().enumerate() {
            if let Some(val) = cols.get(i) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    map.insert(h.clone(), trimmed.to_owned());
                }
            }
        }
        match row_map_to_ingested_book(&map, default_collection) {
            Some(book) => books.push(book),
            None => warnings.push(format!(
                "Skipped CSV row {} (missing title).",
                idx + 2
            )),
        }
    }
    (books, warnings)
}

fn row_map_to_ingested_book(
    row: &HashMap<String, String>,
    default_collection: &str,
) -> Option<IngestedBook> {
    let title = first_field(row, &["title", "book_title", "name"])?;
    let author = first_field(row, &["author", "authors", "creator"]);
    let year = first_field(row, &["year", "pub_year", "publication_year", "date"])
        .and_then(|s| extract_year_from_str(&s));
    let language = first_field(row, &["language", "lang"])
        .and_then(|s| normalize_language_code(&s));
    let isbn13 = first_field(row, &["isbn13", "isbn", "isbn_13", "isbn-13"])
        .and_then(|s| normalize_isbn_str(&s));
    let doi = first_field(row, &["doi"]).and_then(|s| normalize_doi_str(&s));
    let filesize = first_field(row, &["filesize", "size_bytes", "size", "bytes"])
        .and_then(|s| parse_size_bytes(&s))
        .unwrap_or(0);
    let file_sha256 = first_field(row, &["file_sha256", "sha256"])
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let file_md5 = first_field(row, &["file_md5", "md5"])
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()));

    let mut bt_v2 = first_field(row, &["bt_v2", "infohash_v2", "btmh", "hot_v2_btmh"])
        .and_then(|s| normalize_hex_hash(&s, 64));
    let mut bt_v1 = first_field(row, &["bt_v1", "infohash_v1", "btih"])
        .and_then(|s| normalize_hex_hash(&s, 40));

    let mut web_seeds: Vec<String> = Vec::new();
    for key in ["url", "download_url", "web_seed", "web_seeds", "mirror_url"] {
        if let Some(v) = row.get(key) {
            for part in v.split(['|', ';']) {
                let u = part.trim();
                if (u.starts_with("http://") || u.starts_with("https://"))
                    && !web_seeds.iter().any(|x| x == u)
                {
                    web_seeds.push(u.to_owned());
                }
            }
        }
    }

    let mut trackers: Vec<String> = Vec::new();
    for key in ["trackers", "tracker"] {
        if let Some(v) = row.get(key) {
            for part in v.split(['|', ';']) {
                let t = part.trim();
                if !t.is_empty() && !trackers.iter().any(|x| x == t) {
                    trackers.push(t.to_owned());
                }
            }
        }
    }

    let magnet_raw = first_field(row, &["magnet", "magnet_uri"]);
    if let Some(ref mag) = magnet_raw {
        if let Ok(parsed) = parse_swarm_tracker_bytes(mag.as_bytes(), None) {
            if let Some(first) = parsed.first() {
                if bt_v2.is_none() {
                    bt_v2 = first.infohash_v2.clone();
                }
                if bt_v1.is_none() {
                    bt_v1 = first.infohash_v1.clone();
                }
                for tr in &first.trackers {
                    if !trackers.iter().any(|x| x == tr) {
                        trackers.push(tr.clone());
                    }
                }
                for ws in &first.web_seeds {
                    if !web_seeds.iter().any(|x| x == ws) {
                        web_seeds.push(ws.clone());
                    }
                }
            }
        }
    }

    let format = first_field(row, &["format", "ext", "extension", "file_format"])
        .map(|s| normalize_format_hint(&s, Path::new("")))
        .or_else(|| {
            web_seeds
                .first()
                .and_then(|u| detect_supported_book_format(Path::new(u.split('?').next().unwrap_or(u))))
        })
        .unwrap_or_else(|| "epub".to_owned());

    let is_stem = first_field(row, &["is_stem", "stem"])
        .map(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "y"))
        .unwrap_or_else(|| format == "pdf" || doi.is_some());

    let demand_score = first_field(row, &["demand_score", "popularity", "downloads"])
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(100.0);

    let collection = first_field(row, &["collection", "source", "group"])
        .unwrap_or_else(|| default_collection.to_owned());

    let first_web_seed = web_seeds.first().cloned();
    let mut retrieval = serde_json::Map::new();
    if let Some(ref v2) = bt_v2 {
        retrieval.insert("hot_v2_btmh".to_owned(), Value::String(v2.clone()));
        retrieval.insert("v2_infohash".to_owned(), Value::String(v2.clone()));
    }
    if let Some(ref v1) = bt_v1 {
        retrieval.insert("v1_infohash".to_owned(), Value::String(v1.clone()));
    }
    if let Some(ref mag) = magnet_raw {
        retrieval.insert("magnet_uri".to_owned(), Value::String(mag.clone()));
    }
    if !web_seeds.is_empty() {
        retrieval.insert(
            "web_seeds".to_owned(),
            Value::Array(web_seeds.into_iter().map(Value::String).collect()),
        );
    }
    if !trackers.is_empty() {
        retrieval.insert(
            "trackers".to_owned(),
            Value::Array(trackers.into_iter().map(Value::String).collect()),
        );
    }

    let work_cluster_id = first_field(row, &["work_cluster_id", "work_id", "id"])
        .or_else(|| isbn13.as_ref().map(|i| format!("isbn:{i}")))
        .or_else(|| doi.as_ref().map(|d| format!("doi:{d}")))
        .or_else(|| file_sha256.as_ref().map(|s| format!("sha256:{s}")))
        .or_else(|| bt_v2.as_ref().map(|h| format!("bt2:{h}")))
        .or_else(|| bt_v1.as_ref().map(|h| format!("bt1:{h}")))
        .unwrap_or_else(|| {
            let mut hasher = Sha256::new();
            hasher.update(title.to_ascii_lowercase().as_bytes());
            hasher.update(b"|");
            if let Some(ref a) = author {
                hasher.update(a.to_ascii_lowercase().as_bytes());
            }
            hasher.update(b"|");
            hasher.update(format.as_bytes());
            format!("work:{}", &hex::encode(hasher.finalize())[..16])
        });

    let retrieval_json = if retrieval.is_empty() {
        None
    } else {
        Some(Value::Object(retrieval).to_string())
    };

    Some(IngestedBook {
        doc: CatalogDocument {
            work_cluster_id,
            title,
            author,
            isbn13,
            doi,
            format,
            language,
            year,
            filesize,
            is_stem,
            demand_score,
            file_sha256,
            file_md5,
            bt2_merkle_root: None,
            v1_infohash: bt_v1,
            v2_infohash: bt_v2,
            collection_name: Some(collection),
            oa_pdf_url: first_web_seed,
            retrieval_json,
        },
        local_file_path: None,
    })
}

fn book_from_swarm_entry(entry: &SwarmTrackerEntry, collection: &str) -> IngestedBook {
    let fmt = detect_supported_book_format(Path::new(&entry.name))
        .unwrap_or_else(|| "epub".to_owned());
    let (author, title, year) = parse_filename_metadata(&strip_extension_str(&entry.name));

    let col_name = entry
        .group
        .clone()
        .unwrap_or_else(|| collection.to_owned());
    let mut retrieval = serde_json::Map::new();
    if let Some(ref v2) = entry.infohash_v2 {
        retrieval.insert("hot_v2_btmh".to_owned(), Value::String(v2.clone()));
        retrieval.insert("v2_infohash".to_owned(), Value::String(v2.clone()));
    }
    if let Some(ref v1) = entry.infohash_v1 {
        retrieval.insert("v1_infohash".to_owned(), Value::String(v1.clone()));
    }
    if let Some(mag) = entry.build_magnet_uri() {
        retrieval.insert("magnet_uri".to_owned(), Value::String(mag));
    }
    if !entry.trackers.is_empty() {
        retrieval.insert(
            "trackers".to_owned(),
            Value::Array(entry.trackers.iter().cloned().map(Value::String).collect()),
        );
    }
    if !entry.web_seeds.is_empty() {
        retrieval.insert(
            "web_seeds".to_owned(),
            Value::Array(entry.web_seeds.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(seeds) = entry.seeders {
        retrieval.insert("seeders".to_owned(), Value::from(seeds));
    }

    let work_id = entry
        .dedup_key()
        .map(|k| format!("bt:{k}"))
        .unwrap_or_else(|| format!("swarm:{}", sanitize_curator_slug(&entry.name)));

    IngestedBook {
        doc: CatalogDocument {
            work_cluster_id: work_id,
            title,
            author,
            isbn13: None,
            doi: None,
            format: fmt.clone(),
            language: None,
            year,
            filesize: entry.size_bytes,
            is_stem: fmt == "pdf",
            demand_score: entry.seeders.map(f64::from).unwrap_or(50.0),
            file_sha256: None,
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: entry.infohash_v1.clone(),
            v2_infohash: entry.infohash_v2.clone(),
            collection_name: Some(col_name),
            oa_pdf_url: entry.web_seeds.first().cloned(),
            retrieval_json: if retrieval.is_empty() {
                None
            } else {
                Some(Value::Object(retrieval).to_string())
            },
        },
        local_file_path: None,
    }
}

fn deduplicate_ingested_books(items: Vec<IngestedBook>) -> Vec<IngestedBook> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, IngestedBook> = HashMap::new();

    for item in items {
        let key = ingested_dedup_key(&item.doc);
        if let Some(existing) = by_key.get_mut(&key) {
            merge_ingested_books(existing, item);
        } else {
            order.push(key.clone());
            by_key.insert(key, item);
        }
    }

    order
        .into_iter()
        .filter_map(|k| by_key.remove(&k))
        .collect()
}

fn ingested_dedup_key(doc: &CatalogDocument) -> String {
    if let Some(ref sha) = doc.file_sha256 {
        let clean = sha.trim().to_ascii_lowercase();
        if clean.len() == 64 {
            return format!("sha256:{clean}");
        }
    }
    if let Some(ref v2) = doc.v2_infohash {
        let clean = v2.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            return format!("bt2:{clean}");
        }
    }
    if let Some(ref v1) = doc.v1_infohash {
        let clean = v1.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            return format!("bt1:{clean}");
        }
    }
    format!(
        "meta:{}|{}|{}",
        doc.title.trim().to_ascii_lowercase(),
        doc.author
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase(),
        doc.format.trim().to_ascii_lowercase()
    )
}

fn merge_ingested_books(dst: &mut IngestedBook, src: IngestedBook) {
    if dst.doc.author.is_none() {
        dst.doc.author = src.doc.author;
    }
    if dst.doc.isbn13.is_none() {
        dst.doc.isbn13 = src.doc.isbn13;
    }
    if dst.doc.doi.is_none() {
        dst.doc.doi = src.doc.doi;
    }
    if dst.doc.language.is_none() {
        dst.doc.language = src.doc.language;
    }
    if dst.doc.year.is_none() {
        dst.doc.year = src.doc.year;
    }
    if dst.doc.filesize == 0 {
        dst.doc.filesize = src.doc.filesize;
    }
    if dst.doc.file_sha256.is_none() {
        dst.doc.file_sha256 = src.doc.file_sha256;
    }
    if dst.doc.file_md5.is_none() {
        dst.doc.file_md5 = src.doc.file_md5;
    }
    if dst.doc.bt2_merkle_root.is_none() {
        dst.doc.bt2_merkle_root = src.doc.bt2_merkle_root;
    }
    if dst.doc.v1_infohash.is_none() {
        dst.doc.v1_infohash = src.doc.v1_infohash;
    }
    if dst.doc.v2_infohash.is_none() {
        dst.doc.v2_infohash = src.doc.v2_infohash;
    }
    if dst.doc.oa_pdf_url.is_none() {
        dst.doc.oa_pdf_url = src.doc.oa_pdf_url;
    }
    if dst.local_file_path.is_none() {
        dst.local_file_path = src.local_file_path;
    }
    dst.doc.demand_score = dst.doc.demand_score.max(src.doc.demand_score);

    // Merge retrieval_json web_seeds, trackers, and infohashes
    match (&dst.doc.retrieval_json, &src.doc.retrieval_json) {
        (Some(d_str), Some(s_str)) => {
            if let (Ok(Value::Object(mut dst_map)), Ok(Value::Object(src_map))) = (
                serde_json::from_str::<Value>(d_str),
                serde_json::from_str::<Value>(s_str),
            ) {
                for key in ["hot_v2_btmh", "v2_infohash", "v1_infohash", "magnet_uri", "bt2_merkle_root"] {
                    if !dst_map.contains_key(key) {
                        if let Some(v) = src_map.get(key) {
                            dst_map.insert(key.to_owned(), v.clone());
                        }
                    }
                }
                for arr_key in ["web_seeds", "trackers"] {
                    if let Some(Value::Array(src_arr)) = src_map.get(arr_key) {
                        let mut merged: Vec<String> = dst_map
                            .get(arr_key)
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                        for item in src_arr {
                            if let Some(s) = item.as_str() {
                                if !merged.iter().any(|x| x == s) {
                                    merged.push(s.to_owned());
                                }
                            }
                        }
                        if !merged.is_empty() {
                            dst_map.insert(
                                arr_key.to_owned(),
                                Value::Array(merged.into_iter().map(Value::String).collect()),
                            );
                        }
                    }
                }
                dst.doc.retrieval_json = Some(Value::Object(dst_map).to_string());
            }
        }
        (None, Some(s_str)) => {
            dst.doc.retrieval_json = Some(s_str.clone());
        }
        _ => {}
    }
}

// ============================================================================
// Pure-Rust Helpers (RFC 4180 CSV, ISBN/DOI normalization, hashing, HTML)
// ============================================================================

fn parse_rfc4180_records(input: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else if ch == '"' && field.is_empty() {
            in_quotes = true;
        } else if ch == delimiter {
            current_row.push(std::mem::take(&mut field));
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            current_row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut current_row));
        } else if ch == '\n' {
            current_row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut current_row));
        } else {
            field.push(ch);
        }
    }
    if !field.is_empty() || !current_row.is_empty() {
        current_row.push(field);
        rows.push(current_row);
    }
    rows
}

fn first_field(row: &HashMap<String, String>, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(v) = row.get(*k) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn detect_supported_book_format(path: &Path) -> Option<String> {
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    if lower.ends_with(".fb2.zip") {
        return Some("fb2.zip".to_owned());
    }
    let ext = Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())?;
    if is_supported_book_format_name(ext) {
        Some(ext.to_owned())
    } else {
        None
    }
}

fn is_supported_book_format_name(ext: &str) -> bool {
    matches!(
        ext,
        "epub"
            | "pdf"
            | "fb2"
            | "fb2.zip"
            | "cbz"
            | "cbr"
            | "djvu"
            | "mobi"
            | "azw3"
            | "txt"
            | "md"
            | "rbk"
            | "rbook"
    )
}

fn strip_book_extension(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    strip_extension_str(&name)
}

fn strip_extension_str(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".fb2.zip") {
        return name[..name.len() - 8].to_owned();
    }
    for ext in [
        ".epub", ".pdf", ".fb2", ".cbz", ".cbr", ".djvu", ".mobi", ".azw3", ".txt", ".md",
        ".torrent", ".zip", ".tar",
    ] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return name[..name.len() - ext.len()].to_owned();
        }
    }
    name.to_owned()
}

fn parse_filename_metadata(stem: &str) -> (Option<String>, String, Option<i64>) {
    let clean = stem.replace('_', " ");
    let year = extract_year_from_str(&clean);
    // Strip trailing "(YYYY)" or "[YYYY]" from display title
    let without_year = if let Some(y) = year {
        let p1 = format!("({y})");
        let p2 = format!("[{y}]");
        clean
            .replace(&p1, "")
            .replace(&p2, "")
            .trim()
            .to_owned()
    } else {
        clean.trim().to_owned()
    };

    if let Some((left, right)) = without_year.split_once(" - ") {
        let a = left.trim();
        let t = right.trim();
        if !a.is_empty() && !t.is_empty() {
            return (Some(a.to_owned()), t.to_owned(), year);
        }
    }
    let title = if without_year.is_empty() {
        stem.trim().to_owned()
    } else {
        without_year
    };
    (None, title, year)
}

fn extract_year_from_str(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    for i in 0..=bytes.len() - 4 {
        if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit()) {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let after_ok = i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit();
            if before_ok && after_ok {
                if let Ok(y) = s[i..i + 4].parse::<i64>() {
                    if (1400..=2100).contains(&y) {
                        return Some(y);
                    }
                }
            }
        }
    }
    None
}

fn normalize_isbn_str(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, 'x' | 'X'))
        .collect();
    if cleaned.len() == 13 && cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return Some(cleaned);
    }
    // Convert ISBN-10 -> ISBN-13 cleanly
    if cleaned.is_ascii() && cleaned.len() == 10 && cleaned.as_bytes()[..9].iter().all(|b| b.is_ascii_digit()) {
        let prefix = format!("978{}", &cleaned[..9]);
        let mut sum = 0u32;
        for (i, b) in prefix.bytes().enumerate() {
            let d = (b - b'0') as u32;
            sum += if i % 2 == 0 { d } else { d * 3 };
        }
        let check = (10 - (sum % 10)) % 10;
        return Some(format!("{prefix}{check}"));
    }
    None
}

fn normalize_doi_str(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    for prefix in [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "doi:",
        "DOI:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    let s = s.trim_end_matches(['.', ';', ',']);
    if s.starts_with("10.") && s.contains('/') {
        Some(s.to_ascii_lowercase())
    } else {
        None
    }
}

fn normalize_hex_hash(raw: &str, expected_len: usize) -> Option<String> {
    let s = raw
        .trim()
        .strip_prefix("urn:btmh:1220")
        .or_else(|| raw.trim().strip_prefix("btmh:1220"))
        .or_else(|| raw.trim().strip_prefix("urn:btih:"))
        .unwrap_or(raw.trim())
        .to_ascii_lowercase();
    if s.len() == expected_len && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(s)
    } else {
        None
    }
}

fn parse_size_bytes(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if let Ok(v) = s.parse::<u64>() {
        return Some(v);
    }
    let (num_part, mult): (&str, f64) = if let Some(n) = s.strip_suffix("gib").or_else(|| s.strip_suffix("gb")) {
        (n, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix("mib").or_else(|| s.strip_suffix("mb")) {
        (n, 1024.0 * 1024.0)
    } else {
        let n = s.strip_suffix("kib").or_else(|| s.strip_suffix("kb"))?;
        (n, 1024.0)
    };
    num_part
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * mult).round() as u64)
}

fn hash_file_sha256_md5(path: &Path) -> Result<(String, String, u64), ReaderCoreError> {
    let mut file = File::open(path)?;
    let mut sha = Sha256::new();
    let mut md5 = Md5::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        md5.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex::encode(sha.finalize()), hex::encode(md5.finalize()), total))
}

fn inspect_retrieval_flags(doc: &CatalogDocument) -> (bool, bool) {
    let mut has_p2p = doc.v2_infohash.as_deref().is_some_and(|s| !s.trim().is_empty())
        || doc.v1_infohash.as_deref().is_some_and(|s| !s.trim().is_empty())
        || doc
            .bt2_merkle_root
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    let mut has_web_seed = doc.oa_pdf_url.as_deref().is_some_and(|s| !s.trim().is_empty());

    if let Some(ref raw) = doc.retrieval_json {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
            if !has_p2p {
                has_p2p = ["hot_v2_btmh", "v2_infohash", "v1_infohash", "magnet_uri", "bt2_merkle_root"]
                    .iter()
                    .any(|k| {
                        map.get(*k)
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                    });
            }
            if !has_web_seed {
                has_web_seed = map
                    .get("web_seeds")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
            }
        }
    }
    (has_p2p, has_web_seed)
}

/// Enriches an ingested [`CatalogDocument`] with live Hot BitTorrent v2 infohash & Merkle root
/// after seeding the underlying local book file in [`crate::seeder::RollingCacheManager`].
pub fn attach_seeded_book_infohash(doc: &mut CatalogDocument, entry: &CachedBookEntry) {
    if doc.file_sha256.is_none() {
        doc.file_sha256 = Some(entry.file_sha256.clone());
    }
    if let Some(ref v2) = entry.v2_infohash {
        doc.v2_infohash = Some(v2.clone());
    }
    if let Some(ref root) = entry.bt2_merkle_root {
        doc.bt2_merkle_root = Some(root.clone());
    }
    if doc.filesize == 0 {
        doc.filesize = entry.size_bytes;
    }

    let mut map = doc
        .retrieval_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if let Some(ref v2) = entry.v2_infohash {
        map.insert("hot_v2_btmh".to_owned(), Value::String(v2.clone()));
        map.insert("v2_infohash".to_owned(), Value::String(v2.clone()));
    }
    if let Some(ref root) = entry.bt2_merkle_root {
        map.insert("bt2_merkle_root".to_owned(), Value::String(root.clone()));
    }
    if !map.is_empty() {
        doc.retrieval_json = Some(Value::Object(map).to_string());
    }
}

fn format_bytes_human(num_bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut val = num_bytes as f64;
    for (idx, unit) in UNITS.iter().enumerate() {
        if val < 1024.0 || idx == UNITS.len() - 1 {
            return if idx == 0 {
                format!("{num_bytes} B")
            } else {
                format!("{val:.1} {unit}")
            };
        }
        val /= 1024.0;
    }
    format!("{num_bytes} B")
}

fn escape_html(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn render_curator_site_html(
    curator_name: &str,
    description: Option<&str>,
    maintainer: Option<&str>,
    pkarr_uri: &str,
    sequence: u64,
    base_manifest_sha256: &str,
    invite_uri: &str,
    mirror_base: &str,
    library_pin_command: &str,
    total_docs: usize,
    format_counts: &BTreeMap<String, usize>,
    language_counts: &BTreeMap<String, usize>,
    chunk_count: usize,
    total_index_bytes: u64,
    has_torrent: bool,
    has_offline_sqlite: bool,
    rpk_summary: Option<&RpkPublishSummary>,
    published_at: u64,
) -> String {
    let base = mirror_base.trim_end_matches('/');
    let manifest_url = format!("{base}/root_manifest.json");
    let index_url = format!("{base}/index_manifest.json");
    let pack_url = format!("{base}/curator-pack.json");
    let torrent_url = format!("{base}/shard.torrent");
    let sqlite_url = format!("{base}/offline_catalog.sqlite.zst");

    let desc_text = description.unwrap_or(
        "Decentralized, cryptographically signed book catalog shard for Raivo Archive. \
         All search index chunks (128 KiB) are content-addressed with SHA-256 and rooted in an Ed25519 manifest.",
    );
    let maintainer_line = maintainer
        .map(|m| format!(" · Curated by <strong>{}</strong>", escape_html(m)))
        .unwrap_or_default();

    let mut fmt_pills = String::new();
    let mut fmt_vec: Vec<(&String, &usize)> = format_counts.iter().collect();
    fmt_vec.sort_by(|a, b| b.1.cmp(a.1));
    for (fmt, count) in fmt_vec.into_iter().take(8) {
        fmt_pills.push_str(&format!(
            "<span class=\"pill\">{} · {}</span>",
            escape_html(&fmt.to_ascii_uppercase()),
            count
        ));
    }

    let mut lang_pills = String::new();
    let mut lang_vec: Vec<(&String, &usize)> = language_counts.iter().collect();
    lang_vec.sort_by(|a, b| b.1.cmp(a.1));
    for (lang, count) in lang_vec.into_iter().take(10) {
        lang_pills.push_str(&format!(
            "<span class=\"pill\">{} · {}</span>",
            escape_html(&lang.to_ascii_uppercase()),
            count
        ));
    }

    let torrent_li = if has_torrent {
        format!(
            "<li><a href=\"{}\"><code>catalog/shard.torrent</code></a> — Piece-aligned BitTorrent v2/hybrid shard torrent</li>",
            escape_html(&torrent_url)
        )
    } else {
        String::new()
    };
    let sqlite_li = if has_offline_sqlite {
        format!(
            "<li><a href=\"{}\"><code>catalog/offline_catalog.sqlite.zst</code></a> — Air-gapped SQLite FTS5 + Zstd offline catalog</li>",
            escape_html(&sqlite_url)
        )
    } else {
        String::new()
    };

    let mut rpk_card_html = String::new();
    let mut rpk_endpoints_li = String::new();
    if let Some(rpk) = rpk_summary {
        let mut pack_links = String::new();
        for rel in &rpk.pack_files {
            let url = format!("{base}/{rel}");
            let tor_url = format!("{url}.torrent");
            pack_links.push_str(&format!(
                "<li><a href=\"{}\"><code>catalog/{}</code></a> (<a href=\"{}\">.torrent</a>) — Piece-aligned <code>.rpk</code> solid pack ({} pieces)</li>",
                escape_html(&url),
                escape_html(rel),
                escape_html(&tor_url),
                escape_html(&format_bytes_human(u64::from(rpk.piece_length))),
            ));
        }
        let mut codec_links = String::new();
        for pin in &rpk.pinned_codecs {
            let ext = if pin.codec == CodecKind::NeuralAns {
                "rnlm"
            } else {
                "zdict"
            };
            let rel = format!("codecs/{}.{ext}", pin.codec_id);
            let url = format!("{base}/{rel}");
            codec_links.push_str(&format!(
                "<li><a href=\"{}\"><code>catalog/{}</code></a> — Pinned Stage A codec ({}, SHA-256 <code>{}…</code>)</li>",
                escape_html(&url),
                escape_html(&rel),
                escape_html(&format_bytes_human(pin.byte_len)),
                escape_html(&pin.artifact_sha256.chars().take(12).collect::<String>()),
            ));
        }
        rpk_endpoints_li = format!("{pack_links}{codec_links}");
        rpk_card_html = format!(
            r#"<section class="card">
      <h2>Canonical .rpk Solid Packs &amp; Pinned Codecs</h2>
      <p class="meta">Books are semantically deconstructed into canonical <code>.rbk</code> ASTs and packed into piece-aligned seekable solid frames for 1-piece streaming &amp; instant on-the-fly HTML5 / EPUB 3.3 reading.</p>
      <div class="stats">
        <div class="stat"><strong>{}</strong><span>Canonical .rbk Books</span></div>
        <div class="stat"><strong>{:.2}×</strong><span>Compression vs Source</span></div>
        <div class="stat"><strong>{}</strong><span>Final .rpk Size</span></div>
        <div class="stat"><strong>{}</strong><span>Edition Deltas / Tier 2 Assets ({})</span></div>
      </div>
    </section>"#,
            rpk.books_packed,
            rpk.compression_ratio,
            escape_html(&format_bytes_human(rpk.total_final_rpk_bytes)),
            rpk.edition_deltas_coded,
            rpk.tier2_unique_assets,
        );
    }

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{title} — Raivo Archive Curator Shard</title>
  <style>
    :root {{
      --bg: #0f1419;
      --card: #161d26;
      --border: #263241;
      --ink: #eef2f6;
      --muted: #98a6b5;
      --accent: #38bdf8;
      --sage: #34d399;
      --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
      --sans: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      padding: 32px 16px 64px;
      background: var(--bg);
      color: var(--ink);
      font-family: var(--sans);
      line-height: 1.6;
    }}
    main {{ max-width: 840px; margin: 0 auto; }}
    .badge {{
      display: inline-block;
      padding: 3px 10px;
      border-radius: 999px;
      background: rgba(52, 211, 153, 0.14);
      color: var(--sage);
      font-size: 0.82rem;
      font-weight: 600;
      margin-bottom: 10px;
    }}
    h1 {{ margin: 0 0 8px; font-size: 2rem; }}
    h2 {{ margin: 0 0 10px; font-size: 1.15rem; }}
    .sub {{ color: var(--muted); margin: 0 0 24px; }}
    .card {{
      background: var(--card);
      border: 1px solid var(--border);
      border-radius: 12px;
      padding: 20px 22px;
      margin-bottom: 18px;
    }}
    .stats {{
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(160px, 1fr));
      gap: 12px;
      margin: 14px 0;
    }}
    .stat {{
      background: rgba(255, 255, 255, 0.03);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 12px;
    }}
    .stat strong {{ display: block; font-size: 1.35rem; }}
    .stat span {{ color: var(--muted); font-size: 0.85rem; }}
    .pills {{ display: flex; flex-wrap: wrap; gap: 6px; margin-top: 8px; }}
    .pill {{
      font-size: 0.78rem;
      padding: 2px 9px;
      border-radius: 999px;
      border: 1px solid var(--border);
      color: var(--muted);
      font-family: var(--mono);
    }}
    .btn-row {{ display: flex; flex-wrap: wrap; gap: 10px; margin-top: 16px; }}
    .btn {{
      display: inline-block;
      padding: 10px 16px;
      border-radius: 8px;
      text-decoration: none;
      font-weight: 600;
      font-size: 0.94rem;
    }}
    .btn-primary {{ background: var(--accent); color: #081018; }}
    .btn-secondary {{ border: 1px solid var(--border); color: var(--ink); }}
    code, pre {{ font-family: var(--mono); font-size: 0.85rem; }}
    pre {{
      background: #0b0f14;
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 12px 14px;
      overflow-x: auto;
      white-space: pre-wrap;
      word-break: break-all;
    }}
    ul {{ padding-left: 20px; }}
    a {{ color: var(--accent); }}
    .meta {{ color: var(--muted); font-size: 0.85rem; }}
  </style>
</head>
<body>
  <main>
    <span class="badge">Zero-Backend Static Signed Shard · Ed25519 Verified</span>
    <h1>{title}</h1>
    <p class="sub">{desc}</p>

    <section class="card">
      <h2>1-Click Subscribe in Raivo Archive</h2>
      <div class="stats">
        <div class="stat"><strong>{total_docs}</strong><span>Indexed Works</span></div>
        <div class="stat"><strong>{chunk_count}</strong><span>128 KiB SHA-256 Chunks</span></div>
        <div class="stat"><strong>{index_size}</strong><span>Total Index Size</span></div>
        <div class="stat"><strong>#{sequence}</strong><span>Monotonic Sequence</span></div>
      </div>
      <div class="pills">{fmt_pills}</div>
      <div class="pills">{lang_pills}</div>
      <div class="btn-row">
        <a class="btn btn-primary" href="{invite_href}">Open in Raivo Archive</a>
        <a class="btn btn-secondary" href="{pack_href}">Download curator-pack.json</a>
        <a class="btn btn-secondary" href="{manifest_href}">Inspect Signed Manifest</a>
      </div>
      <p class="meta" style="margin-top: 14px;">
        Sequence <strong>#{sequence}</strong> · Unix timestamp {published_at}{maintainer_line}
      </p>
    </section>

    {rpk_card_html}

    <section class="card">
      <h2>Cryptographic Identity (Pin This Key)</h2>
      <p><strong>Curator Public Key (PKARR):</strong></p>
      <pre>{pkarr}</pre>
      <p><strong>Signed <code>index_manifest.json</code> SHA-256:</strong></p>
      <pre>{manifest_sha}</pre>
      <p><strong>Clickable <code>raivo://</code> Invite URI:</strong></p>
      <pre>{invite_href}</pre>
    </section>

    <section class="card">
      <h2>Volunteer Hoster Quickstart</h2>
      <p>Mirror and seed this curator shard automatically with zero manual file management:</p>
      <pre>{pin_cmd}</pre>
    </section>

    <section class="card">
      <h2>Static Shard Endpoints</h2>
      <ul>
        <li><a href="{manifest_href}"><code>catalog/root_manifest.json</code></a> — Ed25519-signed root manifest</li>
        <li><a href="{index_href}"><code>catalog/index_manifest.json</code></a> — Tantivy virtual file table &amp; chunk SHA-256 hashes</li>
        <li><a href="{pack_href}"><code>catalog/curator-pack.json</code></a> — Shareable OPML-style Curator Pack</li>
        {torrent_li}
        {sqlite_li}
        {rpk_endpoints_li}
      </ul>
      <p class="meta">
        Powered by <a href="https://github.com/Raviolli1/Raivo-Archive">Raivo Archive</a> · Static hostable on GitHub Pages, Cloudflare Pages, Netlify Drop, IPFS, or Tor Onion.
      </p>
    </section>
  </main>
</body>
</html>
"##,
        title = escape_html(curator_name),
        desc = escape_html(desc_text),
        total_docs = total_docs,
        chunk_count = chunk_count,
        index_size = escape_html(&format_bytes_human(total_index_bytes)),
        sequence = sequence,
        fmt_pills = fmt_pills,
        lang_pills = lang_pills,
        invite_href = escape_html(invite_uri),
        pack_href = escape_html(&pack_url),
        manifest_href = escape_html(&manifest_url),
        index_href = escape_html(&index_url),
        published_at = published_at,
        maintainer_line = maintainer_line,
        rpk_card_html = rpk_card_html,
        pkarr = escape_html(pkarr_uri),
        manifest_sha = escape_html(base_manifest_sha256),
        pin_cmd = escape_html(library_pin_command),
        torrent_li = torrent_li,
        sqlite_li = sqlite_li,
        rpk_endpoints_li = rpk_endpoints_li,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epub::build_minimal_epub_bytes;
    use libtorrent_bridge::create_torrent;
    use tantivy_p2p_vfs::{
        ChunkedVfsDirectory, LocalChunkFetcher, MultiShardSearcher, SearchQuery,
        ShardIndexManifest,
    };
    use tempfile::tempdir;

    #[test]
    fn ingests_csv_json_ndjson_calibre_local_folder_and_torrents_then_publishes_verified_site() {
        let tmp = tempdir().unwrap();

        // 1. Rich CSV with quoted comma, ISBN-10 conversion, DOI normalization, and WebSeed + magnet
        let csv_path = tmp.path().join("books.csv");
        fs::write(
            &csv_path,
            "title,author,year,language,format,isbn13,doi,url,filesize\n\
             \"One Hundred Years of Solitude, Anniversary\",Gabriel García Márquez,1967,es,epub,0-201-89683-4,,https://example.org/solitude.epub,1.5MB\n\
             \"Attention Is All You Need\",Ashish Vaswani,2017,en,pdf,,https://doi.org/10.48550/arXiv.1706.03762,https://arxiv.org/pdf/1706.03762.pdf,2200000\n",
        )
        .unwrap();

        // 2. JSON catalog
        let json_path = tmp.path().join("extra.json");
        fs::write(
            &json_path,
            serde_json::json!({
                "books": [
                    {
                        "title": "Les Misérables",
                        "author": "Victor Hugo",
                        "year": 1862,
                        "language": "fr",
                        "format": "epub",
                        "url": "https://example.org/miserables.epub",
                        "filesize": 1950000
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        // 3. Simulated Calibre library directory with real metadata.db + real EPUB file
        let calibre_dir = tmp.path().join("CalibreLibrary");
        let book_sub = calibre_dir.join("Fyodor Dostoevsky").join("Crime and Punishment (1)");
        fs::create_dir_all(&book_sub).unwrap();
        let epub_bytes = build_minimal_epub_bytes(
            "Crime and Punishment",
            "Fyodor Dostoevsky",
            &[("Part I", "<p>On an exceptionally hot evening early in July.</p>")],
        );
        fs::write(book_sub.join("Crime and Punishment.epub"), &epub_bytes).unwrap();

        let conn = Connection::open(calibre_dir.join("metadata.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, pubdate TEXT, path TEXT);
             CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, uncompressed_size INTEGER, name TEXT);
             CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
             CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER, item_order INTEGER);
             CREATE TABLE identifiers (id INTEGER PRIMARY KEY, book INTEGER, type TEXT, val TEXT);
             INSERT INTO books VALUES (1, 'Crime and Punishment', '1866-01-01 00:00:00+00:00', 'Fyodor Dostoevsky/Crime and Punishment (1)');
             INSERT INTO authors VALUES (1, 'Fyodor Dostoevsky');
             INSERT INTO books_authors_link VALUES (1, 1, 1);
             INSERT INTO data VALUES (1, 1, 'EPUB', 1024, 'Crime and Punishment');
             INSERT INTO languages VALUES (1, 'rus');
             INSERT INTO books_languages_link VALUES (1, 1, 1, 0);
             INSERT INTO identifiers VALUES (1, 1, 'isbn', '978-0-14-044913-6');",
        )
        .unwrap();
        drop(conn);

        // Also add a loose FB2 file in a plain books folder
        let loose_dir = tmp.path().join("LooseBooks");
        fs::create_dir_all(&loose_dir).unwrap();
        fs::write(
            loose_dir.join("Tolstoy - War and Peace (1869).fb2"),
            r#"<?xml version="1.0" encoding="utf-8"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0">
  <description><title-info>
    <author><first-name>Leo</first-name><last-name>Tolstoy</last-name></author>
    <book-title>War and Peace</book-title>
    <lang>ru</lang>
  </title-info></description>
  <body><section><title><p>Book One</p></title><p>Well, Prince, so Genoa and Lucca...</p></section></body>
</FictionBook>"#,
        )
        .unwrap();

        // 4. Existing `.torrent` directory
        let torrents_dir = tmp.path().join("Torrents");
        fs::create_dir_all(&torrents_dir).unwrap();
        let payload_dir = tmp.path().join("TorrentPayload");
        fs::create_dir_all(&payload_dir).unwrap();
        let payload_file = payload_dir.join("Euclid - Elements (1908).pdf");
        fs::write(&payload_file, b"%PDF-1.4\n% minimal elements payload\n").unwrap();
        let created = create_torrent(
            &payload_file,
            16_384,
            false,
            vec!["https://example.org/elements.pdf".to_owned()],
            "unit",
        )
        .unwrap();
        fs::write(torrents_dir.join("elements.torrent"), &created.torrent_bytes).unwrap();

        // Ingest everything together
        let req = PublishShardRequest {
            name: "World Literature Collective".to_owned(),
            description: Some("Multilingual open classics".to_owned()),
            maintainer: Some("Community Librarians".to_owned()),
            mirror_url: Some("https://worldlit.github.io/catalog".to_owned()),
            books_dirs: vec![
                calibre_dir.to_string_lossy().into_owned(),
                loose_dir.to_string_lossy().into_owned(),
            ],
            catalog_files: vec![
                csv_path.to_string_lossy().into_owned(),
                json_path.to_string_lossy().into_owned(),
            ],
            torrents_dirs: vec![torrents_dir.to_string_lossy().into_owned()],
            build_torrent: true,
            build_offline_sqlite: true,
            ..Default::default()
        };

        let ingested = ingest_publish_sources(&req, &[]).unwrap();
        assert!(ingested.detected_calibre);
        assert_eq!(ingested.books.len(), 6);
        let preview = build_publish_preview(&ingested);
        assert_eq!(preview.total_documents, 6);
        assert_eq!(preview.format_counts.get("epub"), Some(&3));
        assert_eq!(preview.format_counts.get("pdf"), Some(&2));
        assert_eq!(preview.format_counts.get("fb2"), Some(&1));

        // Verify ISBN-10->ISBN-13 & DOI normalization on CSV rows
        let solitude = ingested
            .books
            .iter()
            .find(|b| b.doc.title.contains("Solitude"))
            .unwrap();
        assert_eq!(solitude.doc.isbn13.as_deref(), Some("9780201896831"));
        let attention = ingested
            .books
            .iter()
            .find(|b| b.doc.title.contains("Attention"))
            .unwrap();
        assert_eq!(
            attention.doc.doi.as_deref(),
            Some("10.48550/arxiv.1706.03762")
        );

        // Compile, sign, verify, and assemble static site (sequence #1)
        let key_path = tmp.path().join("curator.key.json");
        let kp = load_or_create_keypair(&key_path, "world-lit").unwrap();
        let site_dir = tmp.path().join("site");
        let docs: Vec<CatalogDocument> = ingested.books.iter().map(|b| b.doc.clone()).collect();

        let seq1 = resolve_next_sequence(None, 0, &site_dir, None, None);
        assert_eq!(seq1, 1);

        let assembled = compile_sign_and_assemble_site(
            &docs,
            &kp,
            &req.name,
            req.description.as_deref(),
            req.maintainer.as_deref(),
            "world-literature-collective",
            seq1,
            70,
            req.mirror_url.as_deref(),
            &["wss://relay.ditto.pub".to_owned()],
            &[],
            true,
            true,
            &site_dir,
        )
        .unwrap();

        assert!(site_dir.join(".nojekyll").is_file());
        assert!(assembled.index_html_path.is_file());
        assert!(assembled.root_manifest_path.is_file());
        assert!(assembled.pack_path.is_file());
        assert!(assembled.shard_torrent_path.as_ref().unwrap().is_file());
        assert!(assembled.offline_sqlite_path.as_ref().unwrap().is_file());
        assert!(assembled.invite_uri.starts_with("raivo://subscribe?"));

        let html = fs::read_to_string(&assembled.index_html_path).unwrap();
        assert!(html.contains("World Literature Collective"));
        assert!(html.contains(&assembled.pkarr_uri));

        // Verify signed manifest & search compiled shard with diacritic-folded multilingual query!
        let loaded_manifest = SignedRootManifest::load_json(&assembled.root_manifest_path).unwrap();
        loaded_manifest.verify(&assembled.policy, Some(1)).unwrap();

        let shard_manifest =
            ShardIndexManifest::from_file(&assembled.catalog_dir.join("index_manifest.json"))
                .unwrap();
        let fetcher = std::sync::Arc::new(LocalChunkFetcher::new(&assembled.catalog_dir));
        let vfs = ChunkedVfsDirectory::new(shard_manifest, fetcher, 64, None);
        let searcher = MultiShardSearcher::open(vfs, vec![]).unwrap();

        let res = searcher
            .search(&SearchQuery {
                text: "Garcia Marquez".to_owned(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.hits.len(), 1);
        assert!(res.hits[0].doc.title.contains("Solitude"));

        // Re-running resolve_next_sequence automatically advances to sequence #2!
        let seq2 = resolve_next_sequence(None, 0, &site_dir, None, None);
        assert_eq!(seq2, 2);
    }

    #[test]
    fn merge_adjacent_publisher_tier2_assets_reads_sqlite_pool_without_legacy_json() {
        use canonical_ir::{ingest_text_bytes, AssetKind, AssetRef};
        use sha2::{Digest, Sha256};

        let tmp = tempdir().unwrap();
        let books_dir = tmp.path().join("books");
        fs::create_dir_all(&books_dir).unwrap();
        let book_path = books_dir.join("sample.rbk");
        let src_pool_dir = tmp.path().join("tier2_assets");
        let dest_pool_dir = tmp.path().join("dest_tier2_assets");

        let png = b"\x89PNG\r\n\x1a\nSQLITE_MERGE_REGRESSION_TEST_0123456789".to_vec();
        let png_sha = hex::encode(Sha256::digest(&png));
        let asset_meta = AssetRef {
            sha256: png_sha.clone(),
            kind: AssetKind::FigureImage,
            mime_type: "image/png".to_owned(),
            byte_len: png.len() as u64,
            width: Some(8),
            height: Some(8),
            original_name: Some("fig.png".to_owned()),
            font_family_token: None,
        };

        // Populate a SQLite-only sibling Tier 2 pool (no legacy asset_index.json).
        {
            let mut src_pool = GlobalAssetPool::open(&src_pool_dir).unwrap();
            src_pool
                .put_asset(&ExtractedAsset {
                    meta: asset_meta.clone(),
                    bytes: png.clone(),
                })
                .unwrap();
            src_pool.flush().unwrap();
        }
        assert!(src_pool_dir.join("asset_index.sqlite").is_file());
        assert!(!src_pool_dir.join("asset_index.json").exists());

        let mut ingested = ingest_text_bytes(
            b"# Regression Sample\n\nBody text for SQLite Tier 2 merge test.\n",
            "md",
            "Regression Sample",
        )
        .unwrap();
        ingested.book.assets.push(asset_meta);

        let mut dest_pool = GlobalAssetPool::open(&dest_pool_dir).unwrap();
        merge_adjacent_publisher_tier2_assets(&book_path, &ingested.book, &mut dest_pool);
        dest_pool.flush().unwrap();

        let copied = dest_pool
            .get_asset(&png_sha)
            .unwrap()
            .expect("SQLite-only sibling pool blob must be merged into destination pool");
        assert_eq!(copied.bytes, png);
        assert_eq!(copied.mime_type, "image/png");
    }

    #[test]
    fn ingest_calibre_database_skips_traversal_and_symlink_rows() {
        let tmp = tempdir().unwrap();
        let lib_dir = tmp.path().join("calibre_pub");
        let outside_dir = tmp.path().join("outside");
        let good_dir = lib_dir.join("Author").join("Valid (1)");
        fs::create_dir_all(&good_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(good_dir.join("valid.epub"), b"PK\x03\x04valid").unwrap();
        let secret = outside_dir.join("secret.epub");
        fs::write(&secret, b"PK\x03\x04secret").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, good_dir.join("sym.epub")).unwrap();
        }

        let db_path = lib_dir.join("metadata.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, pubdate TEXT, path TEXT);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT, uncompressed_size INTEGER);
             CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_authors_link (book INTEGER, author INTEGER);
             CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
             CREATE TABLE books_languages_link (book INTEGER, lang_code INTEGER);
             CREATE TABLE identifiers (book INTEGER, type TEXT, val TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO books VALUES (1, 'Valid Book', '2021-01-01', 'Author/Valid (1)')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO data VALUES (1, 1, 'EPUB', 'valid', 9)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO books VALUES (2, 'Escape Book', '2021-01-01', '../outside')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO data VALUES (2, 2, 'EPUB', 'secret', 10)", [])
            .unwrap();
        #[cfg(unix)]
        {
            conn.execute(
                "INSERT INTO books VALUES (3, 'Symlink Book', '2021-01-01', 'Author/Valid (1)')",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO data VALUES (3, 3, 'EPUB', 'sym', 10)", [])
                .unwrap();
        }
        drop(conn);

        let (books, warnings) = ingest_calibre_database(&lib_dir, &db_path, "test").unwrap();
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].doc.title, "Valid Book");
        assert!(books[0].local_file_path.is_some());
        assert!(warnings
            .iter()
            .any(|w| w.contains("Skipped unsafe Calibre path")));
    }

    #[test]
    fn normalize_isbn_str_handles_multibyte_utf8() {
        assert_eq!(normalize_isbn_str("12345678ā"), None);
        assert_eq!(normalize_isbn_str("Āāēīūčģķļņšž"), None);
        assert_eq!(
            normalize_isbn_str("0-306-40615-2"),
            Some("9780306406157".to_owned())
        );
        assert_eq!(
            normalize_isbn_str("978-0-306-40615-7"),
            Some("9780306406157".to_owned())
        );
    }
}
