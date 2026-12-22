import type {
  AppStatusSnapshot,
  BackupExportResult,
  BackupImportReport,
  BookAnnotation,
  BulkImportReport,
  BulkImportRequest,
  CachedBookEntry,
  CatalogDocument,
  ComicPagePayload,
  CuratorImportPreview,
  CuratorInvite,
  CuratorPack,
  CuratorSubscription,
  CuratorSyncSummary,
  DiscoveredCurator,
  DownloadJob,
  ExportedAnnotationsResult,
  ExportedBookFile,
  FederatedSearchResponse,
  FetchedFacsimilePage,
  FetchedTier2Asset,
  InstalledCodecInfo,
  NostrDirectoryRefreshReport,
  NostrIdentityView,
  NostrPublishReport,
  NostrRelayPreset,
  NostrRelaySubscription,
  NostrSyncKeyBundle,
  NostrSyncPullReport,
  NostrSyncPushReport,
  OpdsCatalogPreset,
  OpdsCatalogView,
  PackImportReport,
  ParsedComicBook,
  ParsedEpubBook,
  PinCatalogFile,
  PublishPreview,
  PublishShardRequest,
  PublishShardResult,
  PublishedShardProfile,
  ReaderSearchRequest,
  ReaderSettings,
  ReadingProgress,
  RpkPackOverview,
  SampleBootstrapResult,
  SaveAnnotationRequest,
  StarterCatalogInfo,
  StorageLocationUpdate,
  SwarmTelemetrySnapshot,
  SwarmTrackerImportReport,
  SwarmTrackerPreview,
  UpdateBookMetadataRequest,
  UpdateCheckResult,
  UpdateInstallOutcome,
  WifiSyncStatus,
  WorkMirrorSource,
} from '../types';

export interface PreviewStoreState {
  previewSettings: ReaderSettings;
  previewWifi: WifiSyncStatus | null;
  previewProgress: Map<string, ReadingProgress>;
  previewAnnotations: Map<string, BookAnnotation[]>;
  previewAnnotationSeq: number;
  previewCurators: CuratorSubscription[];
  previewRecommended: DiscoveredCurator[];
  previewBooks: CachedBookEntry[];
  previewCatalog: CatalogDocument[];
  previewOpdsCatalogs: OpdsCatalogView[];
  previewNostrRelays: NostrRelaySubscription[];
  previewNostrIdentity: NostrIdentityView;
  previewPublishedShards: PublishedShardProfile[];
  previewInstalledCodecs: InstalledCodecInfo[];
  previewCustomShelves: string[];
  previewDownloadsMap: Map<string, DownloadJob>;
  previewDlSeq: number;
  previewNostrSecretHex: string;
}

