export interface CatalogDocument {
  work_cluster_id: string;
  title: string;
  author: string | null;
  isbn13: string | null;
  doi: string | null;
  language: string | null;
  format: string;
  year: number | null;
  is_stem: boolean;
  filesize: number;
  demand_score: number;
  file_sha256: string | null;
  file_md5: string | null;
  bt2_merkle_root: string | null;
  v1_infohash: string | null;
  v2_infohash: string | null;
  collection_name: string | null;
  oa_pdf_url: string | null;
  retrieval_json: string | null;
}

export interface WorkMirrorSource {
  source_label: string;
  source_kind: 'curator' | 'opds' | 'nostr' | 'offline' | string;
  format: string;
  filesize: number;
  file_sha256: string | null;
  v2_infohash: string | null;
  v1_infohash: string | null;
  retrieval_json: string | null;
  oa_pdf_url: string | null;
  opds_entry_url: string | null;
  opds_catalog_id: string | null;
  trackers?: string[];
  nostr_event_id?: string | null;
}

export interface FederatedSearchHit {
  score: number;
  primary_curator: string;
  primary_shard_id: string;
  primary_trust_priority: number;
  curators_vouching: string[];
  doc: CatalogDocument;
  sources?: WorkMirrorSource[];
}

export interface TelemetrySnapshot {
  chunks_requested: number;
  mem_cache_hits: number;
  disk_cache_hits: number;
  remote_fetches: number;
  remote_bytes_fetched: number;
  total_index_bytes: number;
}

export interface FacetBucket {
  value: string;
  count: number;
}

export type SearchSort =
  | 'relevance'
  | 'year_desc'
  | 'year_asc'
  | 'size_asc'
  | 'size_desc'
  | 'demand_desc';

export interface FederatedSearchResponse {
  hits: FederatedSearchHit[];
  curators_queried: number;
  total_candidates_matched: number;
  has_more?: boolean;
  telemetry: TelemetrySnapshot;
  language_facets?: FacetBucket[];
  format_facets?: FacetBucket[];
}

export interface ReaderSearchRequest {
  text: string;
  format: string | null;
  language: string | null;
  isbn13: string | null;
  doi: string | null;
  is_stem: boolean | null;
  year_min: number | null;
  year_max: number | null;
  min_filesize?: number | null;
  max_filesize?: number | null;
  sort_by?: SearchSort;
  p2p_only?: boolean | null;
  curator_alias: string | null;
  limit: number;
  offset: number;
}

export type ReadingStatus = 'unread' | 'want_to_read' | 'reading' | 'finished';

export interface CachedBookEntry {
  file_sha256: string;
  work_cluster_id: string | null;
  title: string;
  author: string | null;
  format: string;
  language: string | null;
  year: number | null;
  size_bytes: number;
  bt2_merkle_root: string | null;
  v2_infohash: string | null;
  v2_torrent_path: string | null;
  file_path: string;
  acquired_at: number;
  last_accessed_at: number;
  pinned_by_user: boolean;
  seeding_active: boolean;
  bytes_uploaded: number;
  source_tier: string;
  reading_status?: ReadingStatus;
  shelves?: string[];
  tags?: string[];
  series_name?: string | null;
  series_index?: number | null;
  isbn13?: string | null;
  doi?: string | null;
  metadata_updated_at?: number;
}

export interface CacheSummary {
  total_books: number;
  pinned_books: number;
  active_seeds: number;
  used_bytes: number;
  budget_bytes: number;
  total_uploaded_bytes: number;
}

export type PrivacyTransport =
  | {
      mode: 'i2p_sam';
      sam_host: string;
      sam_port: number;
      inbound_quantity: number;
      outbound_quantity: number;
      inbound_length: number;
      outbound_length: number;
    }
  | {
      mode: 'socks5';
      host: string;
      port: number;
      username?: string | null;
      password?: string | null;
      enable_dht: boolean;
    }
  | {
      mode: 'wire_guard_interface';
      interface: string;
      listen_port: number;
      enable_dht: boolean;
    }
  | {
      mode: 'clearnet';
      listen_interfaces: string;
      enable_dht: boolean;
      dht_loopback_mode: boolean;
    };

