import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import type {
  AppStatusSnapshot,
  BookAnnotation,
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
  SwarmTrackerImportReport,
  SwarmTrackerPreview,
  UpdateCheckResult,
  UpdateInstallOutcome,
  WifiSyncStatus,
  WorkMirrorSource,
} from './types';

export function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

// ============================================================================
// Pure Native Tauri v2 IPC Bridge (with clean in-memory preview fallback when
// running `vite dev` outside the native desktop/mobile shell)
// ============================================================================

let previewSettings: ReaderSettings = {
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
};

let previewWifi: WifiSyncStatus | null = null;
const previewProgress = new Map<string, ReadingProgress>();
const previewAnnotations = new Map<string, BookAnnotation[]>();
let previewAnnotationSeq = 1;
let previewCurators: CuratorSubscription[] = [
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
];

let previewRecommended: DiscoveredCurator[] = [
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
];

let previewBooks: CachedBookEntry[] = [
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
];

const previewCatalog: CatalogDocument[] = [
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
];

let previewOpdsCatalogs: OpdsCatalogView[] = [];
let previewNostrRelays: NostrRelaySubscription[] = [];
const previewNostrIdentity: NostrIdentityView = {
  pubkey_hex: 'a1b2c3d4e5f60718293a4b5c6d7e8f9011223344556677889900aabbccddeeff',
  short_pubkey: 'a1b2c3d4…ddeeff',
};

function foldPreviewText(s: string): string {
  return s
    .normalize('NFD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase();
}

export async function getAppStatus(): Promise<AppStatusSnapshot> {
  if (isTauriRuntime()) {
    return invoke<AppStatusSnapshot>('get_app_status');
  }
  const used = previewBooks.reduce((a, b) => a + b.size_bytes, 0);
  const uploaded = previewBooks.reduce((a, b) => a + b.bytes_uploaded, 0);
  return {
    app_version: '0.11.0',
    data_dir: '~/.local/share/org.raivoarchive.reader',
    effective_books_dir:
      previewSettings.books_storage_dir ?? '~/.local/share/org.raivoarchive.reader/books',
    libtorrent_version: '2.0.10.0',
    listen_port: 48291,
    settings: previewSettings,
    cache: {
      total_books: previewBooks.length,
      pinned_books: previewBooks.filter((b) => b.pinned_by_user).length,
      active_seeds: previewBooks.filter((b) => b.seeding_active).length,
      used_bytes: used,
      budget_bytes: previewSettings.rolling_cache_budget_bytes,
      total_uploaded_bytes: uploaded,
    },
    subscribed_curators: previewCurators.filter((c) => c.enabled).length,
    subscribed_opds_catalogs: previewOpdsCatalogs.filter((c) => c.enabled).length,
    subscribed_nostr_relays: previewNostrRelays.filter((r) => r.enabled).length,
    active_downloads: 0,
    wifi_sync: previewWifi,
  };
}

export async function searchCatalog(request: ReaderSearchRequest): Promise<FederatedSearchResponse> {
  if (isTauriRuntime()) {
    return invoke<FederatedSearchResponse>('search_catalog', { request });
  }
  const q = foldPreviewText(request.text.trim());
  const wantIsbn = (request.isbn13 ?? '').replace(/\D/g, '');
  const wantDoi = (request.doi ?? '').trim().toLowerCase();
  const matchesBase = (doc: CatalogDocument, includeLang: boolean, includeFmt: boolean) => {
    if (q && !foldPreviewText(`${doc.title} ${doc.author ?? ''}`).includes(q)) return false;
    if (includeFmt && request.format && doc.format.toLowerCase() !== request.format.toLowerCase())
      return false;
    if (
      includeLang &&
      request.language &&
      (doc.language ?? '').toLowerCase() !== request.language.toLowerCase()
    )
      return false;
    if (wantIsbn && (doc.isbn13 ?? '').replace(/\D/g, '') !== wantIsbn) return false;
    if (wantDoi && (doc.doi ?? '').trim().toLowerCase() !== wantDoi) return false;
    if (request.is_stem !== null && doc.is_stem !== request.is_stem) return false;
    if (request.year_min !== null && (doc.year ?? 0) < request.year_min) return false;
    if (request.year_max !== null && (doc.year ?? 9999) > request.year_max) return false;
    if (request.min_filesize != null && doc.filesize < request.min_filesize) return false;
    if (request.max_filesize != null && doc.filesize > request.max_filesize) return false;
    if (request.p2p_only === true && !doc.v2_infohash && !doc.v1_infohash && !doc.retrieval_json)
      return false;
    return true;
  };
  const filtered = previewCatalog.filter((doc) => matchesBase(doc, true, true));

  const sortBy = request.sort_by ?? 'relevance';
  filtered.sort((a, b) => {
    switch (sortBy) {
      case 'year_desc':
        return (b.year ?? -999999) - (a.year ?? -999999) || b.demand_score - a.demand_score;
      case 'year_asc':
        return (a.year ?? 999999) - (b.year ?? 999999) || b.demand_score - a.demand_score;
      case 'size_asc':
        return (
          (a.filesize > 0 ? a.filesize : Number.MAX_SAFE_INTEGER) -
            (b.filesize > 0 ? b.filesize : Number.MAX_SAFE_INTEGER) ||
          b.demand_score - a.demand_score
        );
      case 'size_desc':
        return b.filesize - a.filesize || b.demand_score - a.demand_score;
      case 'demand_desc':
      case 'relevance':
      default:
        return b.demand_score - a.demand_score;
    }
  });

  const langCounts = new Map<string, number>();
  for (const doc of previewCatalog.filter((d) => matchesBase(d, false, true))) {
    if (doc.language) {
      const code = doc.language.toLowerCase();
      langCounts.set(code, (langCounts.get(code) ?? 0) + 1);
    }
  }
  const fmtCounts = new Map<string, number>();
  for (const doc of previewCatalog.filter((d) => matchesBase(d, true, false))) {
    const code = doc.format.toLowerCase();
    fmtCounts.set(code, (fmtCounts.get(code) ?? 0) + 1);
  }
  const language_facets = [...langCounts.entries()]
    .map(([value, count]) => ({ value, count }))
    .sort((a, b) => b.count - a.count || a.value.localeCompare(b.value));
  const format_facets = [...fmtCounts.entries()]
    .map(([value, count]) => ({ value, count }))
    .sort((a, b) => b.count - a.count || a.value.localeCompare(b.value));

  const offset = Math.max(0, request.offset || 0);
  const limit = Math.max(1, request.limit || 25);
  const pagedDocs = filtered.slice(offset, offset + limit);

  return {
    hits: pagedDocs.map((doc) => {
      const primary =
        doc.work_cluster_id === 'W-EUCLID' ? 'Public Domain Classics' : 'Open Science Collective';
      const baseMirror: WorkMirrorSource = {
        source_label: primary,
        source_kind: 'curator',
        format: doc.format,
        filesize: doc.filesize,
        file_sha256: doc.file_sha256,
        v2_infohash: doc.v2_infohash,
        v1_infohash: doc.v1_infohash,
        retrieval_json: doc.retrieval_json,
        oa_pdf_url: doc.oa_pdf_url,
        opds_entry_url: null,
        opds_catalog_id: null,
      };
      const sources: WorkMirrorSource[] = [baseMirror];
      for (const cat of previewOpdsCatalogs.filter((c) => c.enabled)) {
        sources.push({
          source_label: cat.alias,
          source_kind: 'opds',
          format: doc.format,
          filesize: doc.filesize,
          file_sha256: null,
          v2_infohash: null,
          v1_infohash: null,
          retrieval_json: null,
          oa_pdf_url: `${cat.url}/download/${encodeURIComponent(doc.work_cluster_id)}.${doc.format}`,
          opds_entry_url: null,
          opds_catalog_id: cat.id,
        });
      }
      for (const relay of previewNostrRelays.filter((r) => r.enabled && r.nip35_enabled)) {
        sources.push({
          source_label: relay.alias,
          source_kind: 'nostr',
          format: doc.format,
          filesize: doc.filesize,
          file_sha256: doc.file_sha256,
          v2_infohash: doc.v2_infohash,
          v1_infohash: doc.v1_infohash ?? 'abcdef0123456789abcdef0123456789abcdef01',
          retrieval_json: null,
          oa_pdf_url: null,
          opds_entry_url: null,
          opds_catalog_id: null,
          trackers: ['udp://tracker.opentrackr.org:1337/announce'],
          nostr_event_id: `preview-nip35-${doc.work_cluster_id}`,
        });
      }
      return {
        score: doc.demand_score,
        primary_curator: primary,
        primary_shard_id: 'core-base-2026',
        primary_trust_priority: doc.work_cluster_id === 'W-EUCLID' ? 100 : 80,
        curators_vouching:
          doc.work_cluster_id === 'W-EUCLID'
            ? ['Public Domain Classics', 'Open Science Collective']
            : ['Open Science Collective'],
        doc,
        sources,
      };
    }),
    curators_queried:
      previewCurators.length +
      previewOpdsCatalogs.filter((c) => c.enabled).length +
      previewNostrRelays.filter((r) => r.enabled && r.nip35_enabled).length,
    total_candidates_matched: filtered.length,
    has_more: offset + limit < filtered.length,
    telemetry: {
      chunks_requested: 4,
      mem_cache_hits: 1,
      disk_cache_hits: 0,
      remote_fetches: 3,
      remote_bytes_fetched: 393_216,
      total_index_bytes: 1_572_864,
    },
    language_facets,
    format_facets,
  };
}

export async function listCurators(): Promise<CuratorSubscription[]> {
  if (isTauriRuntime()) {
    return invoke<CuratorSubscription[]>('list_curators');
  }
  return [...previewCurators];
}

export async function addCuratorSubscription(req: {
  alias: string;
  key_or_policy: string;
  trust_priority: number;
  local_shard_dir: string | null;
  nostr_relays: string[];
  mirror_urls: string[];
}): Promise<CuratorSubscription[]> {
  if (isTauriRuntime()) {
    return invoke<CuratorSubscription[]>('add_curator_subscription', { req });
  }
  previewCurators = [
    ...previewCurators.filter((c) => c.alias !== req.alias),
    {
      alias: req.alias,
      governance: { mode: 'single_key', public_key: req.key_or_policy },
      trust_priority: req.trust_priority,
      enabled: true,
      dht_salt: 'dlib:v1',
      nostr_relays: req.nostr_relays,
      mirror_urls: req.mirror_urls,
      last_seen_sequence: 1,
      local_shard_dir: req.local_shard_dir,
    },
  ];
  return [...previewCurators];
}

export async function removeCuratorSubscription(aliasOrId: string): Promise<CuratorSubscription[]> {
  if (isTauriRuntime()) {
    return invoke<CuratorSubscription[]>('remove_curator_subscription', { aliasOrId });
  }
  previewCurators = previewCurators.filter((c) => c.alias !== aliasOrId);
  return [...previewCurators];
}

export async function startDownload(
  doc: CatalogDocument,
  fallbackSources: WorkMirrorSource[] = []
): Promise<DownloadJob> {
  if (isTauriRuntime()) {
    return invoke<DownloadJob>('start_download', {
      request: {
        doc,
        hot_v2_torrent_path: null,
        hot_peers: [],
        cold_peers: [],
        cold_torrent_path: null,
        fallback_sources: fallbackSources,
      },
    });
  }
  const sha = doc.file_sha256 ?? `preview-${doc.work_cluster_id}`;
  const entry: CachedBookEntry = {
    file_sha256: sha,
    work_cluster_id: doc.work_cluster_id,
    title: doc.title,
    author: doc.author,
    format: doc.format,
    language: doc.language,
    year: doc.year,
    size_bytes: doc.filesize,
    bt2_merkle_root: doc.bt2_merkle_root,
    v2_infohash: doc.v2_infohash,
    v2_torrent_path: null,
    file_path: `/cache/${sha}.${doc.format}`,
    acquired_at: Math.floor(Date.now() / 1000),
    last_accessed_at: Math.floor(Date.now() / 1000),
    pinned_by_user: false,
    seeding_active: previewSettings.background_seeding_enabled,
    bytes_uploaded: 0,
    source_tier: 'hot-v2',
  };
  previewBooks = [entry, ...previewBooks.filter((b) => b.file_sha256 !== sha)];
  return {
    job_id: `dl-${Date.now()}`,
    title: doc.title,
    author: doc.author,
    format: doc.format,
    target_sha256: sha,
    state: 'completed',
    progress_percent: 100,
    source_tier: 'hot-v2',
    error: null,
    completed_book: entry,
    updated_at: Math.floor(Date.now() / 1000),
  };
}

export async function listLocalLibrary(): Promise<CachedBookEntry[]> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry[]>('list_local_library');
  }
  return [...previewBooks];
}