export const preview: PreviewStoreState = {
  previewSettings: {
  schema_version: 1,
  rolling_cache_budget_bytes: 10 * 1024 * 1024 * 1024,
  upload_rate_limit_kbps: 256,
  download_rate_limit_kbps: 0,
  background_seeding_enabled: true,
  canonicalize_on_promote: false,
  privacy_transport: {
    mode: 'clearnet',
    listen_interfaces: '0.0.0.0:0',
    enable_dht: true,
    dht_loopback_mode: false,
  },
  books_storage_dir: null,
  offline_sqlite_path: null,
  wifi_sync_port: 8088,
  wifi_sync_require_pin: true,
  ui_locale: 'auto',
},
  previewWifi: null,
  previewProgress: new Map<string, ReadingProgress>(),
  previewAnnotations: new Map<string, BookAnnotation[]>(),
  previewAnnotationSeq: 1,
  previewCurators: [
  {
    alias: 'Sample Science & Math',
    governance: {
      mode: 'threshold_quorum',
      threshold: 2,
      signers: ['ed25519:7f9a...01', 'ed25519:3c4d...02', 'ed25519:9b1e...03'],
    },
    trust_priority: 80,
    enabled: true,
    dht_salt: 'dlib:v1',
    nostr_relays: ['wss://relay.example.invalid'],
    mirror_urls: [],
    last_seen_sequence: 42,
    local_shard_dir: '/local/shards/sample-science',
  },
  {
    alias: 'Sample Public-Domain Classics',
    governance: { mode: 'single_key', public_key: 'ed25519:4e2a90c188b211f0' },
    trust_priority: 100,
    enabled: true,
    dht_salt: 'dlib:v1',
    nostr_relays: [],
    mirror_urls: [],
    last_seen_sequence: 19,
    local_shard_dir: '/local/shards/sample-classics',
  },
],
  previewRecommended: [
  {
    canonical_id: 'pk:sampleerratacuratorkey000000000000000000000000000000',
    alias: 'Sample Reference & Errata',
    governance: { mode: 'single_key', public_key: 'ed25519:9a8b7c6d5e4f3021' },
    description: 'Demo sibling curator with annotated metadata errata vouched by your sample curators.',
    suggested_priority: 120,
    nostr_relays: [],
    mirror_urls: [],
    local_shard_dir: null,
    recommended_by: ['Sample Public-Domain Classics', 'Sample Science & Math'],
    already_subscribed: false,
  },
],
  previewBooks: [
  {
    file_sha256: 'e1c0a9f27b0d4c8a293011a4f7c8b91029384756abcdef1234567890abcdef01',
    work_cluster_id: 'W-EUCLID',
    title: 'The Elements of Euclid (Verified Critical Edition)',
    author: 'Euclid of Alexandria',
    format: 'epub',
    language: 'en',
    year: 1847,
    size_bytes: 418_204,
    bt2_merkle_root: '9f8e7d6c5b4a39281716151413121110aabbccddeeff00112233445566778899',
    v2_infohash: '9f8e7d6c5b4a39281716151413121110aabbccddeeff00112233445566778899',
    v2_torrent_path: null,
    file_path: '/cache/euclid.epub',
    acquired_at: 1_797_724_800,
    last_accessed_at: 1_797_724_900,
    pinned_by_user: true,
    seeding_active: true,
    bytes_uploaded: 2_450_112,
    source_tier: 'hot-v2',
  },
],
  previewCatalog: [
  {
    work_cluster_id: 'W-EUCLID',
    title: 'The Elements of Euclid (Verified Critical Edition)',
    author: 'Euclid of Alexandria',
    isbn13: null,
    doi: null,
    language: 'en',
    format: 'epub',
    year: 1847,
    is_stem: true,
    filesize: 418_204,
    demand_score: 96,
    file_sha256: 'e1c0a9f27b0d4c8a293011a4f7c8b91029384756abcdef1234567890abcdef01',
    file_md5: null,
    bt2_merkle_root: '9f8e7d6c5b4a39281716151413121110aabbccddeeff00112233445566778899',
    v1_infohash: null,
    v2_infohash: '9f8e7d6c5b4a39281716151413121110aabbccddeeff00112233445566778899',
    collection_name: 'core-mathematics-v2',
    oa_pdf_url: null,
    retrieval_json: null,
  },
  {
    work_cluster_id: 'W-DARWIN-1859',
    title: 'On the Origin of Species',
    author: 'Charles Darwin',
    isbn13: null,
    doi: null,
    language: 'en',
    format: 'epub',
    year: 1859,
    is_stem: false,
    filesize: 612_400,
    demand_score: 112,
    file_sha256: 'd2a7f3194e8b5c6011223344556677889900aabbccddeeff1122334455667788',
    file_md5: null,
    bt2_merkle_root: '11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff',
    v1_infohash: null,
    v2_infohash: null,
    collection_name: 'core-natural-history-v2',
    oa_pdf_url: null,
    retrieval_json: null,
  },
  {
    work_cluster_id: 'W-SHANNON-1948',
    title: 'A Mathematical Theory of Communication',
    author: 'Claude E. Shannon',
    isbn13: null,
    doi: '10.1002/j.1538-7305.1948.tb01338.x',
    language: 'en',
    format: 'pdf',
    year: 1948,
    is_stem: true,
    filesize: 1_240_500,
    demand_score: 140,
    file_sha256: 'c3b8e4205f9a6d71223344556677889900aabbccddeeff223344556677889900',
    file_md5: null,
    bt2_merkle_root: '223344556677889900aabbccddeeff223344556677889900aabbccddeeff0011',
    v1_infohash: null,
    v2_infohash: null,
    collection_name: 'core-stem-information-v2',
    oa_pdf_url: null,
    retrieval_json: null,
  },
  {
    work_cluster_id: 'W-QUIJOTE-1605',
    title: 'Don Quijote de la Mancha',
    author: 'Miguel de Cervantes Saavedra',
    isbn13: null,
    doi: null,
    language: 'es',
    format: 'epub',
    year: 1605,
    is_stem: false,
    filesize: 985_200,
    demand_score: 88,
    file_sha256: 'a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccdde001',
    file_md5: null,
    bt2_merkle_root: null,
    v1_infohash: null,
    v2_infohash: null,
    collection_name: 'world-classics-es',
    oa_pdf_url: null,
    retrieval_json: null,
  },
  {
    work_cluster_id: 'W-MISERABLES-1862',
    title: 'Les Misérables',
    author: 'Victor Hugo',
    isbn13: null,
    doi: null,
    language: 'fr',
    format: 'epub',
    year: 1862,
    is_stem: false,
    filesize: 1_510_400,
    demand_score: 84,
    file_sha256: 'a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccdde002',
    file_md5: null,
    bt2_merkle_root: null,
    v1_infohash: null,
    v2_infohash: null,
    collection_name: 'world-classics-fr',
    oa_pdf_url: null,
    retrieval_json: null,
  },
  {
    work_cluster_id: 'W-DAODEJING',
    title: '道德經 — 量子與古典哲學注釋',
    author: '老子',
    isbn13: null,
    doi: null,
    language: 'zh',
    format: 'epub',
    year: 1920,
    is_stem: false,
    filesize: 320_000,
    demand_score: 79,
    file_sha256: 'a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccdde003',
    file_md5: null,
    bt2_merkle_root: null,
    v1_infohash: null,
    v2_infohash: null,
    collection_name: 'world-classics-zh',
    oa_pdf_url: null,
    retrieval_json: null,
  },
],
  previewOpdsCatalogs: [],
  previewNostrRelays: [],
  previewNostrIdentity: {
  pubkey_hex: 'a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccddeeff',
  short_pubkey: 'a1b2c3d4…ddeeff',
},
  previewPublishedShards: [],
  previewInstalledCodecs: [],
  previewCustomShelves: ['Favorites'],
  previewDownloadsMap: new Map<string, DownloadJob>(),
  previewDlSeq: 1,
  previewNostrSecretHex: '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
};