export interface ReaderSettings {
  schema_version: number;
  rolling_cache_budget_bytes: number;
  upload_rate_limit_kbps: number;
  download_rate_limit_kbps: number;
  background_seeding_enabled: boolean;
  canonicalize_on_promote?: boolean;
  privacy_transport: PrivacyTransport;
  books_storage_dir: string | null;
  offline_sqlite_path: string | null;
  wifi_sync_port: number;
  wifi_sync_require_pin: boolean;
  ui_locale?: string;
}

export interface WifiSyncStatus {
  running: boolean;
  bind_addr: string;
  lan_ip: string;
  port: number;
  portal_url: string;
  opds_url: string;
  pin: string | null;
  books_available: number;
}

export interface AppStatusSnapshot {
  app_version: string;
  data_dir: string;
  effective_books_dir: string;
  libtorrent_version: string;
  listen_port: number;
  settings: ReaderSettings;
  cache: CacheSummary;
  subscribed_curators: number;
  subscribed_opds_catalogs?: number;
  subscribed_nostr_relays?: number;
  active_downloads: number;
  wifi_sync: WifiSyncStatus | null;
}

export interface OpdsCatalogView {
  id: string;
  alias: string;
  url: string;
  search_template: string | null;
  feed_format: string;
  enabled: boolean;
  trust_priority: number;
  username: string | null;
  has_credentials: boolean;
  last_checked_at: number | null;
  last_error: string | null;
}

export interface OpdsCatalogPreset {
  id: string;
  alias: string;
  url: string;
  search_template: string | null;
  feed_format: string;
  description: string;
  requires_auth: boolean;
  already_added: boolean;
}

export interface NostrRelaySubscription {
  id: string;
  alias: string;
  url: string;
  enabled: boolean;
  nip35_enabled: boolean;
  directory_enabled: boolean;
  supports_nip50: boolean;
  books_only: boolean;
  trust_priority: number;
  last_checked_at: number | null;
  last_error: string | null;
}

export interface NostrRelayPreset {
  id: string;
  alias: string;
  url: string;
  description: string;
  supports_nip50: boolean;
  already_added: boolean;
}

export interface NostrIdentityView {
  pubkey_hex: string;
  short_pubkey: string;
}

export interface NostrDirectoryCurator {
  canonical_id: string;
  invite: CuratorInvite;
  announced_by_pubkeys: string[];
  relays_seen_on: string[];
  latest_created_at: number;
  event_id: string;
  already_subscribed: boolean;
}

export interface NostrDirectoryRefreshReport {
  relays_queried: number;
  relays_succeeded: number;
  relays_failed: string[];
  curators: NostrDirectoryCurator[];
}

export interface NostrPublishReport {
  event_id: string;
  publisher_pubkey: string;
  accepted_relays: string[];
  rejected_relays: string[];
}

export interface CuratorSubscription {
  alias: string;
  governance:
    | { mode: 'single_key'; public_key: string }
    | { mode: 'threshold_quorum'; threshold: number; signers: string[]; dht_slot_pubkey?: string | null };
  trust_priority: number;
  enabled: boolean;
  dht_salt: string;
  nostr_relays: string[];
  mirror_urls: string[];
  last_seen_sequence: number;
  local_shard_dir: string | null;
}

export interface DownloadJob {
  job_id: string;
  title: string;
  author: string | null;
  format: string;
  target_sha256: string | null;
  state:
    | 'queued'
    | 'fetching_hot'
    | 'fetching_magnet'
    | 'slicing_cold'
    | 'fetching_open_access'
    | 'verifying'
    | 'paused'
    | 'cancelled'
    | 'completed'
    | 'failed';
  progress_percent: number;
  source_tier: string | null;
  error: string | null;
  completed_book: CachedBookEntry | null;
  updated_at: number;
  bytes_downloaded?: number;
  total_bytes?: number | null;
  download_rate_bps?: number;
  upload_rate_bps?: number;
  active_peers?: number;
  active_seeds?: number;
  pieces_done?: number;
  pieces_total?: number;
  started_at?: number;
}