export async function togglePinBook(fileSha256: string, pinned: boolean): Promise<CachedBookEntry> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry>('toggle_pin_book', { fileSha256, pinned });
  }
  previewBooks = previewBooks.map((b) =>
    b.file_sha256 === fileSha256 ? { ...b, pinned_by_user: pinned } : b
  );
  return previewBooks.find((b) => b.file_sha256 === fileSha256)!;
}

export async function deleteLocalBook(fileSha256: string): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>('delete_local_book', { fileSha256 });
  }
  previewBooks = previewBooks.filter((b) => b.file_sha256 !== fileSha256);
  return true;
}

export async function importLocalBook(req: {
  path: string;
  title: string | null;
  author: string | null;
  language: string | null;
  year: number | null;
}): Promise<CachedBookEntry> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry>('import_local_book', { req });
  }
  throw new Error('Local disk import requires the native Tauri v2 desktop/mobile app.');
}

export async function openEpubBook(fileSha256: string): Promise<ParsedEpubBook> {
  if (isTauriRuntime()) {
    return invoke<ParsedEpubBook>('open_epub_book', { fileSha256 });
  }
  return {
    title: 'The Elements of Euclid (Verified Critical Edition)',
    author: 'Euclid of Alexandria',
    language: 'en',
    total_words: 64,
    chapters: [
      {
        index: 0,
        id: 'ch1',
        href: 'OEBPS/ch1.xhtml',
        title: 'Book I: Definitions',
        body_html:
          '<h1>Book I: Definitions</h1><p>A point is that which has no part. A line is breadthless length. The extremities of a line are points.</p><p>A straight line is a line which lies evenly with the points on itself.</p>',
        word_count: 34,
      },
      {
        index: 1,
        id: 'ch2',
        href: 'OEBPS/ch2.xhtml',
        title: 'Book I: Postulates & Proposition 47',
        body_html:
          '<h1>Book I: Postulates &amp; Proposition 47</h1><p>Let the following be postulated: to draw a straight line from any point to any point; and to describe a circle of radius <span class="rbook-math-inline" data-math-syntax="latex">r &gt; 0</span> with any centre <span class="rbook-math-inline" data-math-syntax="latex">(x_0, y_0) \\in \\R^2</span>.</p><div class="rbook-math-block" data-math-syntax="latex">a^2 + b^2 = c^2 \\quad \\Longleftrightarrow \\quad \\int_0^{\\pi} \\sin(x)\\dd x = 2<span class="rbook-math-label">(I.47)</span></div><p>In Typst notation, the harmonic series satisfies <span class="rbook-math-inline" data-math-syntax="typst">sum_(n=1)^oo frac(1, n^2) = pi^2 / 6</span>.</p>',
        word_count: 48,
      },
    ],
  };
}

export async function openReadableBook(fileSha256: string): Promise<ParsedEpubBook> {
  if (isTauriRuntime()) {
    return invoke<ParsedEpubBook>('open_readable_book', { fileSha256 });
  }
  return openEpubBook(fileSha256);
}

export async function inspectCbzBook(fileSha256: string): Promise<ParsedComicBook> {
  if (isTauriRuntime()) {
    return invoke<ParsedComicBook>('inspect_cbz_book', { fileSha256 });
  }
  throw new Error('CBZ comic archive inspection requires the native Tauri v2 backend.');
}

export async function readCbzPageBase64(
  fileSha256: string,
  pageIndex: number
): Promise<ComicPagePayload> {
  if (isTauriRuntime()) {
    return invoke<ComicPagePayload>('read_cbz_page_base64', { fileSha256, pageIndex });
  }
  throw new Error('CBZ page streaming requires the native Tauri v2 backend.');
}

export async function openBookExternal(fileSha256: string): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>('open_book_external', { fileSha256 });
  }
  throw new Error('Opening a book in your native system viewer requires the desktop Tauri v2 app.');
}

export async function readPdfBase64(fileSha256: string): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>('read_pdf_base64', { fileSha256 });
  }
  throw new Error('PDF binary streaming requires the native Tauri v2 backend.');
}

