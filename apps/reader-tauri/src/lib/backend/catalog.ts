import { invoke } from '@tauri-apps/api/core';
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
import { buildMockPublishPreview, buildPreviewSwarmEntries, foldPreviewText, preview, slugifyPreview } from './previewState';
import { isTauriRuntime } from './runtime';

export async function getAppStatus(): Promise<AppStatusSnapshot> {
  if (isTauriRuntime()) {
    return invoke<AppStatusSnapshot>('get_app_status');
  }
  const used = preview.previewBooks.reduce((a, b) => a + b.size_bytes, 0);
  const uploaded = preview.previewBooks.reduce((a, b) => a + b.bytes_uploaded, 0);
  return {
    app_version: '0.15.2',
    data_dir: '~/.local/share/org.raivoarchive.reader',
    effective_books_dir:
      preview.previewSettings.books_storage_dir ?? '~/.local/share/org.raivoarchive.reader/books',
    libtorrent_version: '2.0.10.0',
    listen_port: 48291,
    settings: preview.previewSettings,
    cache: {
      total_books: preview.previewBooks.length,
      pinned_books: preview.previewBooks.filter((b) => b.pinned_by_user).length,
      active_seeds: preview.previewBooks.filter((b) => b.seeding_active).length,
      used_bytes: used,
      budget_bytes: preview.previewSettings.rolling_cache_budget_bytes,
      total_uploaded_bytes: uploaded,
    },
    subscribed_curators: preview.previewCurators.filter((c) => c.enabled).length,
    subscribed_opds_catalogs: preview.previewOpdsCatalogs.filter((c) => c.enabled).length,
    subscribed_nostr_relays: preview.previewNostrRelays.filter((r) => r.enabled).length,
    active_downloads: 0,
    wifi_sync: preview.previewWifi,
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
  const filtered = preview.previewCatalog.filter((doc) => matchesBase(doc, true, true));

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
  for (const doc of preview.previewCatalog.filter((d) => matchesBase(d, false, true))) {
    if (doc.language) {
      const code = doc.language.toLowerCase();
      langCounts.set(code, (langCounts.get(code) ?? 0) + 1);
    }
  }
  const fmtCounts = new Map<string, number>();
  for (const doc of preview.previewCatalog.filter((d) => matchesBase(d, true, false))) {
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
      for (const cat of preview.previewOpdsCatalogs.filter((c) => c.enabled)) {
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
      for (const relay of preview.previewNostrRelays.filter((r) => r.enabled && r.nip35_enabled)) {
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
      preview.previewCurators.length +
      preview.previewOpdsCatalogs.filter((c) => c.enabled).length +
      preview.previewNostrRelays.filter((r) => r.enabled && r.nip35_enabled).length,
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
  return [...preview.previewCurators];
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
  preview.previewCurators = [
    ...preview.previewCurators.filter((c) => c.alias !== req.alias),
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
  return [...preview.previewCurators];
}

export async function removeCuratorSubscription(aliasOrId: string): Promise<CuratorSubscription[]> {
  if (isTauriRuntime()) {
    return invoke<CuratorSubscription[]>('remove_curator_subscription', { aliasOrId });
  }
  preview.previewCurators = preview.previewCurators.filter((c) => c.alias !== aliasOrId);
  return [...preview.previewCurators];
}


export async function seedSampleCatalog(): Promise<SampleBootstrapResult> {
  if (isTauriRuntime()) {
    return invoke<SampleBootstrapResult>('seed_sample_catalog');
  }
  return {
    curators_added: preview.previewCurators.length,
    books_imported: preview.previewBooks.length,
    shard_dir: '/preview/sample_public_domain',
  };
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
  preview.previewCurators = [
    ...preview.previewCurators.filter((c) => c.alias !== invite.alias),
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
  return [...preview.previewCurators];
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
    subscriptions: [...preview.previewCurators],
  };
}

export async function exportCuratorInvite(aliasOrId: string): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>('export_curator_invite', { aliasOrId });
  }
  const sub = preview.previewCurators.find((c) => c.alias === aliasOrId);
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
    curators: preview.previewCurators.map((c) => ({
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
  return [...preview.previewRecommended];
}

export async function subscribeRecommendedCurator(
  canonicalId: string
): Promise<CuratorSubscription[]> {
  if (isTauriRuntime()) {
    return invoke<CuratorSubscription[]>('subscribe_recommended_curator', { canonicalId });
  }
  const rec = preview.previewRecommended.find((r) => r.canonical_id === canonicalId);
  if (!rec) throw new Error('Recommended curator not found.');
  preview.previewRecommended = preview.previewRecommended.map((r) =>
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
  const already = preview.previewCurators.some((c) => c.alias === 'Raivo Public-Domain Starter');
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
    synced_count: preview.previewCurators.length,
    failed_count: 0,
    results: preview.previewCurators.map((c) => ({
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


export async function listOpdsCatalogs(): Promise<OpdsCatalogView[]> {
  if (isTauriRuntime()) {
    return invoke<OpdsCatalogView[]>('list_opds_catalogs');
  }
  return [...preview.previewOpdsCatalogs];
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
    already_added: preview.previewOpdsCatalogs.some((c) => c.id === p.id || c.url === p.url),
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
  const id = req.id ?? `opds-${preview.previewOpdsCatalogs.length + 1}`;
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
  preview.previewOpdsCatalogs = [
    ...preview.previewOpdsCatalogs.filter((c) => c.id !== entry.id && c.url !== entry.url),
    entry,
  ];
  return [...preview.previewOpdsCatalogs];
}

export async function toggleOpdsCatalog(
  idOrAlias: string,
  enabled: boolean
): Promise<OpdsCatalogView[]> {
  if (isTauriRuntime()) {
    return invoke<OpdsCatalogView[]>('toggle_opds_catalog', { idOrAlias, enabled });
  }
  preview.previewOpdsCatalogs = preview.previewOpdsCatalogs.map((c) =>
    c.id === idOrAlias || c.alias === idOrAlias ? { ...c, enabled } : c
  );
  return [...preview.previewOpdsCatalogs];
}

export async function removeOpdsCatalog(idOrAlias: string): Promise<OpdsCatalogView[]> {
  if (isTauriRuntime()) {
    return invoke<OpdsCatalogView[]>('remove_opds_catalog', { idOrAlias });
  }
  preview.previewOpdsCatalogs = preview.previewOpdsCatalogs.filter(
    (c) => c.id !== idOrAlias && c.alias !== idOrAlias
  );
  return [...preview.previewOpdsCatalogs];
}

export async function listNostrRelays(): Promise<NostrRelaySubscription[]> {
  if (isTauriRuntime()) {
    return invoke<NostrRelaySubscription[]>('list_nostr_relays');
  }
  return [...preview.previewNostrRelays];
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
    already_added: preview.previewNostrRelays.some(
      (r) => r.id === p.id || r.url.toLowerCase() === p.url.toLowerCase()
    ),
  }));
}

export async function getNostrIdentity(): Promise<NostrIdentityView> {
  if (isTauriRuntime()) {
    return invoke<NostrIdentityView>('get_nostr_identity');
  }
  return preview.previewNostrIdentity;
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
  const id = req.id ?? `nostr-${preview.previewNostrRelays.length + 1}`;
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
  preview.previewNostrRelays = [
    ...preview.previewNostrRelays.filter(
      (r) => r.id !== entry.id && r.url.toLowerCase() !== entry.url.toLowerCase()
    ),
    entry,
  ];
  return [...preview.previewNostrRelays];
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
  preview.previewNostrRelays = preview.previewNostrRelays.map((r) =>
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
  return [...preview.previewNostrRelays];
}

export async function removeNostrRelay(idOrUrl: string): Promise<NostrRelaySubscription[]> {
  if (isTauriRuntime()) {
    return invoke<NostrRelaySubscription[]>('remove_nostr_relay', { idOrUrl });
  }
  preview.previewNostrRelays = preview.previewNostrRelays.filter(
    (r) => r.id !== idOrUrl && r.url.toLowerCase() !== idOrUrl.toLowerCase()
  );
  return [...preview.previewNostrRelays];
}

export async function discoverNostrDirectory(): Promise<NostrDirectoryRefreshReport> {
  if (isTauriRuntime()) {
    return invoke<NostrDirectoryRefreshReport>('discover_nostr_directory');
  }
  const active = preview.previewNostrRelays.filter((r) => r.enabled && r.directory_enabled);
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
        announced_by_pubkeys: [preview.previewNostrIdentity.pubkey_hex],
        relays_seen_on: active.map((r) => r.alias),
        latest_created_at: Math.floor(Date.now() / 1000),
        event_id: 'preview-dir-ev-1',
        already_subscribed: preview.previewCurators.some(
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
  const active = preview.previewNostrRelays.filter((r) => r.enabled && r.directory_enabled);
  if (active.length === 0) {
    throw new Error('Connect at least one enabled Nostr relay with Directory enabled before publishing.');
  }
  return {
    event_id: `preview-pub-curator-${Date.now()}`,
    publisher_pubkey: preview.previewNostrIdentity.pubkey_hex,
    accepted_relays: active.map((r) => r.alias),
    rejected_relays: [],
  };
}

export async function publishBookToNostr(fileSha256: string): Promise<NostrPublishReport> {
  if (isTauriRuntime()) {
    return invoke<NostrPublishReport>('publish_book_to_nostr', { fileSha256 });
  }
  const active = preview.previewNostrRelays.filter((r) => r.enabled && r.nip35_enabled);
  if (active.length === 0) {
    throw new Error('Connect at least one enabled Nostr relay with NIP-35 enabled before sharing.');
  }
  return {
    event_id: `preview-pub-book-${fileSha256.slice(0, 8)}`,
    publisher_pubkey: preview.previewNostrIdentity.pubkey_hex,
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


export async function listPublishedShards(): Promise<PublishedShardProfile[]> {
  if (isTauriRuntime()) {
    return invoke<PublishedShardProfile[]>('list_published_shards');
  }
  return [...preview.previewPublishedShards];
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
  const mockPreview = buildMockPublishPreview(request);
  if (mockPreview.total_documents === 0) {
    throw new Error('Add at least one book source before publishing.');
  }
  const slug = slugifyPreview(request.slug?.trim() || name);
  const existing = preview.previewPublishedShards.find((p) => p.slug === slug);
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
    last_doc_count: mockPreview.total_documents,
    last_chunk_count: Math.max(4, mockPreview.total_documents * 2),
    last_index_bytes: Math.max(24576, mockPreview.total_documents * 16384),
  };
  preview.previewPublishedShards = [profile, ...preview.previewPublishedShards.filter((p) => p.slug !== slug)];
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
    total_documents: mockPreview.total_documents,
    duplicates_merged: mockPreview.duplicates_merged,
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
    local_books_seeded: request.seed_local_books ? mockPreview.local_files_count : 0,
    subscribed_locally: request.subscribe_locally,
    nostr_publish: null,
    rpk_summary: request.distill_rpk
      ? {
          packs_built: 1,
          books_packed: Math.max(1, mockPreview.local_files_count || mockPreview.total_documents),
          edition_deltas_coded: 0,
          solid_frames_built: 1,
          piece_length: request.rpk_piece_size ?? 262144,
          total_source_bytes: Math.max(1, mockPreview.total_documents) * 840_000,
          total_raw_rbk_bytes: Math.max(1, mockPreview.total_documents) * 410_000,
          total_final_rpk_bytes: Math.max(1, mockPreview.total_documents) * 145_000,
          compression_ratio: 5.79,
          tier2_unique_assets: Math.max(1, mockPreview.total_documents),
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