export interface SwarmTelemetrySnapshot {
  active_downloads: number;
  paused_downloads: number;
  completed_downloads: number;
  failed_downloads: number;
  total_download_rate_bps: number;
  total_upload_rate_bps: number;
  total_active_peers: number;
  total_active_seeds: number;
  seeding_books: number;
  upload_limit_kbps: number;
}

export interface EpubChapter {
  index: number;
  id: string;
  href: string;
  title: string;
  body_html: string;
  word_count: number;
}

export interface ParsedEpubBook {
  title: string;
  author: string | null;
  language: string | null;
  chapters: EpubChapter[];
  total_words: number;
}

export interface ComicPageInfo {
  index: number;
  name: string;
  mime_type: string;
  size_bytes: number;
}

export interface ParsedComicBook {
  title: string;
  page_count: number;
  pages: ComicPageInfo[];
}

export interface ComicPagePayload {
  index: number;
  name: string;
  mime_type: string;
  data_base64: string;
}

export interface ReadingProgress {
  file_sha256: string;
  chapter_index: number;
  pdf_page: number;
  scroll_ratio: number;
  total_chapters?: number | null;
  total_pages?: number | null;
  progress_percent?: number | null;
  updated_at: number;
}

export type HighlightColor = 'yellow' | 'green' | 'blue' | 'pink';

export interface PdfHighlightRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface BookAnnotation {
  id: string;
  file_sha256: string;
  chapter_index: number;
  chapter_title: string;
  quote: string;
  prefix_context: string;
  suffix_context: string;
  color: HighlightColor;
  note: string;
  page_number?: number | null;
  pdf_rects?: PdfHighlightRect[];
  created_at: number;
  updated_at: number;
}

export interface SaveAnnotationRequest {
  id?: string | null;
  file_sha256: string;
  chapter_index: number;
  chapter_title: string;
  quote: string;
  prefix_context: string;
  suffix_context: string;
  color: HighlightColor;
  note: string;
  page_number?: number | null;
  pdf_rects?: PdfHighlightRect[];
}

export interface ExportedAnnotationsResult {
  format: string;
  output_path: string;
  byte_len: number;
  annotation_count: number;
  content: string;
}

export interface SampleBootstrapResult {
  curators_added: number;
  books_imported: number;
  shard_dir: string;
}

export type GovernancePolicy =
  | { mode: 'single_key'; public_key: string }
  | {
      mode: 'threshold_quorum';
      threshold: number;
      signers: string[];
      dht_slot_pubkey?: string | null;
    };

export interface CuratorInvite {
  alias: string;
  governance: GovernancePolicy;
  description?: string | null;
  trust_priority: number;
  dht_salt: string;
  nostr_relays: string[];
  mirror_urls: string[];
  local_shard_dir?: string | null;
}

export interface CuratorPack {
  schema_version: number;
  pack_name: string;
  description?: string | null;
  maintainer?: string | null;
  updated_at?: number | null;
  curators: CuratorInvite[];
}

export type CuratorImportPreview =
  | {
      kind: 'single_invite';
      canonical_id: string;
      invite: CuratorInvite;
    }
  | {
      kind: 'pack';
      source_url: string | null;
      pack: CuratorPack;
    };

export interface PackImportReport {
  pack_name: string;
  curators_imported: number;
  subscriptions: CuratorSubscription[];
}

export interface DiscoveredCurator {
  canonical_id: string;
  alias: string;
  governance: GovernancePolicy;
  description?: string | null;
  suggested_priority: number;
  nostr_relays: string[];
  mirror_urls: string[];
  local_shard_dir?: string | null;
  recommended_by: string[];
  already_subscribed: boolean;
}

export interface CuratorSyncStatus {
  alias: string;
  curator_id: string;
  synced: boolean;
  sequence: number;
  winning_transport: string | null;
  manifest_sha256: string | null;
  error: string | null;
}

export interface CuratorSyncSummary {
  synced_count: number;
  failed_count: number;
  results: CuratorSyncStatus[];
}

export interface StarterCatalogInfo {
  invite: CuratorInvite;
  canonical_id: string;
  pack_url: string;
  already_subscribed: boolean;
}