export async function saveReadingProgress(progress: ReadingProgress): Promise<ReadingProgress> {
  if (isTauriRuntime()) {
    return invoke<ReadingProgress>('save_reading_progress', { progress });
  }
  const key = progress.file_sha256.toLowerCase();
  const clampedScroll = Number.isFinite(progress.scroll_ratio)
    ? Math.max(0, Math.min(1, progress.scroll_ratio))
    : 0;
  let pct = progress.progress_percent ?? null;
  if (pct === null || !Number.isFinite(pct)) {
    if (progress.total_pages && progress.total_pages > 0) {
      pct = Math.max(0, Math.min(100, (Math.min(progress.pdf_page, progress.total_pages) / progress.total_pages) * 100));
    } else if (progress.total_chapters && progress.total_chapters > 0) {
      const ch = Math.min(progress.chapter_index, Math.max(0, progress.total_chapters - 1));
      pct = Math.max(0, Math.min(100, ((ch + clampedScroll) / progress.total_chapters) * 100));
    }
  }
  const saved: ReadingProgress = {
    ...progress,
    file_sha256: key,
    scroll_ratio: clampedScroll,
    progress_percent: pct,
    updated_at: Math.floor(Date.now() / 1000),
  };
  previewProgress.set(key, saved);
  return saved;
}

export async function getReadingProgress(fileSha256: string): Promise<ReadingProgress | null> {
  if (isTauriRuntime()) {
    return invoke<ReadingProgress | null>('get_reading_progress', { fileSha256 });
  }
  return previewProgress.get(fileSha256.toLowerCase()) ?? null;
}

export async function listReadingProgress(): Promise<Record<string, ReadingProgress>> {
  if (isTauriRuntime()) {
    return invoke<Record<string, ReadingProgress>>('list_reading_progress');
  }
  const out: Record<string, ReadingProgress> = {};
  for (const [k, v] of previewProgress.entries()) {
    out[k] = v;
  }
  return out;
}

export async function listBookAnnotations(fileSha256: string): Promise<BookAnnotation[]> {
  if (isTauriRuntime()) {
    return invoke<BookAnnotation[]>('list_book_annotations', { fileSha256 });
  }
  return [...(previewAnnotations.get(fileSha256.toLowerCase()) ?? [])];
}

export async function listAnnotationCounts(): Promise<Record<string, number>> {
  if (isTauriRuntime()) {
    return invoke<Record<string, number>>('list_annotation_counts');
  }
  const out: Record<string, number> = {};
  for (const [k, list] of previewAnnotations.entries()) {
    if (list.length > 0) out[k] = list.length;
  }
  return out;
}

export async function saveBookAnnotation(request: SaveAnnotationRequest): Promise<BookAnnotation> {
  if (isTauriRuntime()) {
    return invoke<BookAnnotation>('save_book_annotation', { request });
  }
  const key = request.file_sha256.toLowerCase();
  const list = previewAnnotations.get(key) ?? [];
  const now = Math.floor(Date.now() / 1000);
  const existingIdx = request.id ? list.findIndex((a) => a.id === request.id) : -1;
  let saved: BookAnnotation;
  if (existingIdx >= 0) {
    saved = {
      ...list[existingIdx],
      color: request.color,
      note: request.note.trim(),
      chapter_title: request.chapter_title.trim() || list[existingIdx].chapter_title,
      updated_at: now,
    };
    list[existingIdx] = saved;
  } else {
    saved = {
      id: request.id?.trim() || `ann-preview-${Date.now()}-${previewAnnotationSeq++}`,
      file_sha256: key,
      chapter_index: request.chapter_index,
      chapter_title: request.chapter_title.trim(),
      quote: request.quote.trim(),
      prefix_context: request.prefix_context,
      suffix_context: request.suffix_context,
      color: request.color,
      note: request.note.trim(),
      created_at: now,
      updated_at: now,
    };
    list.push(saved);
  }
  list.sort(
    (a, b) =>
      a.chapter_index - b.chapter_index ||
      a.created_at - b.created_at ||
      a.id.localeCompare(b.id)
  );
  previewAnnotations.set(key, list);
  return saved;
}

export async function deleteBookAnnotation(
  fileSha256: string,
  annotationId: string
): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>('delete_book_annotation', { fileSha256, annotationId });
  }
  const key = fileSha256.toLowerCase();
  const list = previewAnnotations.get(key);
  if (!list) return false;
  const next = list.filter((a) => a.id !== annotationId);
  if (next.length === list.length) return false;
  if (next.length === 0) previewAnnotations.delete(key);
  else previewAnnotations.set(key, next);
  return true;
}

export async function exportBookAnnotations(
  fileSha256: string,
  format: 'md' | 'json',
  outputPath: string | null = null,
  titleOverride: string | null = null,
  authorOverride: string | null = null
): Promise<ExportedAnnotationsResult> {
  if (isTauriRuntime()) {
    return invoke<ExportedAnnotationsResult>('export_book_annotations', {
      fileSha256,
      format,
      outputPath,
      titleOverride,
      authorOverride,
    });
  }
  const key = fileSha256.toLowerCase();
  const book = previewBooks.find((b) => b.file_sha256.toLowerCase() === key);
  const title = titleOverride?.trim() || book?.title || 'Untitled Book';
  const author = authorOverride?.trim() || book?.author || null;
  const annotations = previewAnnotations.get(key) ?? [];
  let content: string;
  if (format === 'json') {
    content =
      JSON.stringify(
        {
          schema_version: 1,
          exported_at: Math.floor(Date.now() / 1000),
          file_sha256: key,
          title,
          ...(author ? { author } : {}),
          annotation_count: annotations.length,
          annotations,
        },
        null,
        2
      ) + '\n';
  } else {
    const lines = [`# ${title} — Reading Notes & Highlights`, ''];
    if (author) lines.push(`- **Author**: ${author}`);
    lines.push(`- **SHA-256**: \`${key}\``);
    lines.push(`- **Highlights**: ${annotations.length}`, '');
    if (annotations.length === 0) {
      lines.push('_No highlights or notes saved for this book yet._');
    } else {
      let curCh = -1;
      for (const ann of annotations) {
        if (ann.chapter_index !== curCh) {
          curCh = ann.chapter_index;
          lines.push(`## ${ann.chapter_title || `Chapter ${ann.chapter_index + 1}`}`, '');
        }
        for (const qLine of ann.quote.split(/\r?\n/)) {
          lines.push(`> ${qLine}`);
        }
        lines.push('');
        const colorLabel = ann.color.charAt(0).toUpperCase() + ann.color.slice(1);
        if (ann.note.trim()) {
          lines.push(`**Note (${colorLabel}):** ${ann.note.trim()}`, '');
        } else {
          lines.push(`_Highlight: ${colorLabel}_`, '');
        }
        lines.push('---', '');
      }
    }
    content = lines.join('\n') + '\n';
  }
  const safeStem = title.replace(/[^a-zA-Z0-9._-]+/g, '_').slice(0, 64) || 'book';
  return {
    format,
    output_path: outputPath ?? `/Exports/${safeStem}_notes.${format}`,
    byte_len: new TextEncoder().encode(content).length,
    annotation_count: annotations.length,
    content,
  };
}

export async function startWifiSync(
  port: number | null,
  requirePin: boolean | null
): Promise<WifiSyncStatus> {
  if (isTauriRuntime()) {
    return invoke<WifiSyncStatus>('start_wifi_sync', { port, requirePin });
  }
  const p = port && port > 0 ? port : 8088;
  const pin = requirePin === false ? null : '482910';
  previewWifi = {
    running: true,
    bind_addr: `0.0.0.0:${p}`,
    lan_ip: '192.168.1.42',
    port: p,
    portal_url: pin ? `http://192.168.1.42:${p}/?pin=${pin}` : `http://192.168.1.42:${p}/`,
    opds_url: pin ? `http://192.168.1.42:${p}/opds?pin=${pin}` : `http://192.168.1.42:${p}/opds`,
    pin,
    books_available: previewBooks.length,
  };
  return previewWifi;
}

export async function stopWifiSync(): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>('stop_wifi_sync');
  }
  previewWifi = null;
  return true;
}

export async function updateSettings(settings: ReaderSettings): Promise<AppStatusSnapshot> {
  if (isTauriRuntime()) {
    return invoke<AppStatusSnapshot>('update_settings', { settings });
  }
  previewSettings = settings;
  return getAppStatus();
}

export async function setUiLocale(locale: string): Promise<AppStatusSnapshot> {
  if (isTauriRuntime()) {
    return invoke<AppStatusSnapshot>('set_ui_locale', { locale });
  }
  previewSettings = { ...previewSettings, ui_locale: locale || 'auto' };
  return getAppStatus();
}