export function foldPreviewText(s: string): string {
  return s
    .normalize('NFD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase();
}


export function buildPreviewSwarmEntries(input: string) {
  const magnets = input.match(/magnet:\?[^\s"'<>]+/gi) ?? [];
  const hashes = input.match(/\b[0-9a-fA-F]{40}\b/g) ?? [];
  const entries = [
    ...magnets.map((m, idx) => ({
      infohash_v1: (m.match(/btih:([0-9a-fA-F]{40})/i)?.[1] ?? `000000000000000000000000000000000000000${idx}`).toLowerCase(),
      infohash_v2: null,
      magnet_uri: m,
      name: decodeURIComponent(m.match(/dn=([^&]+)/i)?.[1] ?? `Imported Magnet #${idx + 1}`).replace(/\+/g, ' '),
      size_bytes: 0,
      seeders: 2,
      leechers: 1,
      group: 'imported',
      trackers: [],
      web_seeds: [],
      torrent_url: null,
    })),
    ...hashes
      .filter((h) => !magnets.some((m) => m.toLowerCase().includes(h.toLowerCase())))
      .map((h) => ({
        infohash_v1: h.toLowerCase(),
        infohash_v2: null,
        magnet_uri: `magnet:?xt=urn:btih:${h.toLowerCase()}`,
        name: `torrent_${h.slice(0, 12).toLowerCase()}`,
        size_bytes: 0,
        seeders: 1,
        leechers: 0,
        group: 'imported',
        trackers: [],
        web_seeds: [],
        torrent_url: null,
      })),
  ];
  return entries;
}


export function slugifyPreview(raw: string): string {
  const s = raw
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 48);
  return s || 'my-curator-shard';
}

export function buildMockPublishPreview(req: PublishShardRequest): PublishPreview {
  const samples: PublishPreview['samples'] = [];
  const sourceStats: PublishPreview['source_stats'] = [];
  const formatCounts: Record<string, number> = {};
  const languageCounts: Record<string, number> = {};
  let localFilesCount = 0;

  const pushSample = (
    title: string,
    author: string | null,
    format: string,
    language: string | null,
    year: number | null,
    filesize: number,
    hasP2p: boolean,
    hasWebSeed: boolean
  ) => {
    const fmt = (format || 'epub').toLowerCase();
    formatCounts[fmt] = (formatCounts[fmt] ?? 0) + 1;
    const lang = (language || 'und').toLowerCase();
    languageCounts[lang] = (languageCounts[lang] ?? 0) + 1;
    if (samples.length < 25) {
      samples.push({
        title,
        author,
        format: fmt,
        language,
        year,
        filesize,
        has_p2p: hasP2p,
        has_web_seed: hasWebSeed,
      });
    }
  };

  if (req.include_local_library) {
    const chosen = req.pinned_only
      ? preview.previewBooks.filter((b) => b.pinned_by_user)
      : preview.previewBooks;
    for (const b of chosen) {
      localFilesCount += 1;
      pushSample(b.title, b.author, b.format, b.language, b.year, b.size_bytes, Boolean(b.v2_infohash), false);
    }
    sourceStats.push({
      source_label: req.pinned_only ? 'Raivo Library (Pinned)' : 'Raivo Library',
      source_kind: 'library',
      count: chosen.length,
    });
  }

  for (const dir of req.books_dirs.filter((d) => d.trim())) {
    localFilesCount += 2;
    pushSample('Sample Local Book', 'Local Author', 'epub', 'en', 2024, 512000, false, false);
    pushSample('Scanned Archive Notes', 'Community Editor', 'pdf', 'en', 2022, 1480000, false, false);
    sourceStats.push({
      source_label: dir.split(/[/\\]/).pop() || dir,
      source_kind: dir.toLowerCase().includes('calibre') ? 'calibre' : 'folder',
      count: 2,
    });
  }

  if (req.inline_catalog_text?.trim()) {
    const lines = req.inline_catalog_text
      .trim()
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean);
    const hasHeader = lines.length > 1 && lines[0].toLowerCase().includes('title');
    const dataLines = hasHeader ? lines.slice(1) : lines;
    for (const line of dataLines) {
      const cols = line.split(',');
      const title = (cols[0] ?? line).replace(/^"|"$/g, '').trim() || 'Untitled Entry';
      const author = cols[1]?.replace(/^"|"$/g, '').trim() || null;
      pushSample(
        title,
        author,
        'epub',
        'en',
        null,
        0,
        line.toLowerCase().includes('magnet:'),
        line.includes('http://') || line.includes('https://')
      );
    }
    sourceStats.push({
      source_label: 'Pasted Catalog / Magnets',
      source_kind: hasHeader ? 'csv' : 'swarm_tracker',
      count: dataLines.length,
    });
  }

  for (const f of req.catalog_files.filter((c) => c.trim())) {
    pushSample(`Catalog Entry (${f.split(/[/\\]/).pop() ?? f})`, null, 'epub', 'en', 2023, 350000, false, true);
    sourceStats.push({
      source_label: f.split(/[/\\]/).pop() || f,
      source_kind: 'csv',
      count: 1,
    });
  }

  for (const tdir of req.torrents_dirs.filter((d) => d.trim())) {
    pushSample(`Swarm Pack (${tdir.split(/[/\\]/).pop() ?? tdir})`, null, 'pdf', 'en', null, 4500000, true, false);
    sourceStats.push({
      source_label: tdir.split(/[/\\]/).pop() || tdir,
      source_kind: 'torrents',
      count: 1,
    });
  }

  const totalDocuments = sourceStats.reduce((sum, s) => sum + s.count, 0);
  return {
    total_documents: totalDocuments,
    duplicates_merged: 0,
    detected_calibre: req.books_dirs.some((d) => d.toLowerCase().includes('calibre')),
    local_files_count: localFilesCount,
    format_counts: formatCounts,
    language_counts: languageCounts,
    source_stats: sourceStats,
    samples,
    warnings: [],
  };
}


export function normalizeLabels(items: string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of items) {
    const clean = raw.trim();
    if (!clean) continue;
    const key = clean.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(clean);
  }
  out.sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));
  return out;
}