export interface StorageLocationUpdate {
  effective_books_dir: string;
  is_custom: boolean;
  books_moved: number;
  status: AppStatusSnapshot;
}

export interface UpdateCheckResult {
  current_version: string;
  latest_version: string;
  latest_tag: string;
  update_available: boolean;
  release_url: string;
  release_notes: string;
  published_at: string | null;
  installer_asset_name: string | null;
  installer_download_url: string | null;
  installer_size_bytes: number | null;
  checksums_url: string | null;
  direct_install_supported: boolean;
  checked_at: number;
}

export interface UpdateInstallOutcome {
  mode: 'windows_msi_launched' | 'opened_release_page' | string;
  message: string;
  installer_path: string | null;
  sha256_hex: string | null;
}

export interface SwarmTrackerEntry {
  infohash_v1?: string | null;
  infohash_v2?: string | null;
  magnet_uri?: string | null;
  name: string;
  size_bytes: number;
  seeders?: number | null;
  leechers?: number | null;
  group?: string | null;
  trackers?: string[];
  web_seeds?: string[];
  torrent_url?: string | null;
}

export interface SwarmTrackerPreview {
  total_parsed: number;
  matched_count: number;
  endangered_count: number;
  total_bytes: number;
  sample_entries: SwarmTrackerEntry[];
}

export interface SwarmTrackerImportReport {
  alias: string;
  entries_imported: number;
  shard_dir: string;
  subscriptions: CuratorSubscription[];
}

export interface PinCatalogFile {
  schema_version: number;
  candidates: Array<{
    shard_id: string;
    infohash: string;
    size_bytes: number;
    tier: string;
    torrent_path?: string | null;
    magnet_uri?: string | null;
    web_seeds: string[];
    direct_peers: string[];
  }>;
}

export interface PublishShardRequest {
  name: string;
  description?: string | null;
  maintainer?: string | null;
  slug?: string | null;
  mirror_url?: string | null;
  trust_priority?: number | null;
  include_local_library: boolean;
  pinned_only: boolean;
  books_dirs: string[];
  catalog_files: string[];
  inline_catalog_text?: string | null;
  torrents_dirs: string[];
  seed_local_books: boolean;
  distill_rpk?: boolean;
  rpk_piece_size?: number | null;
  rpk_use_zstd_dict?: boolean;
  rpk_codec_id?: string | null;
  rpk_enable_edition_deltas?: boolean;
  rpk_max_books_per_frame?: number | null;
  build_torrent: boolean;
  build_offline_sqlite: boolean;
  subscribe_locally: boolean;
  announce_nostr: boolean;
  nostr_relays: string[];
  recommend_invites: string[];
  output_dir?: string | null;
  key_path?: string | null;
  sequence_override?: number | null;
}

export interface PinnedCodecArtifact {
  codec: string;
  codec_id: string;
  artifact_sha256: string;
  bt2_infohash: string;
  byte_len: number;
  language?: string | null;
  domain?: string | null;
  mirror_urls: string[];
}

export interface RpkPublishSummary {
  packs_built: number;
  books_packed: number;
  edition_deltas_coded: number;
  solid_frames_built: number;
  piece_length: number;
  total_source_bytes: number;
  total_raw_rbk_bytes: number;
  total_final_rpk_bytes: number;
  compression_ratio: number;
  tier2_unique_assets: number;
  tier2_dedup_bytes_saved: number;
  pinned_codecs: PinnedCodecArtifact[];
  pack_files: string[];
}

export interface PublishedShardProfile {
  slug: string;
  name: string;
  description?: string | null;
  maintainer?: string | null;
  pkarr_uri: string;
  key_path: string;
  last_sequence: number;
  mirror_url?: string | null;
  output_dir: string;
  last_invite_uri: string;
  last_published_at: number;
  last_doc_count: number;
  last_chunk_count: number;
  last_index_bytes: number;
}

export interface PublishPreviewSourceStat {
  source_label: string;
  source_kind: string;
  count: number;
}

export interface PublishPreviewSample {
  title: string;
  author?: string | null;
  format: string;
  language?: string | null;
  year?: number | null;
  filesize: number;
  has_p2p: boolean;
  has_web_seed: boolean;
}