export async function seedSampleCatalog(): Promise<SampleBootstrapResult> {
  if (isTauriRuntime()) {
    return invoke<SampleBootstrapResult>('seed_sample_catalog');
  }
  return {
    curators_added: previewCurators.length,
    books_imported: previewBooks.length,
    shard_dir: '/preview/sample_public_domain',
  };
}

export async function takePendingDeepLinks(): Promise<string[]> {
  if (isTauriRuntime()) {
    return invoke<string[]>('take_pending_deep_links');
  }
  return [];
}

export async function listenDeepLinks(
  handler: (uri: string) => void
): Promise<UnlistenFn | null> {
  if (!isTauriRuntime()) {
    return null;
  }
  return listen<string>('raivo-deep-link', (event) => {
    if (typeof event.payload === 'string' && event.payload.trim()) {
      handler(event.payload.trim());
    }
  });
}

export async function takePendingOpenFiles(): Promise<string[]> {
  if (isTauriRuntime()) {
    return invoke<string[]>('take_pending_open_files');
  }
  return [];
}

export async function listenOpenFiles(
  handler: (paths: string[]) => void
): Promise<UnlistenFn | null> {
  if (!isTauriRuntime()) {
    return null;
  }
  return listen<string[]>('raivo-open-files', (event) => {
    if (Array.isArray(event.payload)) {
      const cleaned = event.payload
        .filter((p): p is string => typeof p === 'string' && p.trim().length > 0)
        .map((p) => p.trim());
      if (cleaned.length > 0) {
        handler(cleaned);
      }
    }
  });
}

export type WindowFileDropEvent =
  | { type: 'enter'; paths: string[] }
  | { type: 'over' }
  | { type: 'drop'; paths: string[] }
  | { type: 'leave' };

export async function listenWindowFileDrop(
  handler: (ev: WindowFileDropEvent) => void
): Promise<UnlistenFn | null> {
  if (!isTauriRuntime()) {
    return null;
  }
  const win = getCurrentWebviewWindow();
  return win.onDragDropEvent((event) => {
    const payload = event.payload;
    if (payload.type === 'enter') {
      handler({ type: 'enter', paths: payload.paths ?? [] });
    } else if (payload.type === 'over') {
      handler({ type: 'over' });
    } else if (payload.type === 'drop') {
      handler({ type: 'drop', paths: payload.paths ?? [] });
    } else {
      handler({ type: 'leave' });
    }
  });
}

export async function previewCuratorInput(input: string): Promise<CuratorImportPreview> {
  if (isTauriRuntime()) {
    return invoke<CuratorImportPreview>('preview_curator_input', { input });
  }
  const trimmed = input.trim();
  if (trimmed.startsWith('{')) {
    const pack = JSON.parse(trimmed) as CuratorPack;
    return { kind: 'pack', source_url: null, pack };
  }
  if (trimmed.toLowerCase().startsWith('raivo://subscribe?')) {
    const params = new URLSearchParams(trimmed.slice('raivo://subscribe?'.length));
    const alias = params.get('alias') ?? params.get('name') ?? 'Community Curator';
    const pk = params.get('pk') ?? params.get('key') ?? 'pk:preview';
    return {
      kind: 'single_invite',
      canonical_id: pk,
      invite: {
        alias,
        governance: { mode: 'single_key', public_key: pk },
        description: params.get('desc'),
        trust_priority: Number(params.get('priority') ?? '50') || 50,
        dht_salt: params.get('salt') ?? 'dlib:v1',
        nostr_relays: params.getAll('relay'),
        mirror_urls: params.getAll('mirror'),
        local_shard_dir: null,
      },
    };
  }
  throw new Error('Paste a raivo://subscribe?... link, a Curator Pack URL, or Curator Pack JSON.');
}

export async function confirmSubscribeInvite(
  invite: CuratorInvite
): Promise<CuratorSubscription[]> {
  if (isTauriRuntime()) {
    return invoke<CuratorSubscription[]>('confirm_subscribe_invite', { invite });
  }
  previewCurators = [
    ...previewCurators.filter((c) => c.alias !== invite.alias),
    {
      alias: invite.alias,
      governance: invite.governance,
      trust_priority: invite.trust_priority,
      enabled: true,
      dht_salt: invite.dht_salt,
      nostr_relays: invite.nostr_relays,
      mirror_urls: invite.mirror_urls,
      last_seen_sequence: 0,
      local_shard_dir: invite.local_shard_dir ?? null,
    },
  ];
  return [...previewCurators];
}

export async function confirmImportCuratorPack(
  pack: CuratorPack,
  selectedCanonicalIds: string[] | null = null
): Promise<PackImportReport> {
  if (isTauriRuntime()) {
    return invoke<PackImportReport>('confirm_import_curator_pack', {
      pack,
      selectedCanonicalIds,
    });
  }
  for (const inv of pack.curators) {
    await confirmSubscribeInvite(inv);
  }
  return {
    pack_name: pack.pack_name,
    curators_imported: pack.curators.length,
    subscriptions: [...previewCurators],
  };
}

export async function exportCuratorInvite(aliasOrId: string): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>('export_curator_invite', { aliasOrId });
  }
  const sub = previewCurators.find((c) => c.alias === aliasOrId);
  if (!sub) throw new Error(`Curator "${aliasOrId}" not found.`);
  const pk = sub.governance.mode === 'single_key' ? sub.governance.public_key : 'quorum';
  return `raivo://subscribe?alias=${encodeURIComponent(sub.alias)}&pk=${encodeURIComponent(pk)}`;
}

export async function exportCuratorPack(
  packName: string,
  description: string | null = null
): Promise<CuratorPack> {
  if (isTauriRuntime()) {
    return invoke<CuratorPack>('export_curator_pack', { packName, description });
  }
  return {
    schema_version: 1,
    pack_name: packName,
    description,
    maintainer: null,
    updated_at: Math.floor(Date.now() / 1000),
    curators: previewCurators.map((c) => ({
      alias: c.alias,
      governance: c.governance,
      description: null,
      trust_priority: c.trust_priority,
      dht_salt: c.dht_salt,
      nostr_relays: c.nostr_relays,
      mirror_urls: c.mirror_urls,
      local_shard_dir: c.local_shard_dir,
    })),
  };
}

export async function listRecommendedCurators(): Promise<DiscoveredCurator[]> {
  if (isTauriRuntime()) {
    return invoke<DiscoveredCurator[]>('list_recommended_curators');
  }
  return [...previewRecommended];
}

export async function subscribeRecommendedCurator(
  canonicalId: string
): Promise<CuratorSubscription[]> {
  if (isTauriRuntime()) {
    return invoke<CuratorSubscription[]>('subscribe_recommended_curator', { canonicalId });
  }
  const rec = previewRecommended.find((r) => r.canonical_id === canonicalId);
  if (!rec) throw new Error('Recommended curator not found.');
  previewRecommended = previewRecommended.map((r) =>
    r.canonical_id === canonicalId ? { ...r, already_subscribed: true } : r
  );
  return confirmSubscribeInvite({
    alias: rec.alias,
    governance: rec.governance,
    description: rec.description ?? null,
    trust_priority: rec.suggested_priority,
    dht_salt: 'dlib:v1',
    nostr_relays: rec.nostr_relays,
    mirror_urls: rec.mirror_urls,
    local_shard_dir: rec.local_shard_dir ?? null,
  });
}

export async function getStarterCatalogInfo(): Promise<StarterCatalogInfo> {
  if (isTauriRuntime()) {
    return invoke<StarterCatalogInfo>('get_starter_catalog_info');
  }
  const already = previewCurators.some((c) => c.alias === 'Raivo Public-Domain Starter');
  return {
    canonical_id: 'pk:previewstartercatalog',
    pack_url: 'https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json',
    already_subscribed: already,
    invite: {
      alias: 'Raivo Public-Domain Starter',
      governance: { mode: 'single_key', public_key: 'pk:previewstartercatalog' },
      description:
        'Opt-in public-domain starter catalog (~78k Project Gutenberg EPUBs + ~3k arXiv open-access STEM PDFs). 1-click removable.',
      trust_priority: 75,
      dht_salt: 'dlib:v1',
      nostr_relays: [],
      mirror_urls: ['https://raviolli1.github.io/Raivo-Archive/catalog'],
      local_shard_dir: null,
    },
  };
}

export async function enableStarterCatalog(): Promise<CuratorSyncSummary> {
  if (isTauriRuntime()) {
    return invoke<CuratorSyncSummary>('enable_starter_catalog');
  }
  const info = await getStarterCatalogInfo();
  await confirmSubscribeInvite(info.invite);
  return {
    synced_count: 1,
    failed_count: 0,
    results: [
      {
        alias: info.invite.alias,
        curator_id: info.canonical_id,
        synced: true,
        sequence: 1,
        winning_transport: 'https-mirror',
        manifest_sha256: 'preview',
        error: null,
      },
    ],
  };
}

export async function syncCurators(): Promise<CuratorSyncSummary> {
  if (isTauriRuntime()) {
    return invoke<CuratorSyncSummary>('sync_curators');
  }
  return {
    synced_count: previewCurators.length,
    failed_count: 0,
    results: previewCurators.map((c) => ({
      alias: c.alias,
      curator_id: c.alias,
      synced: true,
      sequence: c.last_seen_sequence,
      winning_transport: c.local_shard_dir ? 'local-shard' : 'https-mirror',
      manifest_sha256: null,
      error: null,
    })),
  };
}

export async function setBooksStorageDir(
  newDir: string | null,
  migrateExisting: boolean
): Promise<StorageLocationUpdate> {
  if (isTauriRuntime()) {
    return invoke<StorageLocationUpdate>('set_books_storage_dir', {
      newDir,
      migrateExisting,
    });
  }
  const normalized = newDir?.trim() ? newDir.trim() : null;
  previewSettings = { ...previewSettings, books_storage_dir: normalized };
  const st = await getAppStatus();
  return {
    effective_books_dir: st.effective_books_dir,
    is_custom: normalized !== null,
    books_moved: migrateExisting ? previewBooks.length : 0,
    status: st,
  };
}

export async function pickBooksStorageFolder(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_books_storage_folder');
  }
  return '/Books/Raivo-Archive';
}

export async function openBooksFolder(): Promise<void> {
  if (isTauriRuntime()) {
    return invoke<void>('open_books_folder');
  }
}

export async function checkForUpdates(): Promise<UpdateCheckResult> {
  if (isTauriRuntime()) {
    return invoke<UpdateCheckResult>('check_for_updates');
  }
  return {
    current_version: '0.5.0',
    latest_version: '0.5.0',
    latest_tag: 'v0.5.0',
    update_available: false,
    release_url: 'https://github.com/Raviolli1/Raivo-Archive/releases/tag/v0.5.0',
    release_notes: 'Preview mode — running the latest version.',
    published_at: new Date().toISOString(),
    installer_asset_name: 'Raivo.Archive_0.5.0_x64_en-US.msi',
    installer_download_url:
      'https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.5.0/Raivo.Archive_0.5.0_x64_en-US.msi',
    installer_size_bytes: 11_894_784,
    checksums_url:
      'https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.5.0/SHA256SUMS.txt',
    direct_install_supported: false,
    checked_at: Math.floor(Date.now() / 1000),
  };
}

export async function installLatestUpdate(
  update: UpdateCheckResult
): Promise<UpdateInstallOutcome> {
  if (isTauriRuntime()) {
    return invoke<UpdateInstallOutcome>('install_latest_update', { update });
  }
  return {
    mode: 'opened_release_page',
    message: `Opened GitHub Release ${update.latest_tag}.`,
    installer_path: null,
    sha256_hex: null,
  };
}

export async function openReleasePage(url: string): Promise<void> {
  if (isTauriRuntime()) {
    return invoke<void>('open_release_page', { url });
  }
  window.open(url, '_blank', 'noopener,noreferrer');
}

export async function listOpdsCatalogs(): Promise<OpdsCatalogView[]> {
  if (isTauriRuntime()) {
    return invoke<OpdsCatalogView[]>('list_opds_catalogs');
  }
  return [...previewOpdsCatalogs];
}

export async function listOpdsPresets(): Promise<OpdsCatalogPreset[]> {
  if (isTauriRuntime()) {
    return invoke<OpdsCatalogPreset[]>('list_opds_presets');
  }
  const presets: Omit<OpdsCatalogPreset, 'already_added'>[] = [
    {
      id: 'manybooks-opds',
      alias: 'ManyBooks Public Domain',
      url: 'https://manybooks.net/opds/index.php',
      search_template: 'https://manybooks.net/opds/search?q={searchTerms}',
      feed_format: 'opds-1.2',
      description:
        '50,000+ free public-domain and Creative Commons EPUBs with instant live OPDS 1.2 search.',
      requires_auth: false,
    },
    {
      id: 'gutenberg-opds',
      alias: 'Project Gutenberg Live OPDS',
      url: 'https://www.gutenberg.org/ebooks/search.opds/?query={searchTerms}',
      search_template: 'https://www.gutenberg.org/ebooks/search.opds/?query={searchTerms}',
      feed_format: 'opds-1.2',
      description:
        'Live Project Gutenberg OPDS 1.2 search catalog with automatic 1-hop EPUB acquisition.',
      requires_auth: false,
    },
    {
      id: 'openlibrary-opds',
      alias: 'Open Library (OPDS 2.0)',
      url: 'https://openlibrary.org/opds',
      search_template: 'https://openlibrary.org/opds/search{?query,language,mode,media_type,limit}',
      feed_format: 'opds-2.0',
      description: 'Internet Archive Open Library Readium OPDS 2.0 JSON catalog.',
      requires_auth: false,
    },
    {
      id: 'standard-ebooks-opds',
      alias: 'Standard Ebooks (Patrons OPDS)',
      url: 'https://standardebooks.org/feeds/opds',
      search_template: null,
      feed_format: 'opds-1.2',
      description:
        'Carefully typeset public-domain EPUBs. Requires a Standard Ebooks Patrons Circle email in Username.',
      requires_auth: true,
    },
  ];
  return presets.map((p) => ({
    ...p,
    already_added: previewOpdsCatalogs.some((c) => c.id === p.id || c.url === p.url),
  }));
}