export interface PublishPreview {
  total_documents: number;
  duplicates_merged: number;
  detected_calibre: boolean;
  local_files_count: number;
  format_counts: Record<string, number>;
  language_counts: Record<string, number>;
  source_stats: PublishPreviewSourceStat[];
  samples: PublishPreviewSample[];
  warnings: string[];
}

export interface PublishShardResult {
  profile: PublishedShardProfile;
  sequence: number;
  pkarr_uri: string;
  invite_uri: string;
  base_manifest_sha256: string;
  shard_bt2_uri?: string | null;
  total_documents: number;
  duplicates_merged: number;
  chunk_count: number;
  total_index_bytes: number;
  site_dir: string;
  catalog_dir: string;
  index_html_path: string;
  root_manifest_path: string;
  pack_path: string;
  shard_torrent_path?: string | null;
  offline_sqlite_path?: string | null;
  library_pin_command: string;
  local_books_seeded: number;
  subscribed_locally: boolean;
  nostr_publish?: NostrPublishReport | null;
  rpk_summary?: RpkPublishSummary | null;
  warnings: string[];
}

export interface RpkBookSummary {
  index: number;
  edition_id: string;
  work_cluster_id: string;
  title: string;
  author: string | null;
  language: string | null;
  domain: string | null;
  frame_index: number;
  entry_index: number;
  is_delta: boolean;
  base_edition_id: string | null;
  rbk_byte_len: number;
  source_byte_len: number;
  rbk_sha256: string;
  asset_count: number;
}

export interface RpkPackOverview {
  path: string;
  shard_name: string;
  piece_length: number;
  compression_stage:
    | 'neural_ans'
    | 'zstd_dict_external'
    | 'zstd_dict_inline'
    | 'zstd_solid'
    | 'none'
    | string;
  codec_id: string | null;
  dict_sha256: string | null;
  external_codec_required: boolean;
  external_codec_installed: boolean;
  book_count: number;
  base_book_count: number;
  delta_book_count: number;
  frame_count: number;
  total_source_bytes: number;
  total_raw_rbk_bytes: number;
  final_rpk_bytes: number;
  books: RpkBookSummary[];
}

export interface ExportedBookFile {
  format: string;
  output_path: string;
  byte_len: number;
  file_sha256: string;
  title: string;
}

export interface InstalledCodecInfo {
  codec_id: string;
  codec: 'zstd_dict' | 'neural_ans' | string;
  artifact_sha256: string;
  byte_len: number;
  cached_path: string;
}

export interface RpkReaderSource {
  rpkPath: string;
  editionId: string;
}

export interface FetchedTier2Asset {
  sha256: string;
  mime_type: string;
  byte_len: number;
  data_base64: string;
  source_tier: string;
}

export interface FetchedFacsimilePage {
  page_number: number;
  print_label: string | null;
  confidence: number | null;
  reason: string | null;
  kind: 'image' | 'pdf' | string;
  mime_type: string;
  data_base64: string;
  byte_len: number;
  source_tier: string;
}

export interface UpdateBookMetadataRequest {
  file_sha256: string;
  title?: string | null;
  author?: string | null;
  language?: string | null;
  year?: number | null;
  clear_year?: boolean;
  reading_status?: ReadingStatus | null;
  shelves?: string[] | null;
  tags?: string[] | null;
  series_name?: string | null;
  series_index?: number | null;
  clear_series_index?: boolean;
  isbn13?: string | null;
  doi?: string | null;
}

export interface BulkImportRequest {
  folder_path: string;
  shelf?: string | null;
  reading_status?: ReadingStatus | null;
  max_books?: number | null;
}

export interface BulkImportReport {
  source_kind: 'calibre' | 'folder' | string;
  scanned: number;
  imported: number;
  skipped_existing: number;
  failed: number;
  warnings: string[];
  imported_books: CachedBookEntry[];
}

export interface BackupExportResult {
  encrypted: boolean;
  output_path: string | null;
  byte_len: number;
  progress_count: number;
  annotation_count: number;
  metadata_count: number;
  shelf_count: number;
  curator_count: number;
  content: string;
}