export async function addOpdsCatalog(req: {
  id?: string | null;
  alias?: string | null;
  url: string;
  search_template?: string | null;
  feed_format?: string | null;
  username?: string | null;
  password?: string | null;
}): Promise<OpdsCatalogView[]> {
  if (isTauriRuntime()) {
    return invoke<OpdsCatalogView[]>('add_opds_catalog', {
      req: {
        id: req.id ?? null,
        alias: req.alias ?? null,
        url: req.url,
        search_template: req.search_template ?? null,
        feed_format: req.feed_format ?? null,
        username: req.username ?? null,
        password: req.password ?? null,
      },
    });
  }
  const id = req.id ?? `opds-${previewOpdsCatalogs.length + 1}`;
  const entry: OpdsCatalogView = {
    id,
    alias: req.alias?.trim() || req.url.replace(/^https?:\/\//, '').split('/')[0] || 'OPDS Library',
    url: req.url.trim(),
    search_template: req.search_template ?? null,
    feed_format: req.feed_format ?? 'opds-1.2',
    enabled: true,
    trust_priority: 55,
    username: req.username?.trim() || null,
    has_credentials: Boolean(req.username?.trim()),
    last_checked_at: Math.floor(Date.now() / 1000),
    last_error: null,
  };
  previewOpdsCatalogs = [
    ...previewOpdsCatalogs.filter((c) => c.id !== entry.id && c.url !== entry.url),
    entry,
  ];
  return [...previewOpdsCatalogs];
}

export async function toggleOpdsCatalog(
  idOrAlias: string,
  enabled: boolean
): Promise<OpdsCatalogView[]> {
  if (isTauriRuntime()) {
    return invoke<OpdsCatalogView[]>('toggle_opds_catalog', { idOrAlias, enabled });
  }
  previewOpdsCatalogs = previewOpdsCatalogs.map((c) =>
    c.id === idOrAlias || c.alias === idOrAlias ? { ...c, enabled } : c
  );
  return [...previewOpdsCatalogs];
}

export async function removeOpdsCatalog(idOrAlias: string): Promise<OpdsCatalogView[]> {
  if (isTauriRuntime()) {
    return invoke<OpdsCatalogView[]>('remove_opds_catalog', { idOrAlias });
  }
  previewOpdsCatalogs = previewOpdsCatalogs.filter(
    (c) => c.id !== idOrAlias && c.alias !== idOrAlias
  );
  return [...previewOpdsCatalogs];
}

export async function listNostrRelays(): Promise<NostrRelaySubscription[]> {
  if (isTauriRuntime()) {
    return invoke<NostrRelaySubscription[]>('list_nostr_relays');
  }
  return [...previewNostrRelays];
}

export async function listNostrRelayPresets(): Promise<NostrRelayPreset[]> {
  if (isTauriRuntime()) {
    return invoke<NostrRelayPreset[]>('list_nostr_relay_presets');
  }
  const presets: Omit<NostrRelayPreset, 'already_added'>[] = [
    {
      id: 'ditto-pub',
      alias: 'Ditto Search Relay',
      url: 'wss://relay.ditto.pub',
      description:
        'Public NIP-50 full-text search relay carrying live NIP-35 EPUB/PDF torrents and free Community Curator Directory listings.',
      supports_nip50: true,
    },
    {
      id: 'nos-lol',
      alias: 'nos.lol',
      url: 'wss://nos.lol',
      description:
        'High-reliability public Nostr relay for NIP-35 torrent feeds and decentralized Raivo Curator announcements.',
      supports_nip50: false,
    },
    {
      id: 'primal-net',
      alias: 'Primal Public Relay',
      url: 'wss://relay.primal.net',
      description:
        'Fast global public relay mirroring NIP-35 torrent events and community directory listings.',
      supports_nip50: false,
    },
    {
      id: 'snort-social',
      alias: 'Snort Relay',
      url: 'wss://relay.snort.social',
      description:
        'European public Nostr relay providing redundant NIP-35 torrent & directory discovery.',
      supports_nip50: false,
    },
  ];
  return presets.map((p) => ({
    ...p,
    already_added: previewNostrRelays.some(
      (r) => r.id === p.id || r.url.toLowerCase() === p.url.toLowerCase()
    ),
  }));
}

export async function getNostrIdentity(): Promise<NostrIdentityView> {
  if (isTauriRuntime()) {
    return invoke<NostrIdentityView>('get_nostr_identity');
  }
  return previewNostrIdentity;
}

export async function addNostrRelay(req: {
  id?: string | null;
  alias?: string | null;
  url: string;
  nip35_enabled?: boolean;
  directory_enabled?: boolean;
  books_only?: boolean;
  supports_nip50_hint?: boolean | null;
}): Promise<NostrRelaySubscription[]> {
  if (isTauriRuntime()) {
    return invoke<NostrRelaySubscription[]>('add_nostr_relay', {
      req: {
        id: req.id ?? null,
        alias: req.alias ?? null,
        url: req.url,
        nip35_enabled: req.nip35_enabled ?? true,
        directory_enabled: req.directory_enabled ?? true,
        books_only: req.books_only ?? true,
        supports_nip50_hint: req.supports_nip50_hint ?? null,
      },
    });
  }
  const id = req.id ?? `nostr-${previewNostrRelays.length + 1}`;
  const entry: NostrRelaySubscription = {
    id,
    alias: req.alias?.trim() || req.url.replace(/^wss?:\/\//, '').split('/')[0] || 'Nostr Relay',
    url: req.url.trim(),
    enabled: true,
    nip35_enabled: req.nip35_enabled ?? true,
    directory_enabled: req.directory_enabled ?? true,
    supports_nip50: Boolean(req.supports_nip50_hint),
    books_only: req.books_only ?? true,
    trust_priority: 35,
    last_checked_at: Math.floor(Date.now() / 1000),
    last_error: null,
  };
  previewNostrRelays = [
    ...previewNostrRelays.filter(
      (r) => r.id !== entry.id && r.url.toLowerCase() !== entry.url.toLowerCase()
    ),
    entry,
  ];
  return [...previewNostrRelays];
}

export async function updateNostrRelay(req: {
  id: string;
  enabled?: boolean | null;
  nip35_enabled?: boolean | null;
  directory_enabled?: boolean | null;
  books_only?: boolean | null;
}): Promise<NostrRelaySubscription[]> {
  if (isTauriRuntime()) {
    return invoke<NostrRelaySubscription[]>('update_nostr_relay', {
      req: {
        id: req.id,
        enabled: req.enabled ?? null,
        nip35_enabled: req.nip35_enabled ?? null,
        directory_enabled: req.directory_enabled ?? null,
        books_only: req.books_only ?? null,
      },
    });
  }
  previewNostrRelays = previewNostrRelays.map((r) =>
    r.id === req.id
      ? {
          ...r,
          enabled: req.enabled ?? r.enabled,
          nip35_enabled: req.nip35_enabled ?? r.nip35_enabled,
          directory_enabled: req.directory_enabled ?? r.directory_enabled,
          books_only: req.books_only ?? r.books_only,
        }
      : r
  );
  return [...previewNostrRelays];
}

export async function removeNostrRelay(idOrUrl: string): Promise<NostrRelaySubscription[]> {
  if (isTauriRuntime()) {
    return invoke<NostrRelaySubscription[]>('remove_nostr_relay', { idOrUrl });
  }
  previewNostrRelays = previewNostrRelays.filter(
    (r) => r.id !== idOrUrl && r.url.toLowerCase() !== idOrUrl.toLowerCase()
  );
  return [...previewNostrRelays];
}

export async function discoverNostrDirectory(): Promise<NostrDirectoryRefreshReport> {
  if (isTauriRuntime()) {
    return invoke<NostrDirectoryRefreshReport>('discover_nostr_directory');
  }
  const active = previewNostrRelays.filter((r) => r.enabled && r.directory_enabled);
  if (active.length === 0) {
    return { relays_queried: 0, relays_succeeded: 0, relays_failed: [], curators: [] };
  }
  return {
    relays_queried: active.length,
    relays_succeeded: active.length,
    relays_failed: [],
    curators: [
      {
        canonical_id: 'pk:previewnostrcommunitycurator00000000000000000000000000',
        invite: {
          alias: 'Open Mathematics Community (Nostr)',
          governance: { mode: 'single_key', public_key: 'ed25519:1122334455667788' },
          description: 'Community-shared open-access math & physics catalog announced on Nostr.',
          trust_priority: 70,
          dht_salt: 'dlib:v1',
          nostr_relays: active.map((r) => r.url),
          mirror_urls: ['https://math-community.example.org/catalog'],
          local_shard_dir: null,
        },
        announced_by_pubkeys: [previewNostrIdentity.pubkey_hex],
        relays_seen_on: active.map((r) => r.alias),
        latest_created_at: Math.floor(Date.now() / 1000),
        event_id: 'preview-dir-ev-1',
        already_subscribed: previewCurators.some(
          (c) => c.alias === 'Open Mathematics Community (Nostr)'
        ),
      },
    ],
  };
}

export async function publishCuratorToNostr(
  aliasOrId: string,
  descriptionOverride: string | null = null
): Promise<NostrPublishReport> {
  if (isTauriRuntime()) {
    return invoke<NostrPublishReport>('publish_curator_to_nostr', {
      aliasOrId,
      descriptionOverride,
    });
  }
  const active = previewNostrRelays.filter((r) => r.enabled && r.directory_enabled);
  if (active.length === 0) {
    throw new Error('Connect at least one enabled Nostr relay with Directory enabled before publishing.');
  }
  return {
    event_id: `preview-pub-curator-${Date.now()}`,
    publisher_pubkey: previewNostrIdentity.pubkey_hex,
    accepted_relays: active.map((r) => r.alias),
    rejected_relays: [],
  };
}

export async function publishBookToNostr(fileSha256: string): Promise<NostrPublishReport> {
  if (isTauriRuntime()) {
    return invoke<NostrPublishReport>('publish_book_to_nostr', { fileSha256 });
  }
  const active = previewNostrRelays.filter((r) => r.enabled && r.nip35_enabled);
  if (active.length === 0) {
    throw new Error('Connect at least one enabled Nostr relay with NIP-35 enabled before sharing.');
  }
  return {
    event_id: `preview-pub-book-${fileSha256.slice(0, 8)}`,
    publisher_pubkey: previewNostrIdentity.pubkey_hex,
    accepted_relays: active.map((r) => r.alias),
    rejected_relays: [],
  };
}

export interface SwarmTrackerRequestParam {
  input: string;
  alias?: string | null;
  min_seeders?: number | null;
  max_seeders?: number | null;
  match_query?: string | null;
  limit?: number | null;
  sort_rarest_first?: boolean;
}

function buildPreviewSwarmEntries(input: string) {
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

export async function previewSwarmTracker(
  req: SwarmTrackerRequestParam
): Promise<SwarmTrackerPreview> {
  if (isTauriRuntime()) {
    return invoke<SwarmTrackerPreview>('preview_swarm_tracker', {
      req: {
        input: req.input,
        alias: req.alias ?? null,
        min_seeders: req.min_seeders ?? null,
        max_seeders: req.max_seeders ?? null,
        match_query: req.match_query ?? null,
        limit: req.limit ?? null,
        sort_rarest_first: req.sort_rarest_first ?? true,
      },
    });
  }
  const entries = buildPreviewSwarmEntries(req.input);
  if (entries.length === 0) {
    throw new Error('Could not parse any torrent infohashes or magnet URIs in browser preview mode.');
  }
  return {
    total_parsed: entries.length,
    matched_count: entries.length,
    endangered_count: entries.filter((e) => (e.seeders ?? 99) <= 3).length,
    total_bytes: entries.reduce((a, b) => a + b.size_bytes, 0),
    sample_entries: entries.slice(0, 25),
  };
}

export async function importSwarmTrackerCatalog(
  req: SwarmTrackerRequestParam
): Promise<SwarmTrackerImportReport> {
  if (isTauriRuntime()) {
    return invoke<SwarmTrackerImportReport>('import_swarm_tracker_catalog', {
      req: {
        input: req.input,
        alias: req.alias ?? null,
        min_seeders: req.min_seeders ?? null,
        max_seeders: req.max_seeders ?? null,
        match_query: req.match_query ?? null,
        limit: req.limit ?? null,
        sort_rarest_first: req.sort_rarest_first ?? true,
      },
    });
  }
  const preview = await previewSwarmTracker(req);
  const alias = req.alias?.trim() || 'Imported Swarm Tracker';
  const subs = await addCuratorSubscription({
    alias,
    key_or_policy: `pk:imported-${Date.now()}`,
    trust_priority: 65,
    local_shard_dir: `/local/imported_trackers/${alias.toLowerCase().replace(/[^a-z0-9]+/g, '-')}`,
    nostr_relays: [],
    mirror_urls: [],
  });
  return {
    alias,
    entries_imported: preview.matched_count,
    shard_dir: `/local/imported_trackers/${alias.toLowerCase().replace(/[^a-z0-9]+/g, '-')}`,
    subscriptions: subs,
  };
}

export async function exportSwarmTrackerPinCatalog(
  req: SwarmTrackerRequestParam
): Promise<PinCatalogFile> {
  if (isTauriRuntime()) {
    return invoke<PinCatalogFile>('export_swarm_tracker_pin_catalog', {
      req: {
        input: req.input,
        alias: req.alias ?? null,
        min_seeders: req.min_seeders ?? null,
        max_seeders: req.max_seeders ?? null,
        match_query: req.match_query ?? null,
        limit: req.limit ?? null,
        sort_rarest_first: req.sort_rarest_first ?? true,
      },
    });
  }
  const preview = await previewSwarmTracker(req);
  return {
    schema_version: 1,
    candidates: preview.sample_entries.map((e) => ({
      shard_id: e.name,
      infohash: e.infohash_v2 ?? e.infohash_v1 ?? '',
      size_bytes: e.size_bytes || 50 * 1024 * 1024,
      tier: 'community_shard',
      torrent_path: null,
      magnet_uri: e.magnet_uri ?? null,
      web_seeds: e.web_seeds ?? [],
      direct_peers: [],
    })),
  };
}

let previewPublishedShards: PublishedShardProfile[] = [];

function slugifyPreview(raw: string): string {
  const s = raw
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 48);
  return s || 'my-curator-shard';
}

function buildMockPublishPreview(req: PublishShardRequest): PublishPreview {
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
      ? previewBooks.filter((b) => b.pinned_by_user)
      : previewBooks;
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

export async function listPublishedShards(): Promise<PublishedShardProfile[]> {
  if (isTauriRuntime()) {
    return invoke<PublishedShardProfile[]>('list_published_shards');
  }
  return [...previewPublishedShards];
}

export async function previewPublishShard(request: PublishShardRequest): Promise<PublishPreview> {
  if (isTauriRuntime()) {
    return invoke<PublishPreview>('preview_publish_shard', { request });
  }
  return buildMockPublishPreview(request);
}

export async function publishCuratorShard(request: PublishShardRequest): Promise<PublishShardResult> {
  if (isTauriRuntime()) {
    return invoke<PublishShardResult>('publish_curator_shard', { request });
  }
  const name = request.name.trim();
  if (!name) {
    throw new Error('Curator / shard name cannot be empty.');
  }
  const preview = buildMockPublishPreview(request);
  if (preview.total_documents === 0) {
    throw new Error('Add at least one book source before publishing.');
  }
  const slug = slugifyPreview(request.slug?.trim() || name);
  const existing = previewPublishedShards.find((p) => p.slug === slug);
  const sequence = request.sequence_override ?? (existing ? existing.last_sequence + 1 : 1);
  const pkarr =
    existing?.pkarr_uri ??
    `pk:preview${slug.replace(/[^a-z0-9]/g, '').padEnd(44, 'a').slice(0, 44)}`;
  const siteDir = request.output_dir?.trim() || `~/.local/share/org.raivoarchive.reader/published_shards/${slug}`;
  const catalogDir = `${siteDir}/catalog`;
  const mirror = request.mirror_url?.trim().replace(/\/+$/, '') || null;
  const inviteUri = `raivo://subscribe?alias=${encodeURIComponent(name)}&pk=${encodeURIComponent(pkarr)}${
    mirror ? `&mirror=${encodeURIComponent(mirror)}` : ''
  }`;
  const now = Math.floor(Date.now() / 1000);
  const profile: PublishedShardProfile = {
    slug,
    name,
    description: request.description ?? null,
    maintainer: request.maintainer ?? null,
    pkarr_uri: pkarr,
    key_path: `~/.local/share/org.raivoarchive.reader/publisher/identities/${slug}.key.json`,
    last_sequence: sequence,
    mirror_url: mirror,
    output_dir: siteDir,
    last_invite_uri: inviteUri,
    last_published_at: now,
    last_doc_count: preview.total_documents,
    last_chunk_count: Math.max(4, preview.total_documents * 2),
    last_index_bytes: Math.max(24576, preview.total_documents * 16384),
  };
  previewPublishedShards = [profile, ...previewPublishedShards.filter((p) => p.slug !== slug)];
  if (request.subscribe_locally) {
    await addCuratorSubscription({
      alias: name,
      key_or_policy: pkarr,
      trust_priority: request.trust_priority ?? 60,
      local_shard_dir: catalogDir,
      nostr_relays: request.nostr_relays,
      mirror_urls: mirror ? [mirror] : [],
    });
  }
  return {
    profile,
    sequence,
    pkarr_uri: pkarr,
    invite_uri: inviteUri,
    base_manifest_sha256: 'a'.repeat(64),
    shard_bt2_uri: request.build_torrent ? `btmh:1220${'b'.repeat(64)}` : null,
    total_documents: preview.total_documents,
    duplicates_merged: preview.duplicates_merged,
    chunk_count: profile.last_chunk_count,
    total_index_bytes: profile.last_index_bytes,
    site_dir: siteDir,
    catalog_dir: catalogDir,
    index_html_path: `${siteDir}/index.html`,
    root_manifest_path: `${catalogDir}/root_manifest.json`,
    pack_path: `${catalogDir}/curator-pack.json`,
    shard_torrent_path: request.build_torrent ? `${catalogDir}/shard.torrent` : null,
    offline_sqlite_path: request.build_offline_sqlite
      ? `${catalogDir}/offline_catalog.sqlite.zst`
      : null,
    library_pin_command: mirror
      ? `library-pin --curator "${mirror}/curator-pack.json" --disk-budget 50GB`
      : `library-pin --curator "${inviteUri}" --disk-budget 50GB`,
    local_books_seeded: request.seed_local_books ? preview.local_files_count : 0,
    subscribed_locally: request.subscribe_locally,
    nostr_publish: null,
    rpk_summary: request.distill_rpk
      ? {
          packs_built: 1,
          books_packed: Math.max(1, preview.local_files_count || preview.total_documents),
          edition_deltas_coded: 0,
          solid_frames_built: 1,
          piece_length: request.rpk_piece_size ?? 262144,
          total_source_bytes: Math.max(1, preview.total_documents) * 840_000,
          total_raw_rbk_bytes: Math.max(1, preview.total_documents) * 410_000,
          total_final_rpk_bytes: Math.max(1, preview.total_documents) * 145_000,
          compression_ratio: 5.79,
          tier2_unique_assets: Math.max(1, preview.total_documents),
          tier2_dedup_bytes_saved: 48_000,
          pinned_codecs: request.rpk_use_zstd_dict !== false
            ? [
                {
                  codec: 'zstd_dict',
                  codec_id: request.rpk_codec_id?.trim() || 'raivo-dict-en-prose-v1',
                  artifact_sha256: 'c'.repeat(64),
                  bt2_infohash: `btmh:1220${'d'.repeat(64)}`,
                  byte_len: 114688,
                  language: 'en',
                  domain: 'prose',
                  mirror_urls: mirror
                    ? [`${mirror}/codecs/${request.rpk_codec_id?.trim() || 'raivo-dict-en-prose-v1'}.zdict`]
                    : [],
                },
              ]
            : [],
          pack_files: [`packs/${slug}-en-prose-0001.rpk`],
        }
      : null,
    warnings: [],
  };
}

export async function pickFolderPath(title?: string): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_folder_path', { title: title ?? null });
  }
  return null;
}

export async function pickCatalogFile(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_catalog_file');
  }
  return null;
}

export async function openLocalFolder(path: string): Promise<void> {
  if (isTauriRuntime()) {
    return invoke<void>('open_local_folder', { path });
  }
}

export async function exportBookEpub3(
  fileSha256: string,
  outputPath: string | null = null
): Promise<ExportedBookFile> {
  if (isTauriRuntime()) {
    return invoke<ExportedBookFile>('export_book_epub3', { fileSha256, outputPath });
  }
  const book = previewBooks.find((b) => b.file_sha256 === fileSha256);
  const title = book?.title ?? 'Raivo Book';
  return {
    format: 'epub',
    output_path: outputPath ?? `~/.local/share/org.raivoarchive.reader/exports/${title}.epub`,
    byte_len: 142_300,
    file_sha256: 'e'.repeat(64),
    title,
  };
}

export async function exportBookHtml(
  fileSha256: string,
  outputPath: string | null = null
): Promise<ExportedBookFile> {
  if (isTauriRuntime()) {
    return invoke<ExportedBookFile>('export_book_html', { fileSha256, outputPath });
  }
  const book = previewBooks.find((b) => b.file_sha256 === fileSha256);
  const title = book?.title ?? 'Raivo Book';
  return {
    format: 'html',
    output_path: outputPath ?? `~/.local/share/org.raivoarchive.reader/exports/${title}.html`,
    byte_len: 98_420,
    file_sha256: 'h'.repeat(64),
    title,
  };
}