export interface BackupImportReport {
  was_encrypted: boolean;
  progress_merged: number;
  annotations_merged: number;
  metadata_merged: number;
  shelves_total: number;
  curators_added: number;
  opds_added: number;
  relays_added: number;
}

export interface NostrSyncPushReport {
  event_id: string;
  publisher_pubkey: string;
  byte_len: number;
  accepted_relays: string[];
  rejected_relays: string[];
}

export interface NostrSyncPullReport {
  relays_queried: number;
  relays_failed: string[];
  event_id: string | null;
  event_created_at: number | null;
  import_report: BackupImportReport | null;
}

export interface NostrSyncKeyBundle {
  pubkey_hex: string;
  secret_key_hex: string;
}

// ============================================================================
// Zero-SSH Seedbox Mode (qBittorrent WebUI v2, Transmission RPC & .zip Export)
// ============================================================================

export type SeedboxClientKind = 'qbittorrent' | 'transmission';

export interface SeedboxConfigView {
  configured: boolean;
  client: SeedboxClientKind;
  url: string;
  username?: string | null;
  has_password: boolean;
  tag: string;
  category?: string | null;
  save_path?: string | null;
  disk_budget_bytes: number;
  target_max_seeders: number;
  paused: boolean;
}

export interface SaveSeedboxConfigRequest {
  client: SeedboxClientKind;
  url: string;
  username?: string | null;
  password?: string | null;
  tag?: string | null;
  category?: string | null;
  save_path?: string | null;
  disk_budget_bytes?: number | null;
  target_max_seeders?: number | null;
  paused?: boolean | null;
}

export interface SeedboxTorrentItem {
  infohash: string;
  secondary_infohash?: string | null;
  name: string;
  state: string;
  is_seeding: boolean;
  progress_pct: number;
  size_bytes: number;
  uploaded_bytes: number;
  downloaded_bytes: number;
  ratio: number;
  upload_rate_bps: number;
  download_rate_bps: number;
  tagged_raivo: boolean;
}

export interface SeedboxStatusSnapshot {
  connected: boolean;
  client: SeedboxClientKind;
  client_version: string;
  url: string;
  tag: string;
  total_seedbox_torrents: number;
  managed_count: number;
  seeding_count: number;
  downloading_count: number;
  managed_size_bytes: number;
  total_uploaded_bytes: number;
  total_downloaded_bytes: number;
  overall_ratio: number;
  upload_rate_bps: number;
  download_rate_bps: number;
  managed_torrents: SeedboxTorrentItem[];
}

export interface SeedboxCandidate {
  name: string;
  infohash: string;
  secondary_infohash?: string | null;
  magnet_uri: string;
  size_bytes: number;
  estimated_seeders?: number | null;
  tier: string;
  source: string;
  has_torrent_file: boolean;
  already_on_seedbox: boolean;
}

export interface SeedboxPlanRequest {
  include_curators: boolean;
  include_local_library: boolean;
  swarm_tracker_input?: string | null;
  disk_budget_bytes?: number | null;
  max_seeders?: number | null;
  max_shard_size_bytes?: number | null;
  match_query?: string | null;
  max_torrents?: number | null;
  check_existing_on_seedbox: boolean;
}

export interface SeedboxPlan {
  budget_bytes: number;
  already_managed_bytes: number;
  remaining_budget_bytes: number;
  selected_bytes: number;
  total_candidates: number;
  already_on_seedbox_count: number;
  skipped_over_budget_count: number;
  with_torrent_file_count: number;
  magnet_only_count: number;
  selected: SeedboxCandidate[];
  warnings: string[];
}

export interface SeedboxPushReport {
  client: SeedboxClientKind;
  tag: string;
  pushed_count: number;
  pushed_torrent_files: number;
  pushed_magnets: number;
  already_present_count: number;
  failed_count: number;
  pushed_bytes: number;
  errors: string[];
  status?: SeedboxStatusSnapshot | null;
}

export interface SeedboxZipExportResult {
  output_path: string;
  byte_len: number;
  total_swarms: number;
  torrent_files_included: number;
  magnet_links_included: number;
  estimated_payload_bytes: number;
  base64_zip?: string | null;
  warnings: string[];
}