export async function inspectRpkPack(rpkPath: string): Promise<RpkPackOverview> {
  if (isTauriRuntime()) {
    return invoke<RpkPackOverview>('inspect_rpk_pack', { rpkPath });
  }
  throw new Error('Inspecting local .rpk solid packs requires the native Tauri v2 app.');
}

export async function openRpkBook(
  rpkPath: string,
  editionIdOrIndex: string
): Promise<ParsedEpubBook> {
  if (isTauriRuntime()) {
    return invoke<ParsedEpubBook>('open_rpk_book', { rpkPath, editionIdOrIndex });
  }
  return openEpubBook(editionIdOrIndex);
}

export async function exportRpkBook(
  rpkPath: string,
  editionIdOrIndex: string,
  format: 'epub' | 'html' | 'rbk',
  outputPath: string | null = null
): Promise<ExportedBookFile> {
  if (isTauriRuntime()) {
    return invoke<ExportedBookFile>('export_rpk_book', {
      rpkPath,
      editionIdOrIndex,
      format,
      outputPath,
    });
  }
  throw new Error('Exporting from local .rpk packs requires the native Tauri v2 app.');
}

export async function importRpkBook(
  rpkPath: string,
  editionIdOrIndex: string
): Promise<CachedBookEntry> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry>('import_rpk_book', { rpkPath, editionIdOrIndex });
  }
  throw new Error('Importing from local .rpk packs requires the native Tauri v2 app.');
}

const previewInstalledCodecs: InstalledCodecInfo[] = [];

export async function installCodecArtifact(
  path: string,
  expectedSha256: string | null = null
): Promise<InstalledCodecInfo> {
  if (isTauriRuntime()) {
    return invoke<InstalledCodecInfo>('install_codec_artifact', { path, expectedSha256 });
  }
  const clean = path.trim();
  const base = clean.split(/[\\/]/).pop() ?? clean;
  const lower = base.toLowerCase();
  const isNeural = lower.endsWith('.rnlm');
  const isZdict = lower.endsWith('.zdict');
  if (!isNeural && !isZdict) {
    throw new Error(`Unsupported codec artifact extension: ${base}`);
  }
  const codecId = base.replace(/\.(zdict|rnlm)$/i, '') || (isNeural ? 'raivo-neural-v1' : 'raivo-zdict-v1');
  const sha =
    expectedSha256?.trim().toLowerCase() ||
    `${isNeural ? 'b' : 'a'}${Array.from(base)
      .map((c) => c.charCodeAt(0).toString(16).padStart(2, '0'))
      .join('')}`.padEnd(64, '0').slice(0, 64);
  const info: InstalledCodecInfo = {
    codec_id: codecId,
    codec: isNeural ? 'neural_ans' : 'zstd_dict',
    artifact_sha256: sha,
    byte_len: isNeural ? 12_800_000 : 112_640,
    cached_path: `/preview/slicer_cas/${sha}.${isNeural ? 'rnlm' : 'zdict'}`,
  };
  const idx = previewInstalledCodecs.findIndex((c) => c.artifact_sha256 === sha);
  if (idx >= 0) {
    previewInstalledCodecs[idx] = info;
  } else {
    previewInstalledCodecs.push(info);
  }
  return info;
}

export async function listInstalledCodecs(): Promise<InstalledCodecInfo[]> {
  if (isTauriRuntime()) {
    return invoke<InstalledCodecInfo[]>('list_installed_codecs');
  }
  return [...previewInstalledCodecs];
}

export async function syncPinnedCodecs(): Promise<InstalledCodecInfo[]> {
  if (isTauriRuntime()) {
    return invoke<InstalledCodecInfo[]>('sync_pinned_codecs');
  }
  return [];
}

export async function ensurePinnedCodec(
  artifactSha256: string,
  peers: string[] | null = null
): Promise<InstalledCodecInfo> {
  if (isTauriRuntime()) {
    return invoke<InstalledCodecInfo>('ensure_pinned_codec', {
      artifactSha256,
      peers,
    });
  }
  throw new Error('Auto-fetching pinned codecs over P2P / mirrors requires the native Tauri v2 app.');
}

export async function fetchTier2Asset(
  assetSha256: string,
  bookFileSha256: string | null = null,
  rpkPath: string | null = null,
  editionId: string | null = null
): Promise<FetchedTier2Asset> {
  if (isTauriRuntime()) {
    return invoke<FetchedTier2Asset>('fetch_tier2_asset', {
      assetSha256,
      bookFileSha256,
      rpkPath,
      editionId,
    });
  }
  // Browser preview fallback: return a crisp inline SVG diagram placeholder.
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="420" height="180" viewBox="0 0 420 180"><rect width="420" height="180" rx="8" fill="#f5f1e8" stroke="#9a3412" stroke-width="2"/><text x="210" y="84" text-anchor="middle" font-family="serif" font-size="16" fill="#1c1917">Tier 2 Verified Figure Preview</text><text x="210" y="110" text-anchor="middle" font-family="monospace" font-size="11" fill="#57534e">sha256:${assetSha256.slice(0, 16)}…</text></svg>`;
  return {
    sha256: assetSha256,
    mime_type: 'image/svg+xml',
    byte_len: svg.length,
    data_base64: btoa(svg),
    source_tier: 'preview-mock',
  };
}

export async function fetchTier3FacsimilePage(
  bookFileSha256: string | null,
  rpkPath: string | null,
  editionId: string | null,
  facsimilePage: number
): Promise<FetchedFacsimilePage> {
  if (isTauriRuntime()) {
    return invoke<FetchedFacsimilePage>('fetch_tier3_facsimile_page', {
      bookFileSha256,
      rpkPath,
      editionId,
      facsimilePage,
    });
  }
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="520" height="680" viewBox="0 0 520 680"><rect width="520" height="680" fill="#fbf7ee" stroke="#78716c" stroke-width="2"/><text x="260" y="70" text-anchor="middle" font-family="serif" font-size="20" fill="#1c1917">Tier 3 Original Facsimile Preview</text><text x="260" y="108" text-anchor="middle" font-family="monospace" font-size="13" fill="#57534e">Page ${facsimilePage}</text></svg>`;
  return {
    page_number: facsimilePage,
    print_label: String(facsimilePage),
    confidence: 62,
    reason: 'low_ocr_confidence',
    kind: 'image',
    mime_type: 'image/svg+xml',
    data_base64: btoa(svg),
    byte_len: svg.length,
    source_tier: 'preview-mock',
  };
}

export async function pickRpkFile(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_rpk_file');
  }
  return null;
}

export async function pickCodecFile(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_codec_file');
  }
  return null;
}

export async function pickExportSavePath(
  defaultName: string,
  format: 'epub' | 'html' | 'rbk' | 'md' | 'json'
): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_export_save_path', { defaultName, format });
  }
  return null;
}





