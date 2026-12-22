<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import {
    addCuratorSubscription,
    addNostrRelay,
    addOpdsCatalog,
    checkForUpdates,
    confirmImportCuratorPack,
    confirmSubscribeInvite,
    deleteLocalBook,
    discoverNostrDirectory,
    enableStarterCatalog,
    exportBookEpub3,
    exportBookHtml,
    exportCuratorInvite,
    exportCuratorPack,
    exportSwarmTrackerPinCatalog,
    getAppStatus,
    getNostrIdentity,
    getStarterCatalogInfo,
    importLocalBook,
    importSwarmTrackerCatalog,
    installCodecArtifact,
    installLatestUpdate,
    isTauriRuntime,
    listAnnotationCounts,
    listCurators,
    listLocalLibrary,
    listNostrRelayPresets,
    listNostrRelays,
    listOpdsCatalogs,
    listOpdsPresets,
    listPublishedShards,
    listReadingProgress,
    listRecommendedCurators,
    listenDeepLinks,
    listenOpenFiles,
    listenWindowFileDrop,
    openBookExternal,
    openBooksFolder,
    openReleasePage,
    pickBooksStorageFolder,
    pickExportSavePath,
    previewCuratorInput,
    previewSwarmTracker,
    publishBookToNostr,
    publishCuratorToNostr,
    removeCuratorSubscription,
    removeNostrRelay,
    removeOpdsCatalog,
    searchCatalog,
    seedSampleCatalog,
    setBooksStorageDir,
    setUiLocale,
    startDownload,
    subscribeRecommendedCurator,
    syncCurators,
    takePendingDeepLinks,
    takePendingOpenFiles,
    toggleOpdsCatalog,
    togglePinBook,
    updateNostrRelay,
    updateSettings,
  } from './lib/backend';
  import {
    SUPPORTED_DROP_BADGES,
    partitionDroppedPaths,
    shouldAutoOpenSingleBook,
    type ClassifiedDroppedFile,
  } from './lib/fileIntake';
  import { formatBytes, governanceLabel, shortHash, sourceTierLabel } from './lib/format';
  import { computeReadingPercent } from './lib/readerTools';
  import {
    SUPPORTED_UI_LOCALES,
    applyDocumentLocale,
    createTranslator,
    detectSystemUiLocale,
    formatCatalogLanguage,
    formatCount,
    getLocaleDirection,
    getLocaleMeta,
    resolveUiLocale,
    shortCatalogLanguageName,
    type UiLocaleCode,
  } from './lib/i18n';
  import CuratorImportModal from './lib/components/CuratorImportModal.svelte';
  import PublishShardModal from './lib/components/PublishShardModal.svelte';
  import ReaderModal from './lib/components/ReaderModal.svelte';
  import RpkBrowserModal from './lib/components/RpkBrowserModal.svelte';
  import WifiSyncModal from './lib/components/WifiSyncModal.svelte';
  import WorkDetailDrawer from './lib/components/WorkDetailDrawer.svelte';
  import type {
    AppStatusSnapshot,
    CachedBookEntry,
    CatalogDocument,
    CuratorImportPreview,
    CuratorInvite,
    CuratorPack,
    CuratorSubscription,
    DiscoveredCurator,
    FacetBucket,
    FederatedSearchHit,
    FederatedSearchResponse,
    NostrDirectoryCurator,
    NostrDirectoryRefreshReport,
    NostrIdentityView,
    NostrRelayPreset,
    NostrRelaySubscription,
    OpdsCatalogPreset,
    OpdsCatalogView,
    PrivacyTransport,
    PublishShardResult,
    PublishedShardProfile,
    ReaderSettings,
    ReadingProgress,
    RpkBookSummary,
    RpkReaderSource,
    SearchSort,
    StarterCatalogInfo,
    SwarmTrackerPreview,
    UpdateCheckResult,
    WifiSyncStatus,
    WorkMirrorSource,
  } from './lib/types';

  type ActiveTab = 'discover' | 'library' | 'curators' | 'settings';

  let activeTab = $state<ActiveTab>('discover');
  let status = $state<AppStatusSnapshot | null>(null);
  let searchResult = $state<FederatedSearchResponse | null>(null);
  let localBooks = $state<CachedBookEntry[]>([]);
  let readingProgressMap = $state<Record<string, ReadingProgress>>({});
  let annotationCountMap = $state<Record<string, number>>({});
  let localBooksWithMeta = $derived(
    localBooks.map((book) => {
      const shaKey = book.file_sha256.toLowerCase();
      const progress = readingProgressMap[shaKey] ?? null;
      return {
        book,
        progress,
        progressPct: computeReadingPercent(progress),
        noteCount: annotationCountMap[shaKey] ?? 0,
      };
    })
  );
  let curators = $state<CuratorSubscription[]>([]);
  let publishedShards = $state<PublishedShardProfile[]>([]);
  let recommendedCurators = $state<DiscoveredCurator[]>([]);
  let opdsCatalogs = $state<OpdsCatalogView[]>([]);
  let opdsPresets = $state<OpdsCatalogPreset[]>([]);
  let nostrRelays = $state<NostrRelaySubscription[]>([]);
  let nostrPresets = $state<NostrRelayPreset[]>([]);
  let nostrIdentity = $state<NostrIdentityView | null>(null);
  let nostrDirectory = $state<NostrDirectoryRefreshReport | null>(null);
  let starterInfo = $state<StarterCatalogInfo | null>(null);
  let wifiSync = $state<WifiSyncStatus | null>(null);

  let notice = $state<{ kind: 'info' | 'error'; text: string } | null>(null);
  let searching = $state<boolean>(false);
  let enablingStarter = $state<boolean>(false);
  let syncingCurators = $state<boolean>(false);
  let addingOpds = $state<boolean>(false);
  let addingNostr = $state<boolean>(false);
  let refreshingNostrDir = $state<boolean>(false);
  let publishingCuratorAlias = $state<string | null>(null);
  let publishingBookSha = $state<string | null>(null);
  let exportingBookSha = $state<string | null>(null);
  let downloadingSha = $state<Record<string, boolean>>({});
  let openReaderBook = $state<CachedBookEntry | null>(null);
  let openReaderRpk = $state<RpkReaderSource | null>(null);
  let selectedDetailHit = $state<FederatedSearchHit | null>(null);
  let showWifiModal = $state<boolean>(false);
  let showPublishModal = $state<boolean>(false);
  let showRpkModal = $state<boolean>(false);
  let rpkInitialPath = $state<string>('');
  let rpkRefreshNonce = $state<number>(0);
  let publishInitialLibrary = $state<boolean>(false);
  let searchInputEl = $state<HTMLInputElement | null>(null);
  let searchDebounceTimer: ReturnType<typeof setTimeout> | null = null;
  let autoUpdateTimer: ReturnType<typeof setTimeout> | null = null;

  // Drag-and-drop overlay & OS file-association state
  let dragDropActive = $state<boolean>(false);
  let dragPreviewFiles = $state<ClassifiedDroppedFile[]>([]);

  // Version tooltip & GitHub Releases updater state
  let showUpdatePopover = $state<boolean>(false);
  let versionWrapEl = $state<HTMLDivElement | null>(null);
  let updateInfo = $state<UpdateCheckResult | null>(null);
  let checkingUpdates = $state<boolean>(false);
  let installingUpdate = $state<boolean>(false);
  let updateError = $state<string | null>(null);

  // 1-Click Invite Link / Curator Pack confirmation flow
  let inviteOrPackInput = $state<string>('');
  let previewLoading = $state<boolean>(false);
  let importPreview = $state<CuratorImportPreview | null>(null);
  let importModalBusy = $state<boolean>(false);
  let importModalError = $state<string | null>(null);
  let copiedInviteAlias = $state<string | null>(null);
  let unlistenDeepLinks: (() => void) | null = null;
  let unlistenOpenFiles: (() => void) | null = null;
  let unlistenFileDrop: (() => void) | null = null;

  // Custom OPDS library form
  let newOpdsAlias = $state<string>('');
  let newOpdsUrl = $state<string>('');
  let newOpdsUsername = $state<string>('');
  let newOpdsPassword = $state<string>('');

  // Custom Nostr relay form
  let newNostrUrl = $state<string>('');
  let newNostrAlias = $state<string>('');
  let newNostrNip35 = $state<boolean>(true);
  let newNostrDirectory = $state<boolean>(true);
  let newNostrBooksOnly = $state<boolean>(true);

  // Swarm Tracker / Magnet Feed importer state
  let swarmInput = $state<string>('');
  let swarmAlias = $state<string>('');
  let swarmMinSeeders = $state<string>('');
  let swarmMaxSeeders = $state<string>('');
  let swarmMatchQuery = $state<string>('');
  let swarmLimit = $state<string>('2500');
  let swarmRarestFirst = $state<boolean>(true);
  let swarmBusy = $state<boolean>(false);
  let swarmPreview = $state<SwarmTrackerPreview | null>(null);

  // Faceted search filters, sorting & pagination
  let queryText = $state<string>('');
  let filterFormat = $state<string>('');
  let filterLanguage = $state<string>('');
  let filterYearMin = $state<string>('');
  let filterYearMax = $state<string>('');
  let filterStemOnly = $state<boolean>(false);
  let filterCurator = $state<string>('');
  let filterIsbn13 = $state<string>('');
  let filterDoi = $state<string>('');
  let filterMinSizeMb = $state<string>('');
  let filterMaxSizeMb = $state<string>('');
  let filterP2pOnly = $state<boolean>(false);
  let showMoreFilters = $state<boolean>(false);
  let sortBy = $state<SearchSort>('relevance');
  let pageSize = $state<number>(40);
  let currentPage = $state<number>(1);

  // Manual Curator form (Advanced)
  let newCuratorAlias = $state<string>('');
  let newCuratorKey = $state<string>('');
  let newCuratorPriority = $state<number>(70);
  let newCuratorShardDir = $state<string>('');
  let newCuratorRelay = $state<string>('');

  // Local import form
  let importPath = $state<string>('');
  let importTitle = $state<string>('');

  // Settings, UI locale & storage location draft
  let uiLocalePref = $state<string>('auto');
  let booksStorageDirDraft = $state<string>('');
  let migrateExistingBooks = $state<boolean>(true);
  let savingStorage = $state<boolean>(false);
  let cacheBudgetGb = $state<number>(10);
  let uploadLimitKbps = $state<number>(256);
  let backgroundSeeding = $state<boolean>(true);
  let canonicalizeOnPromote = $state<boolean>(false);
  let privacyMode = $state<'clearnet' | 'i2p_sam' | 'socks5' | 'wire_guard_interface'>('clearnet');
  let i2pSamHost = $state<string>('127.0.0.1');
  let i2pSamPort = $state<number>(7656);
  let socksHost = $state<string>('127.0.0.1');
  let socksPort = $state<number>(9050);
  let wgInterface = $state<string>('wg0');
  let offlineSqlitePath = $state<string>('');

  const systemDetectedLocale = detectSystemUiLocale();
  const activeLocale = $derived<UiLocaleCode>(resolveUiLocale(uiLocalePref));
  const activeLocaleDir = $derived(getLocaleDirection(activeLocale));
  const t = $derived(createTranslator(activeLocale));

  $effect(() => {
    applyDocumentLocale(activeLocale);
  });

  async function handleChangeUiLocale(nextPref: string) {
    uiLocalePref = nextPref;
    try {
      const updated = await setUiLocale(nextPref);
      status = updated;
      uiLocalePref = updated.settings.ui_locale ?? nextPref;
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  const dynamicLanguageFacets = $derived.by<FacetBucket[]>(() => {
    const raw = searchResult?.language_facets ?? [];
    if (raw.length > 0) {
      if (filterLanguage && !raw.some((b) => b.value === filterLanguage)) {
        return [{ value: filterLanguage, count: 0 }, ...raw];
      }
      return raw;
    }
    return [
      { value: 'en', count: 0 },
      { value: 'es', count: 0 },
      { value: 'fr', count: 0 },
      { value: 'de', count: 0 },
      { value: 'zh', count: 0 },
      { value: 'ru', count: 0 },
      { value: 'ar', count: 0 },
      { value: 'ja', count: 0 },
    ];
  });

  const dynamicFormatFacets = $derived.by<FacetBucket[]>(() => {
    const raw = searchResult?.format_facets ?? [];
    if (raw.length > 0) {
      if (filterFormat && !raw.some((b) => b.value === filterFormat)) {
        return [{ value: filterFormat, count: 0 }, ...raw];
      }
      return raw;
    }
    return [
      { value: 'rbk', count: 0 },
      { value: 'epub', count: 0 },
      { value: 'pdf', count: 0 },
      { value: 'fb2', count: 0 },
      { value: 'cbz', count: 0 },
      { value: 'djvu', count: 0 },
      { value: 'mobi', count: 0 },
      { value: 'txt', count: 0 },
    ];
  });

  const totalLanguageFacetDocs = $derived(
    (searchResult?.language_facets ?? []).reduce((sum, b) => sum + b.count, 0)
  );

  const versionTooltip = $derived.by(() => {
    const version = status?.app_version ?? '0.11.0';
    if (checkingUpdates) return t('version.tooltip.checking', { version });
    if (updateInfo?.update_available) {
      return t('version.tooltip.available', { version, tag: updateInfo.latest_tag });
    }
    if (updateInfo) {
      return t('version.tooltip.uptodate', { version, tag: updateInfo.latest_tag });
    }
    return t('version.tooltip.default', { version });
  });

  const enabledOpdsCount = $derived(opdsCatalogs.filter((c) => c.enabled).length);
  const enabledNostrNip35Count = $derived(
    nostrRelays.filter((r) => r.enabled && r.nip35_enabled).length
  );
  const enabledNostrDirectoryCount = $derived(
    nostrRelays.filter((r) => r.enabled && r.directory_enabled).length
  );
  const totalSourceCount = $derived(curators.length + enabledOpdsCount + enabledNostrNip35Count);

  const localBySha = $derived(
    new Map(localBooks.map((b) => [b.file_sha256.toLowerCase(), b]))
  );

  const localByWorkId = $derived(
    new Map(
      localBooks
        .filter((b) => Boolean(b.work_cluster_id))
        .map((b) => [b.work_cluster_id!.toLowerCase(), b])
    )
  );

  const enrichedHits = $derived(
    (searchResult?.hits ?? []).map((hit) => {
      const sha = hit.doc.file_sha256?.toLowerCase() ?? '';
      const wid = hit.doc.work_cluster_id.toLowerCase();
      return {
        hit,
        cached: (sha ? localBySha.get(sha) : undefined) ?? localByWorkId.get(wid),
        busy: Boolean(downloadingSha[sha || wid]),
      };
    })
  );

  const selectedDetailCached = $derived.by<CachedBookEntry | null>(() => {
    if (!selectedDetailHit) return null;
    const sha = selectedDetailHit.doc.file_sha256?.toLowerCase() ?? '';
    const wid = selectedDetailHit.doc.work_cluster_id.toLowerCase();
    return (sha ? localBySha.get(sha) : undefined) ?? localByWorkId.get(wid) ?? null;
  });

  const selectedDetailBusy = $derived.by<boolean>(() => {
    if (!selectedDetailHit) return false;
    const sha = selectedDetailHit.doc.file_sha256?.toLowerCase() ?? '';
    const wid = selectedDetailHit.doc.work_cluster_id.toLowerCase();
    return Boolean(downloadingSha[sha || wid]);
  });

  const activeAdvancedFilterCount = $derived(
    (filterIsbn13.trim() ? 1 : 0) +
      (filterDoi.trim() ? 1 : 0) +
      (filterMinSizeMb.trim() ? 1 : 0) +
      (filterMaxSizeMb.trim() ? 1 : 0) +
      (filterP2pOnly ? 1 : 0)
  );

  interface ActiveFilterChip {
    id: string;
    label: string;
    clear: () => void;
  }

  const activeFilterChips = $derived.by<ActiveFilterChip[]>(() => {
    const chips: ActiveFilterChip[] = [];
    if (filterFormat) {
      chips.push({
        id: 'format',
        label: `${t('discover.format')}: ${filterFormat.toUpperCase()}`,
        clear: () => {
          filterFormat = '';
          resetPageAndSearch();
        },
      });
    }
    if (filterLanguage) {
      chips.push({
        id: 'language',
        label: `${t('discover.language')}: ${shortCatalogLanguageName(filterLanguage, activeLocale)}`,
        clear: () => {
          filterLanguage = '';
          resetPageAndSearch();
        },
      });
    }
    if (filterYearMin.trim() || filterYearMax.trim()) {
      chips.push({
        id: 'years',
        label: `${t('discover.years')}: ${filterYearMin.trim() || '…'}–${filterYearMax.trim() || '…'}`,
        clear: () => {
          filterYearMin = '';
          filterYearMax = '';
          resetPageAndSearch();
        },
      });
    }
    if (filterStemOnly) {
      chips.push({
        id: 'stem',
        label: t('discover.stem_only'),
        clear: () => {
          filterStemOnly = false;
          resetPageAndSearch();
        },
      });
    }
    if (filterCurator) {
      chips.push({
        id: 'curator',
        label: `${t('discover.source')}: ${filterCurator}`,
        clear: () => {
          filterCurator = '';
          resetPageAndSearch();
        },
      });
    }
    if (filterIsbn13.trim()) {
      chips.push({
        id: 'isbn',
        label: `ISBN: ${filterIsbn13.trim()}`,
        clear: () => {
          filterIsbn13 = '';
          resetPageAndSearch();
        },
      });
    }
    if (filterDoi.trim()) {
      chips.push({
        id: 'doi',
        label: `DOI: ${filterDoi.trim()}`,
        clear: () => {
          filterDoi = '';
          resetPageAndSearch();
        },
      });
    }
    if (filterMinSizeMb.trim() || filterMaxSizeMb.trim()) {
      chips.push({
        id: 'size',
        label: `${t('discover.size_label')}: ${filterMinSizeMb.trim() || '0'}–${filterMaxSizeMb.trim() || '∞'}`,
        clear: () => {
          filterMinSizeMb = '';
          filterMaxSizeMb = '';
          resetPageAndSearch();
        },
      });
    }
    if (filterP2pOnly) {
      chips.push({
        id: 'p2p',
        label: t('discover.p2p_only'),
        clear: () => {
          filterP2pOnly = false;
          resetPageAndSearch();
        },
      });
    }
    return chips;
  });

  const paginationMeta = $derived.by(() => {
    const count = searchResult?.hits.length ?? 0;
    const total = Math.max(searchResult?.total_candidates_matched ?? count, (currentPage - 1) * pageSize + count);
    const from = count === 0 ? 0 : (currentPage - 1) * pageSize + 1;
    const to = count === 0 ? 0 : from + count - 1;
    const totalPages = total > 0 ? Math.max(1, Math.ceil(total / pageSize)) : 1;
    const hasMore = Boolean(searchResult?.has_more) || to < total;
    return { count, total, from, to, totalPages, hasMore };
  });

  function openBookDetailFromLibrary(book: CachedBookEntry) {
    selectedDetailHit = {
      score: 1,
      primary_curator: sourceTierLabel(book.source_tier),
      primary_shard_id: 'local-cache',
      primary_trust_priority: 100,
      curators_vouching: [],
      doc: {
        work_cluster_id: book.work_cluster_id ?? `local:${book.file_sha256}`,
        title: book.title,
        author: book.author,
        isbn13: null,
        doi: null,
        language: book.language,
        format: book.format,
        year: book.year,
        is_stem: false,
        filesize: book.size_bytes,
        demand_score: 0,
        file_sha256: book.file_sha256,
        file_md5: null,
        bt2_merkle_root: book.bt2_merkle_root,
        v1_infohash: null,
        v2_infohash: book.v2_infohash,
        collection_name: null,
        oa_pdf_url: null,
        retrieval_json: null,
      },
      sources: [],
    };
  }

  async function handleOpenExternalBook(book: CachedBookEntry) {
    notice = null;
    try {
      await openBookExternal(book.file_sha256);
      notice = { kind: 'info', text: `${t('modal.reader.external_launched')} (${book.title})` };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  function transportHint(doc: CatalogDocument, sources?: WorkMirrorSource[]): string {
    const extra = sources && sources.length > 1 ? ` · ${sources.length} mirrors` : '';
    if (sources?.some((s) => s.source_kind === 'nostr') && !doc.oa_pdf_url) {
      return `Nostr NIP-35 BT → Hot v2${extra}`;
    }
    if (doc.v2_infohash || doc.bt2_merkle_root) return `Hot BT v2 Swarm${extra}`;
    if (doc.retrieval_json) return `Cold v1 Piece Slice${extra}`;
    if (doc.v1_infohash) return `BitTorrent Swarm → Hot v2${extra}`;
    if (sources?.some((s) => s.source_kind === 'opds')) return `OPDS Library → Hot v2${extra}`;
    if (doc.oa_pdf_url) return `Open-Access WebSeed → Hot v2${extra}`;
    return `Swarm${extra}`;
  }

  function mirrorChipKind(m: WorkMirrorSource): 'bt' | 'opds' | 'nostr' | 'oa' {
    if (m.source_kind === 'nostr') return 'nostr';
    if (m.v2_infohash || m.v1_infohash || m.retrieval_json) return 'bt';
    if (m.source_kind === 'opds') return 'opds';
    return 'oa';
  }

  function mirrorChipLabel(m: WorkMirrorSource): string {
    const tag =
      m.source_kind === 'nostr'
        ? m.v2_infohash
          ? '⚡ Nostr BT v2'
          : '⚡ Nostr BT'
        : m.v2_infohash
          ? '⚡ BT v2'
          : m.v1_infohash
            ? '⚡ BT Swarm'
            : m.retrieval_json
              ? '⚡ Cold Slice'
              : m.source_kind === 'opds'
                ? 'OPDS'
                : 'WebSeed';
    return `${m.source_label} · ${tag} (${m.format.toUpperCase()})`;
  }

  const cachePercent = $derived(
    status && status.cache.budget_bytes > 0
      ? Math.min(100, (status.cache.used_bytes / status.cache.budget_bytes) * 100)
      : 0
  );

  function syncSettingsForm(s: ReaderSettings) {
    uiLocalePref = s.ui_locale ?? 'auto';
    booksStorageDirDraft = s.books_storage_dir ?? '';
    cacheBudgetGb = Math.max(1, Math.round(s.rolling_cache_budget_bytes / (1024 * 1024 * 1024)));
    uploadLimitKbps = s.upload_rate_limit_kbps;
    backgroundSeeding = s.background_seeding_enabled;
    canonicalizeOnPromote = Boolean(s.canonicalize_on_promote);
    privacyMode = s.privacy_transport.mode;
    if (s.privacy_transport.mode === 'i2p_sam') {
      i2pSamHost = s.privacy_transport.sam_host;
      i2pSamPort = s.privacy_transport.sam_port;
    } else if (s.privacy_transport.mode === 'socks5') {
      socksHost = s.privacy_transport.host;
      socksPort = s.privacy_transport.port;
    } else if (s.privacy_transport.mode === 'wire_guard_interface') {
      wgInterface = s.privacy_transport.interface;
    }
    offlineSqlitePath = s.offline_sqlite_path ?? '';
  }

  async function refreshReadingMetadata() {
    try {
      const [progressMap, noteCounts] = await Promise.all([
        listReadingProgress(),
        listAnnotationCounts(),
      ]);
      readingProgressMap = progressMap;
      annotationCountMap = noteCounts;
    } catch {
      // Non-fatal UI refresh failure
    }
  }

  async function refreshAll() {
    try {
      const [
        st,
        books,
        progressMap,
        noteCounts,
        curs,
        pubShards,
        recs,
        opdsList,
        presets,
        nRelays,
        nPresets,
        nId,
        starter,
      ] = await Promise.all([
        getAppStatus(),
        listLocalLibrary(),
        listReadingProgress(),
        listAnnotationCounts(),
        listCurators(),
        listPublishedShards(),
        listRecommendedCurators(),
        listOpdsCatalogs(),
        listOpdsPresets(),
        listNostrRelays(),
        listNostrRelayPresets(),
        getNostrIdentity(),
        getStarterCatalogInfo(),
      ]);
      status = st;
      wifiSync = st.wifi_sync;
      localBooks = books;
      readingProgressMap = progressMap;
      annotationCountMap = noteCounts;
      curators = curs;
      publishedShards = pubShards;
      recommendedCurators = recs;
      opdsCatalogs = opdsList;
      opdsPresets = presets;
      nostrRelays = nRelays;
      nostrPresets = nPresets;
      nostrIdentity = nId;
      starterInfo = starter;
      syncSettingsForm(st.settings);
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  function openPublishStudio(includeLibrary = false) {
    publishInitialLibrary = includeLibrary;
    showPublishModal = true;
  }

  async function handleShardPublished(result: PublishShardResult) {
    await refreshAll();
    if (result.subscribed_locally) {
      await runSearch();
    }
    notice = {
      kind: 'info',
      text: t('publish.notice_published', {
        name: result.profile.name,
        seq: result.sequence,
        count: result.total_documents,
      }),
    };
  }

  function resetPageAndSearch() {
    currentPage = 1;
    void runSearch();
  }

  function clearAllFilters() {
    queryText = '';
    filterFormat = '';
    filterLanguage = '';
    filterYearMin = '';
    filterYearMax = '';
    filterStemOnly = false;
    filterCurator = '';
    filterIsbn13 = '';
    filterDoi = '';
    filterMinSizeMb = '';
    filterMaxSizeMb = '';
    filterP2pOnly = false;
    sortBy = 'relevance';
    currentPage = 1;
    void runSearch();
  }

  function goToPage(nextPage: number) {
    currentPage = Math.max(1, nextPage);
    void runSearch();
    if (typeof window !== 'undefined') {
      window.scrollTo({ top: 0, behavior: 'smooth' });
    }
  }

  function scheduleSearch() {
    if (searchDebounceTimer) clearTimeout(searchDebounceTimer);
    searchDebounceTimer = setTimeout(() => {
      currentPage = 1;
      void runSearch();
    }, 180);
  }

  async function runSearch() {
    searching = true;
    try {
      const parsedMin = filterYearMin.trim() ? Number.parseInt(filterYearMin, 10) : null;
      const parsedMax = filterYearMax.trim() ? Number.parseInt(filterYearMax, 10) : null;
      const parsedMinMb = filterMinSizeMb.trim() ? Number.parseFloat(filterMinSizeMb) : null;
      const parsedMaxMb = filterMaxSizeMb.trim() ? Number.parseFloat(filterMaxSizeMb) : null;
      searchResult = await searchCatalog({
        text: queryText,
        format: filterFormat || null,
        language: filterLanguage || null,
        isbn13: filterIsbn13.trim() || null,
        doi: filterDoi.trim() || null,
        is_stem: filterStemOnly ? true : null,
        year_min: Number.isFinite(parsedMin) ? parsedMin : null,
        year_max: Number.isFinite(parsedMax) ? parsedMax : null,
        min_filesize:
          parsedMinMb !== null && Number.isFinite(parsedMinMb) && parsedMinMb >= 0
            ? Math.round(parsedMinMb * 1024 * 1024)
            : null,
        max_filesize:
          parsedMaxMb !== null && Number.isFinite(parsedMaxMb) && parsedMaxMb >= 0
            ? Math.round(parsedMaxMb * 1024 * 1024)
            : null,
        sort_by: sortBy,
        p2p_only: filterP2pOnly ? true : null,
        curator_alias: filterCurator || null,
        limit: pageSize,
        offset: (currentPage - 1) * pageSize,
      });
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      searching = false;
    }
  }

  async function handleDownload(doc: CatalogDocument, fallbackSources: WorkMirrorSource[] = []) {
    const key = (doc.file_sha256 ?? doc.work_cluster_id).toLowerCase();
    downloadingSha = { ...downloadingSha, [key]: true };
    notice = null;
    try {
      const job = await startDownload(doc, fallbackSources);
      await refreshAll();
      if (job.completed_book) {
        notice = {
          kind: 'info',
          text: `Ready: "${job.completed_book.title}" via ${sourceTierLabel(job.source_tier)}`,
        };
      }
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      downloadingSha = { ...downloadingSha, [key]: false };
    }
  }

  async function handleDownloadPreferredMirror(
    doc: CatalogDocument,
    chosen: WorkMirrorSource,
    allSources: WorkMirrorSource[]
  ) {
    const focusedDoc: CatalogDocument = {
      ...doc,
      format: chosen.format || doc.format,
      file_sha256: chosen.file_sha256 ?? doc.file_sha256,
      v2_infohash: chosen.v2_infohash,
      v1_infohash: chosen.v1_infohash,
      retrieval_json: chosen.retrieval_json,
      oa_pdf_url: chosen.oa_pdf_url,
    };
    const orderedFallbacks = [chosen, ...allSources.filter((s) => s !== chosen)];
    await handleDownload(focusedDoc, orderedFallbacks);
  }

  async function handleAddOpdsPreset(preset: OpdsCatalogPreset) {
    if (preset.requires_auth) {
      newOpdsAlias = preset.alias;
      newOpdsUrl = preset.url;
      notice = {
        kind: 'info',
        text: `Pre-filled "${preset.alias}" below — enter your Username/Email (and Password if needed) and click Connect OPDS Library.`,
      };
      return;
    }
    addingOpds = true;
    notice = null;
    try {
      opdsCatalogs = await addOpdsCatalog({
        id: preset.id,
        alias: preset.alias,
        url: preset.url,
        search_template: preset.search_template,
        feed_format: preset.feed_format,
      });
      await refreshAll();
      await runSearch();
      notice = {
        kind: 'info',
        text: `Connected "${preset.alias}" (${preset.feed_format.toUpperCase()}). Search Discover to merge results across all sources.`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      addingOpds = false;
    }
  }

  async function handleAddCustomOpds(ev: SubmitEvent) {
    ev.preventDefault();
    if (!newOpdsUrl.trim() || addingOpds) return;
    addingOpds = true;
    notice = null;
    try {
      opdsCatalogs = await addOpdsCatalog({
        alias: newOpdsAlias.trim() || null,
        url: newOpdsUrl.trim(),
        username: newOpdsUsername.trim() || null,
        password: newOpdsPassword || null,
      });
      const addedName = newOpdsAlias.trim() || newOpdsUrl.trim();
      newOpdsAlias = '';
      newOpdsUrl = '';
      newOpdsUsername = '';
      newOpdsPassword = '';
      await refreshAll();
      await runSearch();
      notice = { kind: 'info', text: `Connected OPDS library "${addedName}".` };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      addingOpds = false;
    }
  }

  async function handleToggleOpds(cat: OpdsCatalogView) {
    try {
      opdsCatalogs = await toggleOpdsCatalog(cat.id, !cat.enabled);
      await refreshAll();
      await runSearch();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleRemoveOpds(cat: OpdsCatalogView) {
    try {
      opdsCatalogs = await removeOpdsCatalog(cat.id);
      await refreshAll();
      await runSearch();
      notice = { kind: 'info', text: `Removed OPDS library "${cat.alias}".` };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleAddNostrPreset(preset: NostrRelayPreset) {
    addingNostr = true;
    notice = null;
    try {
      nostrRelays = await addNostrRelay({
        id: preset.id,
        alias: preset.alias,
        url: preset.url,
        nip35_enabled: true,
        directory_enabled: true,
        books_only: true,
        supports_nip50_hint: preset.supports_nip50,
      });
      await refreshAll();
      await runSearch();
      notice = {
        kind: 'info',
        text: `Connected Nostr relay "${preset.alias}"${preset.supports_nip50 ? ' (NIP-50 Search + NIP-35 + Directory)' : ' (NIP-35 + Directory)'}.`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      addingNostr = false;
    }
  }

  async function handleAddCustomNostr(ev: SubmitEvent) {
    ev.preventDefault();
    if (!newNostrUrl.trim() || addingNostr) return;
    addingNostr = true;
    notice = null;
    try {
      nostrRelays = await addNostrRelay({
        alias: newNostrAlias.trim() || null,
        url: newNostrUrl.trim(),
        nip35_enabled: newNostrNip35,
        directory_enabled: newNostrDirectory,
        books_only: newNostrBooksOnly,
      });
      const addedLabel = newNostrAlias.trim() || newNostrUrl.trim();
      newNostrUrl = '';
      newNostrAlias = '';
      await refreshAll();
      await runSearch();
      notice = { kind: 'info', text: `Connected Nostr relay "${addedLabel}".` };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      addingNostr = false;
    }
  }

  async function handleUpdateNostrRelay(
    relay: NostrRelaySubscription,
    patch: {
      enabled?: boolean;
      nip35_enabled?: boolean;
      directory_enabled?: boolean;
      books_only?: boolean;
    }
  ) {
    try {
      nostrRelays = await updateNostrRelay({ id: relay.id, ...patch });
      await refreshAll();
      await runSearch();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleRemoveNostrRelay(relay: NostrRelaySubscription) {
    try {
      nostrRelays = await removeNostrRelay(relay.id);
      await refreshAll();
      await runSearch();
      notice = { kind: 'info', text: `Removed Nostr relay "${relay.alias}".` };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleRefreshNostrDirectory() {
    refreshingNostrDir = true;
    notice = null;
    try {
      const report = await discoverNostrDirectory();
      nostrDirectory = report;
      const failNote =
        report.relays_failed.length > 0 ? ` (${report.relays_failed.length} relay timeout/error)` : '';
      notice = {
        kind: 'info',
        text: `Queried ${report.relays_queried} Nostr relay${report.relays_queried === 1 ? '' : 's'}: found ${report.curators.length} verified community curator${report.curators.length === 1 ? '' : 's'}${failNote}.`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      refreshingNostrDir = false;
    }
  }

  function handlePreviewNostrDirectoryCurator(entry: NostrDirectoryCurator) {
    importModalError = null;
    importPreview = {
      kind: 'single_invite',
      canonical_id: entry.canonical_id,
      invite: entry.invite,
    };
  }

  async function handlePublishCuratorToNostr(alias: string) {
    publishingCuratorAlias = alias;
    notice = null;
    try {
      const rep = await publishCuratorToNostr(alias, null);
      notice = {
        kind: 'info',
        text: `Published "${alias}" to Nostr Community Directory on ${rep.accepted_relays.join(', ')} (event ${shortHash(rep.event_id)}).`,
      };
      if (nostrDirectory) {
        nostrDirectory = await discoverNostrDirectory();
      }
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      publishingCuratorAlias = null;
    }
  }

  async function handlePublishBookToNostr(book: CachedBookEntry) {
    publishingBookSha = book.file_sha256;
    notice = null;
    try {
      const rep = await publishBookToNostr(book.file_sha256);
      notice = {
        kind: 'info',
        text: `Announced "${book.title}" as NIP-35 torrent on ${rep.accepted_relays.join(', ')} (event ${shortHash(rep.event_id)}).`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      publishingBookSha = null;
    }
  }

  async function handleTogglePin(book: CachedBookEntry) {
    try {
      await togglePinBook(book.file_sha256, !book.pinned_by_user);
      await refreshAll();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleDeleteBook(book: CachedBookEntry) {
    try {
      await deleteLocalBook(book.file_sha256);
      await refreshAll();
      notice = { kind: 'info', text: `Removed "${book.title}" from local rolling cache.` };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleBootstrapSample() {
    notice = null;
    try {
      const res = await seedSampleCatalog();
      await refreshAll();
      await runSearch();
      notice = {
        kind: 'info',
        text: `Loaded ${res.books_imported} offline demo public-domain works across ${res.curators_added} sample curators.`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleEnableStarterCatalog() {
    enablingStarter = true;
    notice = null;
    try {
      const summary = await enableStarterCatalog();
      await refreshAll();
      activeTab = 'discover';
      await runSearch();
      const first = summary.results[0];
      if (first?.synced) {
        notice = {
          kind: 'info',
          text: `Connected "${first.alias}" (verified manifest seq #${first.sequence}). Search ~81,000 public-domain books & STEM papers now — unsubscribe anytime in Curators.`,
        };
      } else {
        notice = {
          kind: 'error',
          text: first?.error ?? 'Starter catalog subscribed, but remote sync failed. Check your connection and retry Sync.',
        };
      }
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      enablingStarter = false;
    }
  }

  async function handleSyncCurators() {
    syncingCurators = true;
    notice = null;
    try {
      const summary = await syncCurators();
      await refreshAll();
      await runSearch();
      if (summary.failed_count === 0) {
        notice = {
          kind: 'info',
          text: `Verified & synced ${summary.synced_count} curator${summary.synced_count === 1 ? '' : 's'}.`,
        };
      } else {
        const failedNames = summary.results
          .filter((r) => !r.synced)
          .map((r) => `${r.alias} (${r.error ?? 'unreachable'})`)
          .join('; ');
        notice = {
          kind: 'error',
          text: `Synced ${summary.synced_count}, ${summary.failed_count} failed: ${failedNames}`,
        };
      }
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      syncingCurators = false;
    }
  }

  async function handleAddCurator(ev: SubmitEvent) {
    ev.preventDefault();
    if (!newCuratorAlias.trim() || !newCuratorKey.trim()) return;
    notice = null;
    try {
      curators = await addCuratorSubscription({
        alias: newCuratorAlias.trim(),
        key_or_policy: newCuratorKey.trim(),
        trust_priority: Number(newCuratorPriority) || 50,
        local_shard_dir: newCuratorShardDir.trim() || null,
        nostr_relays: newCuratorRelay.trim() ? [newCuratorRelay.trim()] : [],
        mirror_urls: [],
      });
      newCuratorAlias = '';
      newCuratorKey = '';
      newCuratorShardDir = '';
      newCuratorRelay = '';
      await refreshAll();
      await runSearch();
      notice = { kind: 'info', text: 'Curator subscription verified and saved.' };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleRemoveCurator(alias: string) {
    try {
      curators = await removeCuratorSubscription(alias);
      await refreshAll();
      await runSearch();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleIncomingFilePaths(rawPaths: string[]) {
    const partition = partitionDroppedPaths(rawPaths);
    if (partition.all.length === 0) return;

    notice = null;
    const summaryParts: string[] = [];
    const errorParts: string[] = [];

    // 1. Install Stage A (.zdict) and Stage B (.rnlm) codecs first so any .rpk dropped alongside them unlocks immediately
    let codecsInstalled = 0;
    for (const item of partition.codecs) {
      try {
        const installed = await installCodecArtifact(item.path, null);
        codecsInstalled += 1;
        summaryParts.push(
          t('drop.codec_installed', {
            id: installed.codec_id,
            codec: installed.codec,
            size: formatBytes(installed.byte_len),
          })
        );
      } catch (err) {
        errorParts.push(
          t('drop.error', {
            file: item.filename,
            error: err instanceof Error ? err.message : String(err),
          })
        );
      }
    }

    // 2. Import dropped/opened books (.rbk, .rbook, .epub, .pdf, .fb2, .cbz, .cbr, .djvu, .mobi, .azw3, .txt)
    const importedBooks: CachedBookEntry[] = [];
    for (const item of partition.books) {
      try {
        const added = await importLocalBook({
          path: item.path,
          title: null,
          author: null,
          language: null,
          year: null,
        });
        importedBooks.push(added);
      } catch (err) {
        errorParts.push(
          t('drop.error', {
            file: item.filename,
            error: err instanceof Error ? err.message : String(err),
          })
        );
      }
    }

    if (importedBooks.length > 0 || codecsInstalled > 0) {
      await refreshAll();
    }

    // 3. Open .rpk solid pack in RpkBrowserModal (or refresh an already-open RpkBrowserModal after codec install)
    if (partition.rpks.length > 0) {
      const targetPack = partition.rpks[0];
      openReaderBook = null;
      openReaderRpk = null;
      rpkInitialPath = targetPack.path;
      rpkRefreshNonce += 1;
      showRpkModal = true;
      summaryParts.push(t('drop.rpk_opened', { name: targetPack.filename }));
    } else if (codecsInstalled > 0 && showRpkModal) {
      rpkRefreshNonce += 1;
    }

    // 4. Single-book drop/double-click opens immediately in ReaderModal; batch drops land cleanly on Library shelf
    if (importedBooks.length > 0) {
      if (shouldAutoOpenSingleBook(partition) && importedBooks.length === 1) {
        const book = importedBooks[0];
        showRpkModal = false;
        openReaderRpk = null;
        openReaderBook = book;
        summaryParts.push(
          t('drop.imported_opened', {
            title: book.title,
            size: formatBytes(book.size_bytes),
          })
        );
      } else {
        if (partition.rpks.length === 0) {
          activeTab = 'library';
        }
        summaryParts.push(t('drop.imported_batch', { count: importedBooks.length }));
      }
    }

    if (partition.unsupported.length > 0) {
      errorParts.push(
        t('drop.unsupported', {
          files: partition.unsupported.map((u) => u.filename).join(', '),
        })
      );
    }

    if (errorParts.length > 0 && summaryParts.length === 0) {
      notice = { kind: 'error', text: errorParts.join(' · ') };
    } else if (errorParts.length > 0) {
      notice = { kind: 'info', text: `${summaryParts.join(' · ')} (${errorParts.join(' · ')})` };
    } else if (summaryParts.length > 0) {
      notice = { kind: 'info', text: summaryParts.join(' · ') };
    }
  }

  async function handleImportBook(ev: SubmitEvent) {
    ev.preventDefault();
    const trimmed = importPath.trim();
    if (!trimmed) return;
    const lower = trimmed.toLowerCase();
    if (lower.endsWith('.rpk')) {
      rpkInitialPath = trimmed;
      rpkRefreshNonce += 1;
      showRpkModal = true;
      importPath = '';
      return;
    }
    if (lower.endsWith('.zdict') || lower.endsWith('.rnlm')) {
      importPath = '';
      importTitle = '';
      await handleIncomingFilePaths([trimmed]);
      return;
    }
    notice = null;
    try {
      const added = await importLocalBook({
        path: trimmed,
        title: importTitle.trim() || null,
        author: null,
        language: null,
        year: null,
      });
      importPath = '';
      importTitle = '';
      await refreshAll();
      notice = {
        kind: 'info',
        text: `Imported "${added.title}" (${formatBytes(added.size_bytes)}) and promoted to Hot BT v2 cache.`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleExportBook(book: CachedBookEntry, format: 'epub' | 'html') {
    exportingBookSha = book.file_sha256;
    notice = null;
    try {
      const safeStem =
        book.title
          .replace(/[^a-zA-Z0-9._-]+/g, '_')
          .replace(/^_+|_+$/g, '')
          .slice(0, 64) || 'book';
      let chosenPath: string | null = null;
      if (isTauriRuntime()) {
        chosenPath = await pickExportSavePath(safeStem, format);
        if (chosenPath === null) return;
      }
      const res =
        format === 'epub'
          ? await exportBookEpub3(book.file_sha256, chosenPath)
          : await exportBookHtml(book.file_sha256, chosenPath);
      notice = {
        kind: 'info',
        text: t('modal.reader.exported_to', {
          format: res.format.toUpperCase(),
          size: formatBytes(res.byte_len),
          path: res.output_path,
        }),
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      exportingBookSha = null;
    }
  }

  function handleOpenBookFromRpk(rpkPath: string, entry: RpkBookSummary) {
    showRpkModal = false;
    openReaderRpk = { rpkPath, editionId: entry.edition_id };
    openReaderBook = {
      file_sha256: entry.rbk_sha256 || entry.edition_id,
      work_cluster_id: entry.work_cluster_id,
      title: entry.title,
      author: entry.author,
      format: 'rbk',
      language: entry.language,
      year: null,
      size_bytes: entry.rbk_byte_len,
      bt2_merkle_root: null,
      v2_infohash: null,
      v2_torrent_path: null,
      file_path: rpkPath,
      acquired_at: Math.floor(Date.now() / 1000),
      last_accessed_at: Math.floor(Date.now() / 1000),
      pinned_by_user: false,
      seeding_active: false,
      bytes_uploaded: 0,
      source_tier: 'rpk-extracted',
    };
  }

  async function handleSaveSettings(ev: SubmitEvent) {
    ev.preventDefault();
    if (!status) return;
    notice = null;
    let transport: PrivacyTransport;
    if (privacyMode === 'i2p_sam') {
      transport = {
        mode: 'i2p_sam',
        sam_host: i2pSamHost.trim() || '127.0.0.1',
        sam_port: Number(i2pSamPort) || 7656,
        inbound_quantity: 3,
        outbound_quantity: 3,
        inbound_length: 3,
        outbound_length: 3,
      };
    } else if (privacyMode === 'socks5') {
      transport = {
        mode: 'socks5',
        host: socksHost.trim() || '127.0.0.1',
        port: Number(socksPort) || 9050,
        username: null,
        password: null,
        enable_dht: false,
      };
    } else if (privacyMode === 'wire_guard_interface') {
      transport = {
        mode: 'wire_guard_interface',
        interface: wgInterface.trim() || 'wg0',
        listen_port: 0,
        enable_dht: true,
      };
    } else {
      transport = {
        mode: 'clearnet',
        listen_interfaces: '0.0.0.0:0',
        enable_dht: true,
        dht_loopback_mode: false,
      };
    }

    try {
      status = await updateSettings({
        ...status.settings,
        rolling_cache_budget_bytes: Math.max(1, Math.round(cacheBudgetGb)) * 1024 * 1024 * 1024,
        upload_rate_limit_kbps: Math.max(0, Math.round(uploadLimitKbps)),
        background_seeding_enabled: backgroundSeeding,
        canonicalize_on_promote: canonicalizeOnPromote,
        privacy_transport: transport,
        offline_sqlite_path: offlineSqlitePath.trim() || null,
        ui_locale: uiLocalePref,
      });
      await refreshAll();
      notice = { kind: 'info', text: 'Seeding budget, upload cap, and privacy transport updated.' };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function openInvitePreview(rawInput: string) {
    const trimmed = rawInput.trim();
    if (!trimmed) return;
    previewLoading = true;
    importModalError = null;
    notice = null;
    try {
      importPreview = await previewCuratorInput(trimmed);
      activeTab = 'curators';
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      previewLoading = false;
    }
  }

  async function handlePackFileSelected(ev: Event) {
    const input = ev.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    try {
      const text = await file.text();
      await openInvitePreview(text);
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      input.value = '';
    }
  }

  async function handleConfirmInvite(invite: CuratorInvite) {
    importModalBusy = true;
    importModalError = null;
    try {
      curators = await confirmSubscribeInvite(invite);
      importPreview = null;
      inviteOrPackInput = '';
      await refreshAll();
      await runSearch();
      notice = { kind: 'info', text: `Subscribed to "${invite.alias}".` };
    } catch (err) {
      importModalError = err instanceof Error ? err.message : String(err);
    } finally {
      importModalBusy = false;
    }
  }

  async function handleConfirmPack(pack: CuratorPack) {
    importModalBusy = true;
    importModalError = null;
    try {
      const rep = await confirmImportCuratorPack(pack, null);
      curators = rep.subscriptions;
      importPreview = null;
      inviteOrPackInput = '';
      await refreshAll();
      await runSearch();
      notice = {
        kind: 'info',
        text: `Imported ${rep.curators_imported} curator${rep.curators_imported === 1 ? '' : 's'} from "${rep.pack_name}".`,
      };
    } catch (err) {
      importModalError = err instanceof Error ? err.message : String(err);
    } finally {
      importModalBusy = false;
    }
  }

  async function handleCopyInviteLink(alias: string) {
    notice = null;
    try {
      const uri = await exportCuratorInvite(alias);
      await navigator.clipboard.writeText(uri);
      copiedInviteAlias = alias;
      notice = { kind: 'info', text: `Copied clickable raivo:// invite link for "${alias}".` };
      setTimeout(() => {
        if (copiedInviteAlias === alias) copiedInviteAlias = null;
      }, 2200);
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleExportPack() {
    notice = null;
    try {
      const pack = await exportCuratorPack('My Raivo Archive Pack', 'Exported curator subscriptions');
      const json = JSON.stringify(pack, null, 2);
      const blob = new Blob([json], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = 'raivo-curator-pack.json';
      a.click();
      URL.revokeObjectURL(url);
      notice = {
        kind: 'info',
        text: `Exported ${pack.curators.length} curator${pack.curators.length === 1 ? '' : 's'} to raivo-curator-pack.json.`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleSubscribeRecommended(rec: DiscoveredCurator) {
    notice = null;
    try {
      curators = await subscribeRecommendedCurator(rec.canonical_id);
      await refreshAll();
      await runSearch();
      notice = {
        kind: 'info',
        text: `Subscribed to "${rec.alias}" (vouched by ${rec.recommended_by.join(', ')}).`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleCheckUpdates(silent = false) {
    if (checkingUpdates) return;
    checkingUpdates = true;
    updateError = null;
    try {
      const res = await checkForUpdates();
      updateInfo = res;
      if (res.update_available) {
        notice = {
          kind: 'info',
          text: `Update available: Raivo Archive ${res.latest_tag} (current v${res.current_version}). Click the version badge to update.`,
        };
      } else if (!silent) {
        notice = {
          kind: 'info',
          text: `Raivo Archive v${res.current_version} is up to date (latest ${res.latest_tag}).`,
        };
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      updateError = msg;
      if (!silent) {
        notice = { kind: 'error', text: msg };
      }
    } finally {
      checkingUpdates = false;
    }
  }

  async function handleInstallUpdate() {
    if (!updateInfo || installingUpdate) return;
    installingUpdate = true;
    updateError = null;
    notice = null;
    try {
      const outcome = await installLatestUpdate(updateInfo);
      notice = { kind: 'info', text: outcome.message };
      showUpdatePopover = false;
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      updateError = msg;
      notice = { kind: 'error', text: msg };
    } finally {
      installingUpdate = false;
    }
  }

  async function handleOpenReleases(url?: string) {
    notice = null;
    try {
      await openReleasePage(
        url ?? updateInfo?.release_url ?? 'https://github.com/Raviolli1/Raivo-Archive/releases'
      );
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handlePickBooksFolder() {
    notice = null;
    try {
      const picked = await pickBooksStorageFolder();
      if (picked) {
        booksStorageDirDraft = picked;
      }
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleSaveBooksStorageDir(ev: SubmitEvent) {
    ev.preventDefault();
    if (savingStorage) return;
    savingStorage = true;
    notice = null;
    try {
      const target = booksStorageDirDraft.trim() || null;
      const res = await setBooksStorageDir(target, migrateExistingBooks);
      status = res.status;
      await refreshAll();
      const movedNote =
        res.books_moved > 0
          ? ` Moved ${res.books_moved} existing book${res.books_moved === 1 ? '' : 's'} and re-attached Hot v2 seeds.`
          : '';
      notice = {
        kind: 'info',
        text: `Downloaded books folder set to ${res.effective_books_dir}.${movedNote}`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      savingStorage = false;
    }
  }

  async function handleResetBooksStorageDir() {
    if (savingStorage) return;
    savingStorage = true;
    notice = null;
    try {
      const res = await setBooksStorageDir(null, migrateExistingBooks);
      status = res.status;
      await refreshAll();
      const movedNote =
        res.books_moved > 0
          ? ` Moved ${res.books_moved} existing book${res.books_moved === 1 ? '' : 's'} back.`
          : '';
      notice = {
        kind: 'info',
        text: `Reset downloaded books folder to default (${res.effective_books_dir}).${movedNote}`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      savingStorage = false;
    }
  }

  async function handleOpenBooksFolder() {
    notice = null;
    try {
      await openBooksFolder();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  function buildSwarmTrackerReq() {
    const parseOptInt = (raw: string): number | null => {
      const t = raw.trim();
      if (!t) return null;
      const n = Number(t);
      return Number.isFinite(n) && n >= 0 ? Math.floor(n) : null;
    };
    return {
      input: swarmInput.trim(),
      alias: swarmAlias.trim() || null,
      min_seeders: parseOptInt(swarmMinSeeders),
      max_seeders: parseOptInt(swarmMaxSeeders),
      match_query: swarmMatchQuery.trim() || null,
      limit: parseOptInt(swarmLimit),
      sort_rarest_first: swarmRarestFirst,
    };
  }

  async function handleSwarmFileSelected(ev: Event) {
    const inputEl = ev.currentTarget as HTMLInputElement;
    const file = inputEl.files?.[0];
    inputEl.value = '';
    if (!file) return;
    try {
      const text = await file.text();
      swarmInput = text;
      if (!swarmAlias.trim()) {
        swarmAlias = file.name.replace(/\.(json|jsonl|ndjson|csv|tsv|txt)$/i, '');
      }
      await handlePreviewSwarmTracker();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handlePreviewSwarmTracker() {
    if (swarmBusy || !swarmInput.trim()) return;
    swarmBusy = true;
    notice = null;
    try {
      swarmPreview = await previewSwarmTracker(buildSwarmTrackerReq());
      notice = {
        kind: 'info',
        text: `Parsed ${swarmPreview.total_parsed} swarm${swarmPreview.total_parsed === 1 ? '' : 's'} — ${swarmPreview.matched_count} matched (${swarmPreview.endangered_count} endangered ≤3 seeders).`,
      };
    } catch (err) {
      swarmPreview = null;
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      swarmBusy = false;
    }
  }

  async function handleImportSwarmTracker() {
    if (swarmBusy || !swarmInput.trim()) return;
    swarmBusy = true;
    notice = null;
    try {
      const report = await importSwarmTrackerCatalog(buildSwarmTrackerReq());
      curators = report.subscriptions;
      await refreshAll();
      await runSearch();
      notice = {
        kind: 'info',
        text: `Imported ${report.entries_imported} torrent${report.entries_imported === 1 ? '' : 's'} as "${report.alias}". Searchable now in Discover!`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      swarmBusy = false;
    }
  }

  async function handleExportSwarmPinCatalog() {
    if (swarmBusy || !swarmInput.trim()) return;
    swarmBusy = true;
    notice = null;
    try {
      const catalog = await exportSwarmTrackerPinCatalog(buildSwarmTrackerReq());
      const blob = new Blob([JSON.stringify(catalog, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      const slug = (swarmAlias.trim() || 'swarm-tracker')
        .toLowerCase()
        .replace(/[^a-z0-9]+/g, '-')
        .replace(/^-+|-+$/g, '');
      a.href = url;
      a.download = `${slug || 'swarm-tracker'}-library-pin-catalog.json`;
      document.body.appendChild(a);
      a.click();
      a.remove();
      URL.revokeObjectURL(url);
      notice = {
        kind: 'info',
        text: `Exported ${catalog.candidates.length} candidate${catalog.candidates.length === 1 ? '' : 's'} for library-pin --catalog.`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      swarmBusy = false;
    }
  }

  function handleWindowClick(ev: MouseEvent) {
    if (
      showUpdatePopover &&
      versionWrapEl &&
      ev.target instanceof Node &&
      !versionWrapEl.contains(ev.target)
    ) {
      showUpdatePopover = false;
    }
  }

  function handleWindowDragOver(ev: DragEvent) {
    ev.preventDefault();
  }

  function handleWindowDropPreventNav(ev: DragEvent) {
    ev.preventDefault();
    if (!isTauriRuntime() && ev.dataTransfer?.files && ev.dataTransfer.files.length > 0) {
      dragDropActive = false;
      dragPreviewFiles = [];
      const names = Array.from(ev.dataTransfer.files).map((f) => f.name);
      void handleIncomingFilePaths(names);
    }
  }

  function handleWindowBlur() {
    if (dragDropActive) {
      dragDropActive = false;
      dragPreviewFiles = [];
    }
  }

  function handleGlobalKey(ev: KeyboardEvent) {
    if (ev.key === 'Escape' && dragDropActive) {
      dragDropActive = false;
      dragPreviewFiles = [];
      return;
    }
    if (ev.key === 'Escape' && showUpdatePopover) {
      showUpdatePopover = false;
      return;
    }
    if (ev.key === '/' && document.activeElement?.tagName !== 'INPUT' && document.activeElement?.tagName !== 'TEXTAREA') {
      ev.preventDefault();
      activeTab = 'discover';
      searchInputEl?.focus();
    }
  }

  onMount(async () => {
    window.addEventListener('keydown', handleGlobalKey);
    window.addEventListener('click', handleWindowClick);
    window.addEventListener('dragover', handleWindowDragOver);
    window.addEventListener('drop', handleWindowDropPreventNav);
    window.addEventListener('blur', handleWindowBlur);
    await refreshAll();
    await runSearch();

    unlistenDeepLinks = await listenDeepLinks((uri) => {
      void openInvitePreview(uri);
    });
    const pending = await takePendingDeepLinks();
    if (pending.length > 0) {
      await openInvitePreview(pending[0]);
    }

    unlistenOpenFiles = await listenOpenFiles((paths) => {
      void handleIncomingFilePaths(paths);
    });
    const pendingFiles = await takePendingOpenFiles();
    if (pendingFiles.length > 0) {
      await handleIncomingFilePaths(pendingFiles);
    }

    unlistenFileDrop = await listenWindowFileDrop((ev) => {
      if (ev.type === 'enter') {
        dragDropActive = true;
        dragPreviewFiles = partitionDroppedPaths(ev.paths).all;
      } else if (ev.type === 'over') {
        dragDropActive = true;
      } else if (ev.type === 'drop') {
        dragDropActive = false;
        dragPreviewFiles = [];
        if (ev.paths.length > 0) {
          void handleIncomingFilePaths(ev.paths);
        }
      } else {
        dragDropActive = false;
        dragPreviewFiles = [];
      }
    });

    if (isTauriRuntime() && status?.settings.privacy_transport.mode !== 'i2p_sam') {
      autoUpdateTimer = setTimeout(() => {
        void handleCheckUpdates(true);
      }, 2000);
    }
  });

  onDestroy(() => {
    window.removeEventListener('keydown', handleGlobalKey);
    window.removeEventListener('click', handleWindowClick);
    window.removeEventListener('dragover', handleWindowDragOver);
    window.removeEventListener('drop', handleWindowDropPreventNav);
    window.removeEventListener('blur', handleWindowBlur);
    unlistenDeepLinks?.();
    unlistenOpenFiles?.();
    unlistenFileDrop?.();
    if (searchDebounceTimer) clearTimeout(searchDebounceTimer);
    if (autoUpdateTimer) clearTimeout(autoUpdateTimer);
  });
</script>

<div class="app-shell">
  <header class="topbar">
    <div class="topbar-inner">
      <div class="brand">
        <div class="brand-mark" aria-hidden="true">R</div>
        <h1>Raivo Archive</h1>
        <div class="version-wrap" bind:this={versionWrapEl}>
          <button
            id="version-update-pill"
            type="button"
            class={`version-pill ${updateInfo?.update_available ? 'has-update' : ''}`}
            title={versionTooltip}
            aria-expanded={showUpdatePopover}
            aria-haspopup="dialog"
            onclick={() => {
              showUpdatePopover = !showUpdatePopover;
              if (showUpdatePopover && !updateInfo && !checkingUpdates) {
                void handleCheckUpdates(true);
              }
            }}
          >
            <span class={`version-dot ${updateInfo?.update_available ? 'update' : ''}`}></span>
            {#if checkingUpdates}
              {t('version.checking_btn')}
            {:else if updateInfo?.update_available}
              {t('version.update_available', { tag: updateInfo.latest_tag })}
            {:else}
              v{status?.app_version ?? '0.11.0'}
            {/if}
          </button>

          {#if showUpdatePopover}
            <div class="version-popover" role="dialog" aria-label={t('version.panel_title')}>
              <div class="version-popover-head">
                <strong>{t('app.name')} v{status?.app_version ?? '0.11.0'}</strong>
                {#if updateInfo?.update_available}
                  <span class="tag tag-accent">{t('version.update_available', { tag: updateInfo.latest_tag })}</span>
                {:else if updateInfo}
                  <span class="tag tag-sage">{t('version.up_to_date')}</span>
                {/if}
              </div>

              {#if updateError}
                <p style="margin: 6px 0 10px; font-size: 0.82rem; color: var(--danger);">
                  {updateError}
                </p>
              {:else if updateInfo?.update_available}
                <p style="margin: 4px 0 6px; font-size: 0.82rem; color: var(--ink-secondary);">
                  {t('version.update_available', { tag: updateInfo.latest_tag })}{#if updateInfo.installer_size_bytes} ({formatBytes(updateInfo.installer_size_bytes)}){/if}.
                </p>
                {#if updateInfo.release_notes}
                  <div class="version-popover-notes">{updateInfo.release_notes.slice(0, 600)}</div>
                {/if}
              {:else if updateInfo}
                <p style="margin: 4px 0 10px; font-size: 0.82rem; color: var(--ink-secondary);">
                  {t('version.up_to_date')} ({updateInfo.latest_tag})
                </p>
              {:else}
                <p style="margin: 4px 0 10px; font-size: 0.82rem; color: var(--ink-secondary);">
                  {checkingUpdates ? t('version.checking_github') : t('version.panel_sub')}
                </p>
              {/if}

              <div class="action-row" style="flex-wrap: wrap;">
                {#if updateInfo?.update_available}
                  <button
                    id="popover-install-update-btn"
                    type="button"
                    class="btn btn-primary"
                    disabled={installingUpdate}
                    onclick={() => void handleInstallUpdate()}
                  >
                    {#if installingUpdate}
                      {t('version.downloading')}
                    {:else if updateInfo.direct_install_supported}
                      {t('version.install_direct', { tag: updateInfo.latest_tag })}
                    {:else}
                      {t('version.open_release', { tag: updateInfo.latest_tag })}
                    {/if}
                  </button>
                {/if}
                <button
                  id="popover-check-updates-btn"
                  type="button"
                  class="btn btn-secondary"
                  disabled={checkingUpdates || installingUpdate}
                  onclick={() => void handleCheckUpdates(false)}
                >
                  {checkingUpdates ? t('version.checking_btn') : t('version.check_btn')}
                </button>
                <button
                  type="button"
                  class="btn btn-ghost"
                  onclick={() => void handleOpenReleases()}
                >
                  {t('version.releases_btn')}
                </button>
              </div>
            </div>
          {/if}
        </div>
      </div>

      <form
        class="search-wrap"
        onsubmit={(e) => {
          e.preventDefault();
          activeTab = 'discover';
          resetPageAndSearch();
        }}
      >
        <input
          id="global-search-input"
          bind:this={searchInputEl}
          class="search-input"
          type="search"
          placeholder={t('topbar.search_placeholder')}
          bind:value={queryText}
          oninput={() => {
            if (activeTab === 'discover') scheduleSearch();
          }}
        />
        <span class="search-shortcut">/</span>
      </form>

      <nav class="nav-tabs" aria-label={t('nav.aria')}>
        <button
          id="tab-discover"
          class={`nav-tab ${activeTab === 'discover' ? 'active' : ''}`}
          onclick={() => (activeTab = 'discover')}>{t('nav.discover')}</button
        >
        <button
          id="tab-library"
          class={`nav-tab ${activeTab === 'library' ? 'active' : ''}`}
          onclick={() => (activeTab = 'library')}
        >
          {t('nav.library', { count: localBooks.length })}
        </button>
        <button
          id="tab-curators"
          class={`nav-tab ${activeTab === 'curators' ? 'active' : ''}`}
          onclick={() => (activeTab = 'curators')}
        >
          {t('nav.sources', { count: totalSourceCount })}
        </button>
        <button
          id="tab-settings"
          class={`nav-tab ${activeTab === 'settings' ? 'active' : ''}`}
          onclick={() => (activeTab = 'settings')}>{t('nav.settings')}</button
        >
      </nav>

      <select
        id="topbar-locale-select"
        class="locale-select"
        aria-label={t('topbar.language_aria')}
        title={t('topbar.language_aria')}
        value={uiLocalePref}
        onchange={(e) => void handleChangeUiLocale((e.currentTarget as HTMLSelectElement).value)}
      >
        <option value="auto">🌐 Auto ({getLocaleMeta(systemDetectedLocale).nativeName})</option>
        {#each SUPPORTED_UI_LOCALES as loc (loc.code)}
          <option value={loc.code}>{loc.nativeName}</option>
        {/each}
      </select>

      <button
        id="open-wifi-sync-btn"
        class={`sync-trigger ${wifiSync?.running ? 'live' : ''}`}
        onclick={() => (showWifiModal = true)}
      >
        <span class={`dot ${wifiSync?.running ? 'live' : ''}`}></span>
        {wifiSync?.running ? t('topbar.wifi_sync_live', { port: wifiSync.port }) : t('topbar.send_to_ereader')}
      </button>
    </div>
  </header>

  <main class="main-content">
    {#if notice}
      <div class={`notice ${notice.kind === 'error' ? 'notice-error' : 'notice-info'}`}>
        <span>{notice.text}</span>
        <button class="btn btn-ghost" onclick={() => (notice = null)}>{t('topbar.dismiss')}</button>
      </div>
    {/if}

    {#if activeTab === 'discover'}
      <section class="facet-bar" aria-label={t('discover.facets_aria')}>
        <div class="facet-group">
          <label for="facet-format">{t('discover.format')}</label>
          <select id="facet-format" bind:value={filterFormat} onchange={resetPageAndSearch}>
            <option value="">{t('discover.format_all')}</option>
            {#each dynamicFormatFacets as bucket (bucket.value)}
              <option value={bucket.value}>
                {bucket.value.toUpperCase()}{bucket.count > 0 ? ` (${formatCount(bucket.count, activeLocale)})` : ''}
              </option>
            {/each}
          </select>
        </div>

        <div class="facet-group">
          <label for="facet-lang">{t('discover.language')}</label>
          <select id="facet-lang" bind:value={filterLanguage} onchange={resetPageAndSearch}>
            <option value="">{t('discover.language_any')}</option>
            {#each dynamicLanguageFacets as bucket (bucket.value)}
              <option value={bucket.value}>
                {formatCatalogLanguage(bucket.value, activeLocale)}{bucket.count > 0 ? ` (${formatCount(bucket.count, activeLocale)})` : ''}
              </option>
            {/each}
          </select>
        </div>

        <div class="facet-group">
          <label for="facet-year-min">{t('discover.years')}</label>
          <input
            id="facet-year-min"
            type="number"
            placeholder={t('discover.year_from')}
            bind:value={filterYearMin}
            onchange={resetPageAndSearch}
          />
          <span>–</span>
          <input
            id="facet-year-max"
            type="number"
            placeholder={t('discover.year_to')}
            bind:value={filterYearMax}
            onchange={resetPageAndSearch}
          />
        </div>

        <div class="facet-group">
          <label for="facet-sort">{t('discover.sort')}</label>
          <select id="facet-sort" bind:value={sortBy} onchange={resetPageAndSearch}>
            <option value="relevance">{t('discover.sort_relevance')}</option>
            <option value="year_desc">{t('discover.sort_year_desc')}</option>
            <option value="year_asc">{t('discover.sort_year_asc')}</option>
            <option value="size_asc">{t('discover.sort_size_asc')}</option>
            <option value="size_desc">{t('discover.sort_size_desc')}</option>
            <option value="demand_desc">{t('discover.sort_demand_desc')}</option>
          </select>
        </div>

        <label class="facet-toggle">
          <input
            id="facet-stem-toggle"
            type="checkbox"
            bind:checked={filterStemOnly}
            onchange={resetPageAndSearch}
          />
          {t('discover.stem_only')}
        </label>

        {#if totalSourceCount > 1}
          <div class="facet-group">
            <label for="facet-curator">{t('discover.source')}</label>
            <select id="facet-curator" bind:value={filterCurator} onchange={resetPageAndSearch}>
              <option value="">{t('discover.source_all', { count: totalSourceCount })}</option>
              {#each curators as c (c.alias)}
                <option value={c.alias}>✓ {c.alias}</option>
              {/each}
              {#each opdsCatalogs.filter((c) => c.enabled) as cat (cat.id)}
                <option value={cat.alias}>OPDS: {cat.alias}</option>
              {/each}
              {#each nostrRelays.filter((r) => r.enabled && r.nip35_enabled) as relay (relay.id)}
                <option value={relay.alias}>Nostr: {relay.alias}</option>
              {/each}
            </select>
          </div>
        {/if}

        <button
          id="toggle-more-filters-btn"
          type="button"
          class={`btn ${showMoreFilters || activeAdvancedFilterCount > 0 ? 'btn-secondary' : 'btn-ghost'}`}
          onclick={() => (showMoreFilters = !showMoreFilters)}
        >
          {showMoreFilters ? t('discover.less_filters') : t('discover.more_filters')}{activeAdvancedFilterCount > 0 ? ` (${activeAdvancedFilterCount})` : ''}
        </button>

        <div class="facet-meta">
          {#if searching}
            {t('discover.querying')}
          {:else if searchResult}
            {#if searchResult.total_candidates_matched > searchResult.hits.length}
              {t('discover.stats_total', {
                results: formatCount(searchResult.hits.length, activeLocale),
                total: formatCount(searchResult.total_candidates_matched, activeLocale),
                sources: searchResult.curators_queried,
                bytes: formatBytes(searchResult.telemetry.remote_bytes_fetched),
              })}
            {:else}
              {t('discover.stats', {
                results: formatCount(searchResult.hits.length, activeLocale),
                sources: searchResult.curators_queried,
                bytes: formatBytes(searchResult.telemetry.remote_bytes_fetched),
              })}
            {/if}
          {/if}
        </div>
      </section>

      {#if showMoreFilters}
        <section class="advanced-filter-bar" aria-label={t('discover.more_filters')}>
          <div class="facet-group">
            <label for="facet-isbn">{t('discover.isbn_label')}</label>
            <input
              id="facet-isbn"
              type="text"
              dir="ltr"
              placeholder={t('discover.isbn_placeholder')}
              bind:value={filterIsbn13}
              onchange={resetPageAndSearch}
            />
          </div>

          <div class="facet-group">
            <label for="facet-doi">{t('discover.doi_label')}</label>
            <input
              id="facet-doi"
              type="text"
              dir="ltr"
              placeholder={t('discover.doi_placeholder')}
              bind:value={filterDoi}
              onchange={resetPageAndSearch}
            />
          </div>

          <div class="facet-group">
            <label for="facet-size-min">{t('discover.size_label')}</label>
            <input
              id="facet-size-min"
              type="number"
              min="0"
              step="0.5"
              placeholder={t('discover.size_min')}
              bind:value={filterMinSizeMb}
              onchange={resetPageAndSearch}
            />
            <span>–</span>
            <input
              id="facet-size-max"
              type="number"
              min="0"
              step="0.5"
              placeholder={t('discover.size_max')}
              bind:value={filterMaxSizeMb}
              onchange={resetPageAndSearch}
            />
          </div>

          <label class="facet-toggle">
            <input
              id="facet-p2p-toggle"
              type="checkbox"
              bind:checked={filterP2pOnly}
              onchange={resetPageAndSearch}
            />
            {t('discover.p2p_only')}
          </label>
        </section>
      {/if}

      {#if activeFilterChips.length > 0}
        <div class="active-filter-chips">
          {#each activeFilterChips as chip (chip.id)}
            <button type="button" class="filter-chip" onclick={chip.clear}>
              <span>{chip.label}</span>
              <span aria-hidden="true">×</span>
            </button>
          {/each}
          <button type="button" class="btn btn-ghost" onclick={clearAllFilters}>
            {t('discover.clear_filters')}
          </button>
        </div>
      {/if}

      {#if (searchResult?.language_facets?.length ?? 0) > 1 || (filterLanguage && dynamicLanguageFacets.length > 0)}
        <div class="lang-facet-strip" role="group" aria-label={t('discover.language_strip_aria')}>
          <button
            type="button"
            class={`lang-facet-pill ${filterLanguage === '' ? 'active' : ''}`}
            onclick={() => {
              if (filterLanguage !== '') {
                filterLanguage = '';
                resetPageAndSearch();
              }
            }}
          >
            <span>{t('discover.language_all_pill')}</span>
            {#if totalLanguageFacetDocs > 0}
              <span class="lang-facet-count">{formatCount(totalLanguageFacetDocs, activeLocale)}</span>
            {/if}
          </button>
          {#each dynamicLanguageFacets.slice(0, 12) as bucket (bucket.value)}
            <button
              type="button"
              class={`lang-facet-pill ${filterLanguage === bucket.value ? 'active' : ''}`}
              title={formatCatalogLanguage(bucket.value, activeLocale)}
              onclick={() => {
                filterLanguage = filterLanguage === bucket.value ? '' : bucket.value;
                resetPageAndSearch();
              }}
            >
              <span>{shortCatalogLanguageName(bucket.value, activeLocale)}</span>
              <span class="lang-facet-count">{formatCount(bucket.count, activeLocale)}</span>
            </button>
          {/each}
        </div>
      {/if}

      {#if totalSourceCount === 0 && !status?.settings.offline_sqlite_path}
        <div class="empty-state">
          <h2>{t('discover.empty_title')}</h2>
          <p>{t('discover.empty_body')}</p>
          <div class="action-row" style="justify-content: center; flex-wrap: wrap;">
            <button
              id="enable-starter-catalog-btn"
              class="btn btn-primary"
              disabled={enablingStarter}
              onclick={() => void handleEnableStarterCatalog()}
            >
              {enablingStarter ? t('discover.connecting_starter') : t('discover.connect_starter')}
            </button>
            <button class="btn btn-secondary" onclick={() => (activeTab = 'curators')}>
              {t('discover.connect_sources_btn')}
            </button>
            <button id="bootstrap-sample-btn" class="btn btn-secondary" onclick={handleBootstrapSample}>
              {t('discover.load_demo_btn')}
            </button>
          </div>
        </div>
      {:else if searchResult && searchResult.hits.length === 0}
        <div class="empty-state">
          <h2>{t('discover.no_matches_title')}</h2>
          <p>{t('discover.no_matches_body')}</p>
          <button class="btn btn-secondary" onclick={clearAllFilters}>
            {t('discover.clear_filters')}
          </button>
        </div>
      {:else if searchResult}
        <div class="book-list">
          {#each enrichedHits as { hit, cached, busy } (hit.doc.file_sha256 ?? hit.doc.work_cluster_id)}
            <article class="book-row">
              <div class="book-info">
                <h2 class="book-title">
                  <button
                    type="button"
                    class="book-title-btn"
                    onclick={() => (selectedDetailHit = hit)}
                  >
                    {hit.doc.title}
                  </button>
                </h2>
                <p class="book-author">{hit.doc.author ?? t('discover.unknown_author')}</p>
                <div class="meta-line">
                  <span class="tag tag-format">{hit.doc.format}</span>
                  {#if hit.doc.year}
                    <span>{hit.doc.year}</span>
                  {/if}
                  {#if hit.doc.language}
                    <span class="tag" title={formatCatalogLanguage(hit.doc.language, activeLocale)}>
                      {shortCatalogLanguageName(hit.doc.language, activeLocale)}
                    </span>
                  {/if}
                  {#if hit.doc.filesize > 0}
                    <span>{formatBytes(hit.doc.filesize)}</span>
                  {/if}
                  {#if hit.doc.is_stem}
                    <span class="tag tag-amber">STEM</span>
                  {/if}
                  {#if (hit.sources?.length ?? 0) > 1}
                    <span class="tag tag-accent">{t('discover.sources_merged', { count: hit.sources?.length ?? 0 })}</span>
                  {/if}
                  {#each hit.curators_vouching as voucher}
                    <span class="tag tag-sage">✓ {voucher}</span>
                  {/each}
                  {#if hit.doc.file_sha256}
                    <span class="mono" title={hit.doc.file_sha256}>sha256:{shortHash(hit.doc.file_sha256)}</span>
                  {/if}
                </div>

                {#if !cached && hit.sources && (hit.sources.length > 1 || hit.sources[0]?.source_kind === 'opds' || hit.sources[0]?.source_kind === 'nostr' || hit.sources[0]?.v1_infohash || hit.sources[0]?.v2_infohash)}
                  <div class="mirror-strip" aria-label="Available Mirrors">
                    {#each hit.sources as mirror, mIdx (`${mirror.source_label}-${mirror.format}-${mIdx}`)}
                      <button
                        type="button"
                        class={`mirror-chip ${mirrorChipKind(mirror)}`}
                        disabled={busy}
                        title={`${mirror.source_label}${mirror.trackers?.length ? ` (${mirror.trackers.length})` : ''}`}
                        onclick={() => void handleDownloadPreferredMirror(hit.doc, mirror, hit.sources ?? [])}
                      >
                        {mirrorChipLabel(mirror)}
                      </button>
                    {/each}
                  </div>
                {/if}
              </div>

              <div class="book-actions">
                {#if cached}
                  <div class="action-row">
                    <button class="btn btn-primary" onclick={() => (openReaderBook = cached)}>
                      {t('discover.read_format', { format: cached.format.toUpperCase() })}
                    </button>
                    <button class="btn btn-secondary" onclick={() => (selectedDetailHit = hit)}>
                      {t('discover.details_btn')}
                    </button>
                    <button class="btn btn-secondary" onclick={() => (showWifiModal = true)}>
                      {t('discover.ereader_btn')}
                    </button>
                  </div>
                  <span class="tag tag-sage">
                    {cached.seeding_active ? t('discover.cached_seeding') : t('discover.saved_locally')}
                  </span>
                {:else}
                  <div class="action-row">
                    <button
                      class="btn btn-primary"
                      disabled={busy}
                      onclick={() => void handleDownload(hit.doc, hit.sources ?? [])}
                    >
                      {busy ? t('discover.fetching') : t('discover.one_click_download')}
                    </button>
                    <button class="btn btn-secondary" onclick={() => (selectedDetailHit = hit)}>
                      {t('discover.details_btn')}
                    </button>
                  </div>
                  <span style="font-size: 0.78rem; color: var(--ink-muted);">
                    {transportHint(hit.doc, hit.sources)}
                  </span>
                {/if}
              </div>
            </article>
          {/each}
        </div>

        {#if paginationMeta.count > 0 && (currentPage > 1 || paginationMeta.hasMore || paginationMeta.total > 20)}
          <nav class="pagination-bar" aria-label="Pagination">
            <span class="pagination-info">
              {t('discover.page_showing', {
                from: formatCount(paginationMeta.from, activeLocale),
                to: formatCount(paginationMeta.to, activeLocale),
                total: formatCount(paginationMeta.total, activeLocale),
              })}
            </span>

            <div class="pagination-controls">
              <select
                id="discover-page-size"
                aria-label="Results per page"
                value={pageSize}
                onchange={(e) => {
                  pageSize = Number((e.currentTarget as HTMLSelectElement).value) || 40;
                  resetPageAndSearch();
                }}
              >
                <option value={20}>{t('discover.per_page', { count: 20 })}</option>
                <option value={40}>{t('discover.per_page', { count: 40 })}</option>
                <option value={80}>{t('discover.per_page', { count: 80 })}</option>
              </select>

              <button
                id="discover-prev-page"
                type="button"
                class="btn btn-secondary"
                disabled={searching || currentPage <= 1}
                onclick={() => goToPage(currentPage - 1)}
              >
                {t('discover.prev_page')}
              </button>

              <span class="mono" style="padding: 0 4px;">
                {#if paginationMeta.totalPages > 1}
                  {t('discover.page_of', {
                    page: formatCount(currentPage, activeLocale),
                    pages: formatCount(paginationMeta.totalPages, activeLocale),
                  })}
                {:else}
                  {t('discover.page_num', { page: formatCount(currentPage, activeLocale) })}
                {/if}
              </span>

              <button
                id="discover-next-page"
                type="button"
                class="btn btn-secondary"
                disabled={searching || !paginationMeta.hasMore}
                onclick={() => goToPage(currentPage + 1)}
              >
                {t('discover.next_page')}
              </button>
            </div>
          </nav>
        {/if}
      {/if}
    {:else if activeTab === 'library'}
      {#if status}
        <section class="panel">
          <div class="meter-header">
            <div>
              <strong>{t('library.cache_title')}</strong>
              <span style="margin-inline-start: 8px; color: var(--ink-secondary);">
                {t('library.cache_of', {
                  used: formatBytes(status.cache.used_bytes),
                  budget: formatBytes(status.cache.budget_bytes),
                })}
              </span>
            </div>
            <div class="meta-line">
              <span class="tag tag-sage">{t('library.active_seeds', { count: status.cache.active_seeds })}</span>
              <span>{t('library.uploaded', { bytes: formatBytes(status.cache.total_uploaded_bytes) })}</span>
              <span>
                {t('library.cap', {
                  limit:
                    status.settings.upload_rate_limit_kbps === 0
                      ? t('library.unlimited')
                      : `${status.settings.upload_rate_limit_kbps} KiB/s`,
                })}
              </span>
            </div>
          </div>
          <div class="meter-track">
            <div class="meter-fill" style={`width: ${cachePercent.toFixed(1)}%;`}></div>
          </div>
        </section>
      {/if}

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 4px; flex-wrap: wrap; gap: 8px;">
          <div>
            <h2 style="margin-bottom: 2px;">{t('library.import_title')}</h2>
            <p class="panel-sub" style="margin-bottom: 0;">{t('library.import_sub')}</p>
          </div>
          <div class="action-row">
            <button
              id="library-browse-rpk-btn"
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => {
                rpkInitialPath = '';
                showRpkModal = true;
              }}
            >
              {t('library.browse_rpk')}
            </button>
            <button
              id="library-publish-shard-btn"
              type="button"
              class="btn btn-primary btn-sm"
              onclick={() => openPublishStudio(true)}
            >
              {t('publish.open_from_library')}
            </button>
          </div>
        </div>
        <form class="form-grid" style="margin-top: 12px;" onsubmit={handleImportBook}>
          <div class="field">
            <label for="import-path">{t('library.import_path_label')}</label>
            <input
              id="import-path"
              type="text"
              placeholder="/path/to/book.rbk (.rpk, .epub, .pdf, .fb2, .cbz, .zdict, .rnlm)"
              bind:value={importPath}
            />
          </div>
          <div class="field">
            <label for="import-title">{t('library.import_title_label')}</label>
            <input
              id="import-title"
              type="text"
              placeholder={t('library.import_title_placeholder')}
              bind:value={importTitle}
            />
          </div>
          <div class="field" style="justify-content: flex-end;">
            <button type="submit" class="btn btn-secondary">{t('library.import_btn')}</button>
          </div>
        </form>
        <p class="library-drop-hint">{t('drop.library_hint')}</p>
      </section>

      {#if localBooks.length === 0}
        <div class="empty-state">
          <h2>{t('library.empty_title')}</h2>
          <p>{t('library.empty_body')}</p>
          <button class="btn btn-primary" onclick={handleBootstrapSample}>
            {t('library.load_sample_btn')}
          </button>
        </div>
      {:else}
        <div class="book-list">
          {#each localBooksWithMeta as { book, progress, progressPct, noteCount } (book.file_sha256)}
            <article class="book-row">
              <div class="book-info">
                <h2 class="book-title">
                  <button
                    type="button"
                    class="book-title-btn"
                    onclick={() => openBookDetailFromLibrary(book)}
                  >
                    {book.title}
                  </button>
                </h2>
                <p class="book-author">{book.author ?? t('discover.unknown_author')}</p>
                <div class="meta-line">
                  <span class="tag tag-format">{book.format}</span>
                  {#if book.language}
                    <span class="tag" title={formatCatalogLanguage(book.language, activeLocale)}>
                      {shortCatalogLanguageName(book.language, activeLocale)}
                    </span>
                  {/if}
                  <span>{formatBytes(book.size_bytes)}</span>
                  <span class="tag">{sourceTierLabel(book.source_tier)}</span>
                  {#if book.pinned_by_user}
                    <span class="tag tag-accent">{t('library.pinned_favorite')}</span>
                  {/if}
                  {#if book.seeding_active}
                    <span class="tag tag-sage">
                      {t('library.seeding_uploaded', { bytes: formatBytes(book.bytes_uploaded) })}
                    </span>
                  {/if}
                  {#if noteCount > 0}
                    <span class="tag tag-note">
                      {t('library.notes_count', { count: noteCount })}
                    </span>
                  {/if}
                </div>
                {#if progress && (progressPct > 0 || progress.chapter_index > 0 || progress.pdf_page > 1)}
                  <div class="library-progress-wrap">
                    <div class="library-progress-meta">
                      <span class={`library-progress-label ${progressPct >= 98 ? 'is-done' : ''}`}>
                        {progressPct >= 98
                          ? t('library.progress_finished')
                          : t('library.progress_pct', { percent: progressPct })}
                      </span>
                      {#if progress.total_chapters && progress.total_chapters > 0}
                        <span class="library-progress-pos">
                          {t('library.progress_chapter', {
                            current: Math.min(progress.chapter_index + 1, progress.total_chapters),
                            total: progress.total_chapters,
                          })}
                        </span>
                      {:else if progress.total_pages && progress.total_pages > 0}
                        <span class="library-progress-pos">
                          {t('library.progress_page', {
                            current: Math.min(progress.pdf_page, progress.total_pages),
                            total: progress.total_pages,
                          })}
                        </span>
                      {/if}
                    </div>
                    <div
                      class="library-progress-track"
                      role="progressbar"
                      aria-valuenow={progressPct}
                      aria-valuemin={0}
                      aria-valuemax={100}
                      aria-label={progressPct >= 98
                        ? t('library.progress_finished')
                        : t('library.progress_pct', { percent: progressPct })}
                    >
                      <div
                        class={`library-progress-fill ${progressPct >= 98 ? 'is-done' : ''}`}
                        style={`width: ${Math.max(4, Math.min(100, progressPct))}%;`}
                      ></div>
                    </div>
                  </div>
                {/if}
              </div>
              <div class="book-actions">
                <div class="action-row" style="flex-wrap: wrap;">
                  <button
                    class="btn btn-primary"
                    onclick={() => {
                      openReaderRpk = null;
                      openReaderBook = book;
                    }}
                  >
                    {t('library.open_reader')}
                  </button>
                  {#if book.format.toLowerCase() === 'rbk' || book.format.toLowerCase() === 'rbook'}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={exportingBookSha === book.file_sha256}
                      onclick={() => void handleExportBook(book, 'epub')}
                    >
                      {t('modal.reader.export_epub')}
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost"
                      disabled={exportingBookSha === book.file_sha256}
                      onclick={() => void handleExportBook(book, 'html')}
                    >
                      {t('modal.reader.export_html')}
                    </button>
                  {/if}
                  <button
                    type="button"
                    class="btn btn-secondary"
                    onclick={() => void handleOpenExternalBook(book)}
                  >
                    {t('library.open_system')}
                  </button>
                  {#if book.v2_infohash && enabledNostrNip35Count > 0}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={publishingBookSha === book.file_sha256}
                      onclick={() => void handlePublishBookToNostr(book)}
                    >
                      {publishingBookSha === book.file_sha256 ? t('library.sharing') : t('library.share_nip35')}
                    </button>
                  {/if}
                  <button class="btn btn-secondary" onclick={() => void handleTogglePin(book)}>
                    {book.pinned_by_user ? t('library.unpin') : t('library.pin')}
                  </button>
                  <button class="btn btn-danger" onclick={() => void handleDeleteBook(book)}>
                    {t('library.remove')}
                  </button>
                </div>
              </div>
            </article>
          {/each}
        </div>
      {/if}
    {:else if activeTab === 'curators'}
      <section class="panel">
        <h2>{t('sources.invite_title')}</h2>
        <p class="panel-sub">{t('sources.invite_sub')}</p>
        <form
          class="form-grid"
          onsubmit={(e) => {
            e.preventDefault();
            void openInvitePreview(inviteOrPackInput);
          }}
        >
          <div class="field" style="grid-column: 1 / -1;">
            <label for="invite-or-pack-input">{t('sources.invite_input_label')}</label>
            <input
              id="invite-or-pack-input"
              type="text"
              dir="ltr"
              placeholder="raivo://subscribe?alias=...&pk=... or https://example.org/starter-pack.json"
              bind:value={inviteOrPackInput}
            />
          </div>
          <div class="action-row" style="grid-column: 1 / -1; justify-content: space-between;">
            <div class="action-row">
              <button
                id="preview-invite-btn"
                type="submit"
                class="btn btn-primary"
                disabled={previewLoading || !inviteOrPackInput.trim()}
              >
                {previewLoading ? t('sources.checking') : t('sources.preview_subscribe')}
              </button>
              <label class="btn btn-secondary" style="cursor: pointer; display: inline-flex; align-items: center;">
                {t('sources.import_pack_btn')}
                <input
                  type="file"
                  accept=".json,application/json"
                  style="display: none;"
                  onchange={handlePackFileSelected}
                />
              </label>
            </div>
            {#if curators.length > 0}
              <div class="action-row">
                <button
                  id="sync-curators-btn"
                  type="button"
                  class="btn btn-secondary"
                  disabled={syncingCurators}
                  onclick={() => void handleSyncCurators()}
                >
                  {syncingCurators ? t('sources.syncing') : t('sources.sync_curators')}
                </button>
                <button type="button" class="btn btn-secondary" onclick={() => void handleExportPack()}>
                  {t('sources.export_pack_btn')}
                </button>
              </div>
            {/if}
          </div>
        </form>
      </section>

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin-bottom: 2px;">{t('publish.card_title')}</h2>
            <p class="panel-sub" style="margin-bottom: 0;">{t('publish.card_sub')}</p>
          </div>
          <button
            id="open-publish-studio-btn"
            type="button"
            class="btn btn-primary"
            onclick={() => openPublishStudio(false)}
          >
            {t('publish.open_studio_btn')}
          </button>
        </div>
        {#if publishedShards.length > 0}
          <div class="book-list" style="margin-top: 12px;">
            {#each publishedShards as prof (prof.slug)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 0.98rem;">{prof.name}</h3>
                  <div class="meta-line" style="margin-top: 4px;">
                    <span class="tag tag-sage">#{prof.last_sequence}</span>
                    <span class="tag">{t('publish.profile_works', { count: prof.last_doc_count })}</span>
                    <span class="mono" dir="ltr">{shortHash(prof.pkarr_uri)}</span>
                  </div>
                </div>
                <div class="book-actions">
                  <button
                    type="button"
                    class="btn btn-secondary btn-sm"
                    onclick={() => openPublishStudio(false)}
                  >
                    {t('publish.update_btn')}
                  </button>
                </div>
              </article>
            {/each}
          </div>
        {/if}
      </section>

      {#if starterInfo && !starterInfo.already_subscribed}
        <section class="panel">
          <h2>{t('sources.starter_title')}</h2>
          <p class="panel-sub">
            {starterInfo.invite.description}
          </p>
          <div class="meta-line" style="margin-bottom: 12px;">
            <span class="tag tag-sage">{governanceLabel(starterInfo.invite.governance)}</span>
            <span class="mono" dir="ltr">{starterInfo.invite.mirror_urls[0]}</span>
          </div>
          <div class="action-row">
            <button
              class="btn btn-primary"
              disabled={enablingStarter}
              onclick={() => void handleEnableStarterCatalog()}
            >
              {enablingStarter ? t('discover.connecting_starter') : t('sources.subscribe_starter_btn')}
            </button>
          </div>
        </section>
      {/if}

      {#if recommendedCurators.length > 0}
        <section class="panel">
          <h2>{t('sources.recommended_title')}</h2>
          <p class="panel-sub">{t('sources.recommended_sub')}</p>
          <div class="book-list">
            {#each recommendedCurators as rec (rec.canonical_id)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 1rem;">{rec.alias}</h3>
                  {#if rec.description}
                    <p class="book-author" style="margin-top: 2px;">{rec.description}</p>
                  {/if}
                  <div class="meta-line" style="margin-top: 6px;">
                    <span class="tag tag-sage">{t('sources.vouched_by', { names: rec.recommended_by.join(', ') })}</span>
                    <span class="tag">{governanceLabel(rec.governance)}</span>
                    <span class="tag">{t('sources.priority', { priority: rec.suggested_priority })}</span>
                  </div>
                </div>
                <div class="book-actions">
                  {#if rec.already_subscribed}
                    <span class="tag tag-sage">{t('sources.subscribed')}</span>
                  {:else}
                    <button
                      class="btn btn-primary"
                      onclick={() => void handleSubscribeRecommended(rec)}
                    >
                      {t('sources.one_click_subscribe')}
                    </button>
                  {/if}
                </div>
              </article>
            {/each}
          </div>
        </section>
      {/if}

      <div class="book-list">
        {#each curators as cur (cur.alias)}
          <article class="book-row">
            <div class="book-info">
              <h2 class="book-title">{cur.alias}</h2>
              <div class="meta-line" style="margin-top: 6px;">
                <span class="tag tag-sage">{governanceLabel(cur.governance)}</span>
                <span class="tag">{t('sources.priority', { priority: cur.trust_priority })}</span>
                <span class="mono">seq:{cur.last_seen_sequence}</span>
                {#if cur.local_shard_dir}
                  <span class="mono" dir="ltr">{cur.local_shard_dir}</span>
                {/if}
              </div>
            </div>
            <div class="book-actions">
              <div class="action-row" style="flex-wrap: wrap;">
                <button
                  class="btn btn-secondary"
                  onclick={() => void handleCopyInviteLink(cur.alias)}
                >
                  {copiedInviteAlias === cur.alias ? t('sources.copied_link') : t('sources.copy_invite')}
                </button>
                {#if enabledNostrDirectoryCount > 0}
                  <button
                    type="button"
                    class="btn btn-secondary"
                    disabled={publishingCuratorAlias === cur.alias}
                    onclick={() => void handlePublishCuratorToNostr(cur.alias)}
                  >
                    {publishingCuratorAlias === cur.alias ? t('sources.publishing') : t('sources.publish_nostr')}
                  </button>
                {/if}
                <button class="btn btn-danger" onclick={() => void handleRemoveCurator(cur.alias)}>
                  {t('sources.unsubscribe')}
                </button>
              </div>
            </div>
          </article>
        {/each}
      </div>

      <section class="panel" style="margin-top: 16px;">
        <h2>{t('sources.opds_title')}</h2>
        <p class="panel-sub">{t('sources.opds_sub')}</p>

        {#if opdsPresets.length > 0}
          <div class="preset-grid">
            {#each opdsPresets as preset (preset.id)}
              <div class="preset-card">
                <div>
                  <div class="meta-line" style="margin-bottom: 6px;">
                    <span class="tag">{preset.feed_format.toUpperCase()}</span>
                    {#if preset.requires_auth}
                      <span class="tag tag-amber">Basic Auth</span>
                    {:else}
                      <span class="tag tag-sage">Open Access</span>
                    {/if}
                  </div>
                  <h3>{preset.alias}</h3>
                  <p>{preset.description}</p>
                </div>
                <div class="action-row">
                  {#if preset.already_added}
                    <span class="tag tag-sage">{t('sources.opds_connected')}</span>
                  {:else}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={addingOpds}
                      onclick={() => void handleAddOpdsPreset(preset)}
                    >
                      {preset.requires_auth ? t('sources.opds_configure_auth') : t('sources.opds_connect')}
                    </button>
                  {/if}
                </div>
              </div>
            {/each}
          </div>
        {/if}

        {#if opdsCatalogs.length > 0}
          <div class="book-list" style="margin-bottom: 16px;">
            {#each opdsCatalogs as cat (cat.id)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 1rem;">{cat.alias}</h3>
                  <div class="meta-line" style="margin-top: 6px;">
                    <span class={`tag ${cat.enabled ? 'tag-sage' : ''}`}>
                      {cat.enabled ? t('sources.opds_active') : t('sources.opds_paused')}
                    </span>
                    <span class="tag">{cat.feed_format.toUpperCase()}</span>
                    {#if cat.search_template}
                      <span class="tag tag-sage">{t('sources.opds_live_search')}</span>
                    {:else}
                      <span class="tag">{t('sources.opds_static_feed')}</span>
                    {/if}
                    {#if cat.has_credentials}
                      <span class="tag tag-amber">Auth: {cat.username}</span>
                    {/if}
                    <span class="mono" dir="ltr">{cat.url}</span>
                  </div>
                  {#if cat.last_error}
                    <p style="margin: 6px 0 0; font-size: 0.8rem; color: var(--danger);">
                      {cat.last_error}
                    </p>
                  {/if}
                </div>
                <div class="book-actions">
                  <div class="action-row">
                    <button
                      type="button"
                      class="btn btn-secondary"
                      onclick={() => void handleToggleOpds(cat)}
                    >
                      {cat.enabled ? t('sources.opds_pause') : t('sources.opds_enable')}
                    </button>
                    <button
                      type="button"
                      class="btn btn-danger"
                      onclick={() => void handleRemoveOpds(cat)}
                    >
                      {t('library.remove')}
                    </button>
                  </div>
                </div>
              </article>
            {/each}
          </div>
        {/if}

        <form onsubmit={handleAddCustomOpds}>
          <div class="form-grid">
            <div class="field" style="grid-column: 1 / -1;">
              <label for="opds-url">{t('sources.opds_url_label')}</label>
              <input
                id="opds-url"
                type="url"
                dir="ltr"
                required
                placeholder="https://books.example.org/opds"
                bind:value={newOpdsUrl}
              />
            </div>
            <div class="field">
              <label for="opds-alias">{t('sources.opds_alias_label')}</label>
              <input id="opds-alias" type="text" placeholder="Calibre-Web" bind:value={newOpdsAlias} />
            </div>
            <div class="field">
              <label for="opds-user">{t('sources.opds_user_label')}</label>
              <input id="opds-user" type="text" bind:value={newOpdsUsername} />
            </div>
            <div class="field">
              <label for="opds-pass">{t('sources.opds_pass_label')}</label>
              <input id="opds-pass" type="password" bind:value={newOpdsPassword} />
            </div>
          </div>
          <button
            id="add-opds-btn"
            type="submit"
            class="btn btn-primary"
            disabled={addingOpds || !newOpdsUrl.trim()}
          >
            {addingOpds ? t('sources.opds_probing') : t('sources.opds_add_btn')}
          </button>
        </form>
      </section>

      <section class="panel" style="margin-top: 16px;">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('sources.nostr_title')}</h2>
          </div>
          <div class="meta-line">
            {#if nostrIdentity}
              <span class="mono" dir="ltr" title={nostrIdentity.pubkey_hex}>
                nostr:{nostrIdentity.short_pubkey}
              </span>
            {/if}
            {#if enabledNostrDirectoryCount > 0}
              <button
                id="refresh-nostr-dir-btn"
                type="button"
                class="btn btn-secondary"
                disabled={refreshingNostrDir}
                onclick={() => void handleRefreshNostrDirectory()}
              >
                {refreshingNostrDir ? t('sources.nostr_querying') : t('sources.nostr_browse_dir')}
              </button>
            {/if}
          </div>
        </div>
        <p class="panel-sub">{t('sources.nostr_sub')}</p>

        {#if nostrPresets.length > 0}
          <div class="preset-grid">
            {#each nostrPresets as preset (preset.id)}
              <div class="preset-card">
                <div>
                  <div class="meta-line" style="margin-bottom: 6px;">
                    <span class="tag">NIP-35 + DIR</span>
                    {#if preset.supports_nip50}
                      <span class="tag tag-accent">NIP-50</span>
                    {:else}
                      <span class="tag tag-sage">Relay</span>
                    {/if}
                  </div>
                  <h3>{preset.alias}</h3>
                  <p>{preset.description}</p>
                </div>
                <div class="action-row">
                  {#if preset.already_added}
                    <span class="tag tag-sage">{t('sources.opds_connected')}</span>
                  {:else}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={addingNostr}
                      onclick={() => void handleAddNostrPreset(preset)}
                    >
                      {t('sources.opds_connect')}
                    </button>
                  {/if}
                </div>
              </div>
            {/each}
          </div>
        {/if}

        {#if nostrRelays.length > 0}
          <div class="book-list" style="margin-bottom: 16px;">
            {#each nostrRelays as relay (relay.id)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 1rem;">{relay.alias}</h3>
                  <div class="meta-line" style="margin-top: 6px;">
                    <span class={`tag ${relay.enabled ? 'tag-sage' : ''}`}>
                      {relay.enabled ? t('sources.opds_active') : t('sources.opds_paused')}
                    </span>
                    {#if relay.supports_nip50}
                      <span class="tag tag-accent">NIP-50</span>
                    {/if}
                    <span class={`tag ${relay.nip35_enabled ? 'tag-sage' : ''}`}>
                      {relay.nip35_enabled ? 'NIP-35 ✓' : 'NIP-35 ✗'}
                    </span>
                    <span class={`tag ${relay.directory_enabled ? 'tag-sage' : ''}`}>
                      {relay.directory_enabled ? 'NIP-78 ✓' : 'NIP-78 ✗'}
                    </span>
                    <span class="mono" dir="ltr">{relay.url}</span>
                  </div>
                  {#if relay.last_error}
                    <p style="margin: 6px 0 0; font-size: 0.8rem; color: var(--danger);">
                      {relay.last_error}
                    </p>
                  {/if}
                </div>
                <div class="book-actions">
                  <div class="action-row" style="flex-wrap: wrap;">
                    <button
                      type="button"
                      class="btn btn-secondary"
                      onclick={() => void handleUpdateNostrRelay(relay, { enabled: !relay.enabled })}
                    >
                      {relay.enabled ? t('sources.opds_pause') : t('sources.opds_enable')}
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost"
                      onclick={() =>
                        void handleUpdateNostrRelay(relay, { nip35_enabled: !relay.nip35_enabled })}
                    >
                      {relay.nip35_enabled ? 'NIP-35 ✓' : 'NIP-35 ✗'}
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost"
                      onclick={() =>
                        void handleUpdateNostrRelay(relay, { books_only: !relay.books_only })}
                    >
                      {relay.books_only ? 'Books Only' : 'All NIP-35'}
                    </button>
                    <button
                      type="button"
                      class="btn btn-danger"
                      onclick={() => void handleRemoveNostrRelay(relay)}
                    >
                      {t('library.remove')}
                    </button>
                  </div>
                </div>
              </article>
            {/each}
          </div>
        {/if}

        {#if nostrDirectory}
          <div style="margin-bottom: 16px; padding-top: 12px; border-top: 1px solid var(--border-hairline);">
            <div class="meter-header" style="margin-bottom: 8px;">
              <strong>{t('sources.nostr_found_title', { count: nostrDirectory.curators.length })}</strong>
              <span style="font-size: 0.82rem; color: var(--ink-secondary);">
                {t('sources.nostr_relays_responded', {
                  ok: nostrDirectory.relays_succeeded,
                  total: nostrDirectory.relays_queried,
                })}
              </span>
            </div>
            {#if nostrDirectory.curators.length > 0}
              <div class="book-list">
                {#each nostrDirectory.curators as entry (entry.canonical_id)}
                  <article class="book-row">
                    <div class="book-info">
                      <h3 class="book-title" style="font-size: 1rem;">{entry.invite.alias}</h3>
                      {#if entry.invite.description}
                        <p class="book-author" style="margin-top: 2px;">{entry.invite.description}</p>
                      {/if}
                      <div class="meta-line" style="margin-top: 6px;">
                        <span class="tag tag-sage">Nostr ×{entry.announced_by_pubkeys.length}</span>
                        <span class="tag">{governanceLabel(entry.invite.governance)}</span>
                        {#if entry.invite.mirror_urls.length > 0}
                          <span class="mono" dir="ltr">{entry.invite.mirror_urls[0]}</span>
                        {/if}
                      </div>
                    </div>
                    <div class="book-actions">
                      {#if entry.already_subscribed}
                        <span class="tag tag-sage">{t('sources.subscribed')}</span>
                      {:else}
                        <button
                          type="button"
                          class="btn btn-primary"
                          onclick={() => handlePreviewNostrDirectoryCurator(entry)}
                        >
                          {t('sources.preview_subscribe')}
                        </button>
                      {/if}
                    </div>
                  </article>
                {/each}
              </div>
            {/if}
          </div>
        {/if}

        <form onsubmit={handleAddCustomNostr}>
          <div class="form-grid">
            <div class="field" style="grid-column: 1 / -1;">
              <label for="nostr-url">{t('sources.nostr_url_label')}</label>
              <input
                id="nostr-url"
                type="text"
                dir="ltr"
                required
                placeholder="wss://relay.ditto.pub"
                bind:value={newNostrUrl}
              />
            </div>
            <div class="field">
              <label for="nostr-alias">{t('sources.nostr_alias_label')}</label>
              <input id="nostr-alias" type="text" bind:value={newNostrAlias} />
            </div>
            <div class="field" style="justify-content: center; gap: 8px;">
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrNip35} />
                NIP-35 (kind: 2003)
              </label>
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrDirectory} />
                NIP-78 (kind: 30078)
              </label>
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrBooksOnly} />
                Books Filter
              </label>
            </div>
          </div>
          <button
            id="add-nostr-btn"
            type="submit"
            class="btn btn-primary"
            disabled={addingNostr || !newNostrUrl.trim()}
          >
            {addingNostr ? t('sources.nostr_probing') : t('sources.nostr_add_btn')}
          </button>
        </form>
      </section>

      <section class="panel" style="margin-top: 16px;">
        <h2>{t('sources.swarm_title')}</h2>
        <p class="panel-sub">{t('sources.swarm_sub')}</p>

        <div class="form-grid">
          <div class="field" style="grid-column: 1 / -1;">
            <label for="swarm-feed-input">{t('sources.swarm_input_label')}</label>
            <textarea
              id="swarm-feed-input"
              rows="3"
              dir="ltr"
              style="width: 100%; resize: vertical; font-family: var(--font-mono); font-size: 0.82rem; padding: 10px 12px; border: 1px solid var(--border); border-radius: var(--radius-sm); background: var(--bg-canvas); color: var(--ink);"
              placeholder="https://example.org/torrents.json  OR  magnet:?xt=urn:btih:..."
              bind:value={swarmInput}
            ></textarea>
          </div>
          <div class="field">
            <label for="swarm-alias">{t('sources.swarm_alias_label')}</label>
            <input id="swarm-alias" type="text" placeholder="ATor" bind:value={swarmAlias} />
          </div>
          <div class="field">
            <label for="swarm-match">{t('sources.swarm_match_label')}</label>
            <input id="swarm-match" type="text" bind:value={swarmMatchQuery} />
          </div>
          <div class="field">
            <label for="swarm-min-seeders">{t('sources.swarm_min_seeders')}</label>
            <input id="swarm-min-seeders" type="number" min="0" placeholder="1" bind:value={swarmMinSeeders} />
          </div>
          <div class="field">
            <label for="swarm-max-seeders">{t('sources.swarm_max_seeders')}</label>
            <input id="swarm-max-seeders" type="number" min="0" placeholder="3" bind:value={swarmMaxSeeders} />
          </div>
          <div class="field">
            <label for="swarm-limit">{t('sources.swarm_limit')}</label>
            <input id="swarm-limit" type="number" min="1" placeholder="2500" bind:value={swarmLimit} />
          </div>
          <div class="field" style="justify-content: flex-end;">
            <label class="facet-toggle">
              <input type="checkbox" bind:checked={swarmRarestFirst} />
              {t('sources.swarm_rarest_first')}
            </label>
          </div>
        </div>

        <div class="action-row" style="flex-wrap: wrap; justify-content: space-between; margin-top: 8px;">
          <div class="action-row" style="flex-wrap: wrap;">
            <button
              id="preview-swarm-btn"
              type="button"
              class="btn btn-secondary"
              disabled={swarmBusy || !swarmInput.trim()}
              onclick={() => void handlePreviewSwarmTracker()}
            >
              {swarmBusy ? t('sources.swarm_working') : t('sources.swarm_preview_btn')}
            </button>
            <label class="btn btn-secondary" style="cursor: pointer; display: inline-flex; align-items: center;">
              {t('sources.swarm_load_file')}
              <input
                type="file"
                accept=".json,.jsonl,.ndjson,.csv,.tsv,.txt,application/json,text/csv,text/plain"
                style="display: none;"
                onchange={handleSwarmFileSelected}
              />
            </label>
          </div>
          <div class="action-row" style="flex-wrap: wrap;">
            <button
              id="import-swarm-btn"
              type="button"
              class="btn btn-primary"
              disabled={swarmBusy || !swarmInput.trim()}
              onclick={() => void handleImportSwarmTracker()}
            >
              {t('sources.swarm_import_btn')}
            </button>
            <button
              id="export-swarm-pin-btn"
              type="button"
              class="btn btn-secondary"
              disabled={swarmBusy || !swarmInput.trim()}
              onclick={() => void handleExportSwarmPinCatalog()}
            >
              {t('sources.swarm_export_btn')}
            </button>
          </div>
        </div>

        {#if swarmPreview}
          <div style="margin-top: 14px; padding-top: 12px; border-top: 1px solid var(--border-hairline);">
            <div class="meta-line" style="margin-bottom: 10px;">
              <span class="tag">{swarmPreview.total_parsed} parsed</span>
              <span class="tag tag-accent">{swarmPreview.matched_count} matched</span>
              {#if swarmPreview.endangered_count > 0}
                <span class="tag tag-amber">{swarmPreview.endangered_count} (≤3)</span>
              {/if}
              {#if swarmPreview.total_bytes > 0}
                <span class="tag">{formatBytes(swarmPreview.total_bytes)}</span>
              {/if}
            </div>
            {#if swarmPreview.sample_entries.length > 0}
              <div style="max-height: 240px; overflow-y: auto; border: 1px solid var(--border-hairline); border-radius: var(--radius-sm);">
                {#each swarmPreview.sample_entries.slice(0, 15) as entry, idx (`${entry.infohash_v2 ?? entry.infohash_v1 ?? idx}`)}
                  <div style="display: flex; justify-content: space-between; align-items: center; gap: 12px; padding: 8px 12px; border-bottom: 1px solid var(--border-hairline); font-size: 0.84rem;">
                    <div style="min-width: 0;">
                      <div style="font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;">
                        {entry.name}
                      </div>
                      <div class="meta-line" style="margin-top: 2px;">
                        {#if entry.group}
                          <span class="tag">{entry.group}</span>
                        {/if}
                        {#if entry.size_bytes > 0}
                          <span>{formatBytes(entry.size_bytes)}</span>
                        {/if}
                        <span class="mono" dir="ltr">{shortHash(entry.infohash_v2 ?? entry.infohash_v1 ?? '')}</span>
                      </div>
                    </div>
                    <div style="flex-shrink: 0;">
                      {#if entry.seeders != null}
                        <span class={`tag ${entry.seeders <= 3 ? 'tag-amber' : 'tag-sage'}`}>
                          {entry.seeders}
                        </span>
                      {:else}
                        <span class="tag">magnet</span>
                      {/if}
                    </div>
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        {/if}
      </section>

      <section class="panel" style="margin-top: 16px;">
        <details>
          <summary style="cursor: pointer; font-weight: 600;">
            {t('sources.advanced_summary')}
          </summary>
          <form onsubmit={handleAddCurator} style="margin-top: 12px;">
            <div class="form-grid">
              <div class="field">
                <label for="cur-alias">{t('sources.swarm_alias_label')}</label>
                <input id="cur-alias" required placeholder="Community Classics" bind:value={newCuratorAlias} />
              </div>
              <div class="field">
                <label for="cur-key">Ed25519 (pk:/ed25519:) / M-of-N JSON</label>
                <input id="cur-key" dir="ltr" required placeholder="pk:... or ed25519:..." bind:value={newCuratorKey} />
              </div>
              <div class="field">
                <label for="cur-prio">{t('sources.priority', { priority: newCuratorPriority })}</label>
                <input id="cur-prio" type="number" min="1" max="1000" bind:value={newCuratorPriority} />
              </div>
              <div class="field">
                <label for="cur-shard">Local Search Shard Dir</label>
                <input id="cur-shard" dir="ltr" placeholder="/data/search_base_shard" bind:value={newCuratorShardDir} />
              </div>
              <div class="field">
                <label for="cur-relay">Nostr Relay</label>
                <input id="cur-relay" dir="ltr" placeholder="wss://relay.example.invalid" bind:value={newCuratorRelay} />
              </div>
            </div>
            <button type="submit" class="btn btn-primary">{t('sources.verify_subscribe')}</button>
          </form>
        </details>
      </section>
    {:else if activeTab === 'settings'}
      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('settings.language_title')}</h2>
          </div>
          <div class="meta-line">
            <span class="tag tag-accent">{getLocaleMeta(activeLocale).nativeName}</span>
            <span class={`tag ${activeLocaleDir === 'rtl' ? 'tag-amber' : 'tag-sage'}`}>
              {activeLocaleDir === 'rtl' ? t('settings.language_rtl_badge') : t('settings.language_ltr_badge')}
            </span>
          </div>
        </div>
        <p class="panel-sub">{t('settings.language_sub')}</p>
        <div class="form-grid" style="margin-bottom: 0;">
          <div class="field">
            <label for="settings-locale-select">{t('settings.language_label')}</label>
            <select
              id="settings-locale-select"
              value={uiLocalePref}
              onchange={(e) => void handleChangeUiLocale((e.currentTarget as HTMLSelectElement).value)}
            >
              <option value="auto">
                {t('settings.language_auto', { detected: getLocaleMeta(systemDetectedLocale).nativeName })}
              </option>
              {#each SUPPORTED_UI_LOCALES as loc (loc.code)}
                <option value={loc.code}>
                  {loc.nativeName} — {loc.englishName}{loc.dir === 'rtl' ? ' (RTL)' : ''}
                </option>
              {/each}
            </select>
          </div>
        </div>
      </section>

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('settings.storage_title')}</h2>
          </div>
          <div class="meta-line">
            {#if status?.settings.books_storage_dir}
              <span class="tag tag-accent">{t('settings.storage_custom')}</span>
            {:else}
              <span class="tag tag-sage">{t('settings.storage_default')}</span>
            {/if}
            <button
              id="open-books-folder-btn"
              type="button"
              class="btn btn-secondary"
              onclick={() => void handleOpenBooksFolder()}
            >
              {t('settings.open_folder')}
            </button>
          </div>
        </div>
        <p class="panel-sub">{t('settings.storage_sub')}</p>

        {#if status}
          <div class="url-box" title={status.effective_books_dir}>
            <code dir="ltr">{status.effective_books_dir}</code>
          </div>
        {/if}

        <form onsubmit={handleSaveBooksStorageDir}>
          <div class="field" style="margin-bottom: 12px;">
            <label for="set-books-dir">{t('settings.storage_path_label')}</label>
            <div class="path-input-row">
              <input
                id="set-books-dir"
                type="text"
                dir="ltr"
                placeholder={status?.effective_books_dir ?? '/path/to/Books'}
                bind:value={booksStorageDirDraft}
              />
              <button
                id="browse-books-dir-btn"
                type="button"
                class="btn btn-secondary"
                disabled={savingStorage}
                onclick={() => void handlePickBooksFolder()}
              >
                {t('settings.browse')}
              </button>
              <button
                id="reset-books-dir-btn"
                type="button"
                class="btn btn-ghost"
                disabled={savingStorage || (!status?.settings.books_storage_dir && !booksStorageDirDraft.trim())}
                onclick={() => void handleResetBooksStorageDir()}
              >
                {t('settings.reset_default')}
              </button>
            </div>
          </div>

          <label class="facet-toggle" style="cursor: pointer; margin-bottom: 14px; display: inline-flex;">
            <input id="set-migrate-books" type="checkbox" bind:checked={migrateExistingBooks} />
            {t('settings.migrate_books', { count: localBooks.length })}
          </label>

          <div class="action-row">
            <button
              id="save-books-dir-btn"
              type="submit"
              class="btn btn-primary"
              disabled={savingStorage}
            >
              {savingStorage ? t('settings.applying_storage') : t('settings.apply_storage')}
            </button>
          </div>
        </form>
      </section>

      <section class="panel">
        <h2>{t('settings.seeding_title')}</h2>
        <p class="panel-sub">{t('settings.seeding_sub')}</p>

        <form onsubmit={handleSaveSettings}>
          <div class="form-grid">
            <div class="field">
              <label for="set-budget">{t('settings.cache_budget', { gb: cacheBudgetGb })}</label>
              <input id="set-budget" type="range" min="1" max="200" bind:value={cacheBudgetGb} />
            </div>
            <div class="field">
              <label for="set-upload">
                {t('settings.upload_limit', {
                  limit: uploadLimitKbps === 0 ? t('library.unlimited') : `${uploadLimitKbps} KiB/s`,
                })}
              </label>
              <input id="set-upload" type="number" min="0" max="50000" step="32" bind:value={uploadLimitKbps} />
            </div>
            <div class="field" style="justify-content: center;">
              <label class="facet-toggle" style="cursor: pointer;">
                <input id="set-seed-toggle" type="checkbox" bind:checked={backgroundSeeding} />
                {t('settings.auto_seed_toggle')}
              </label>
              <label class="facet-toggle" style="cursor: pointer; margin-top: 8px;">
                <input
                  id="set-canon-promote-toggle"
                  type="checkbox"
                  bind:checked={canonicalizeOnPromote}
                />
                {t('settings.canonicalize_on_promote_toggle')}
              </label>
            </div>
          </div>

          <div class="form-grid">
            <div class="field">
              <label for="set-transport">{t('settings.transport_label')}</label>
              <select id="set-transport" bind:value={privacyMode}>
                <option value="clearnet">{t('settings.transport_clearnet')}</option>
                <option value="i2p_sam">{t('settings.transport_i2p')}</option>
                <option value="socks5">{t('settings.transport_socks5')}</option>
                <option value="wire_guard_interface">{t('settings.transport_wg')}</option>
              </select>
            </div>

            {#if privacyMode === 'i2p_sam'}
              <div class="field">
                <label for="set-i2p-host">I2P SAM Host</label>
                <input id="set-i2p-host" dir="ltr" bind:value={i2pSamHost} />
              </div>
              <div class="field">
                <label for="set-i2p-port">I2P SAM Port</label>
                <input id="set-i2p-port" type="number" bind:value={i2pSamPort} />
              </div>
            {:else if privacyMode === 'socks5'}
              <div class="field">
                <label for="set-socks-host">SOCKS5 Host</label>
                <input id="set-socks-host" dir="ltr" bind:value={socksHost} />
              </div>
              <div class="field">
                <label for="set-socks-port">SOCKS5 Port</label>
                <input id="set-socks-port" type="number" bind:value={socksPort} />
              </div>
            {:else if privacyMode === 'wire_guard_interface'}
              <div class="field">
                <label for="set-wg-iface">WireGuard Interface</label>
                <input id="set-wg-iface" dir="ltr" bind:value={wgInterface} />
              </div>
            {/if}

            <div class="field">
              <label for="set-sqlite">{t('settings.offline_sqlite_label')}</label>
              <input
                id="set-sqlite"
                dir="ltr"
                placeholder="/data/core_catalog.sqlite"
                bind:value={offlineSqlitePath}
              />
            </div>
          </div>

          <button id="save-settings-btn" type="submit" class="btn btn-primary">
            {t('settings.apply_policy')}
          </button>
        </form>
      </section>

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('version.panel_title')}</h2>
          </div>
          <div class="meta-line">
            <span class="mono">v{status?.app_version ?? '0.11.0'}</span>
            {#if updateInfo?.update_available}
              <span class="tag tag-accent">{t('version.update_available', { tag: updateInfo.latest_tag })}</span>
            {:else if updateInfo}
              <span class="tag tag-sage">{t('version.up_to_date')}</span>
            {/if}
          </div>
        </div>
        <p class="panel-sub">
          {t('version.panel_sub')}
          {#if status?.settings.privacy_transport.mode === 'i2p_sam'}
            {' '}{t('version.i2p_paused')}
          {/if}
        </p>

        {#if updateError}
          <p style="margin: 0 0 12px; font-size: 0.85rem; color: var(--danger);">{updateError}</p>
        {/if}

        <div class="action-row" style="flex-wrap: wrap;">
          <button
            id="settings-check-updates-btn"
            type="button"
            class="btn btn-secondary"
            disabled={checkingUpdates || installingUpdate}
            onclick={() => void handleCheckUpdates(false)}
          >
            {checkingUpdates ? t('version.checking_github') : t('version.check_btn')}
          </button>
          {#if updateInfo?.update_available}
            <button
              id="settings-install-update-btn"
              type="button"
              class="btn btn-primary"
              disabled={installingUpdate}
              onclick={() => void handleInstallUpdate()}
            >
              {#if installingUpdate}
                {t('version.downloading')}
              {:else if updateInfo.direct_install_supported}
                {t('version.install_direct', { tag: updateInfo.latest_tag })}
              {:else}
                {t('version.open_release', { tag: updateInfo.latest_tag })}
              {/if}
            </button>
          {/if}
          <button
            type="button"
            class="btn btn-ghost"
            onclick={() => void handleOpenReleases()}
          >
            {t('version.view_releases_btn')}
          </button>
        </div>
      </section>
    {/if}
  </main>

  <footer class="footer-bar">
    <div class="footer-inner">
      <span>
        {t('app.name')} v{status?.app_version ?? '0.11.0'} · {isTauriRuntime() ? 'Native Tauri v2' : 'Browser Preview'} · libtorrent-rasterbar {status?.libtorrent_version ?? '2.0'}
      </span>
      <span>
        {t('footer.zero_servers', { port: status?.listen_port ?? '—' })}
      </span>
    </div>
  </footer>
</div>

{#if openReaderBook}
  <ReaderModal
    book={openReaderBook}
    rpkSource={openReaderRpk}
    locale={activeLocale}
    onclose={() => {
      openReaderBook = null;
      openReaderRpk = null;
      void refreshReadingMetadata();
    }}
    onopenwifi={() => (showWifiModal = true)}
  />
{/if}

{#if selectedDetailHit}
  <WorkDetailDrawer
    hit={selectedDetailHit}
    cached={selectedDetailCached}
    busy={selectedDetailBusy}
    locale={activeLocale}
    onclose={() => (selectedDetailHit = null)}
    ondownload={(doc, sources) => void handleDownload(doc, sources)}
    ondownloadmirror={(doc, mirror, all) => void handleDownloadPreferredMirror(doc, mirror, all)}
    onread={(book) => {
      selectedDetailHit = null;
      openReaderRpk = null;
      openReaderBook = book;
    }}
    onopenexternal={(book) => void handleOpenExternalBook(book)}
    onopenwifi={() => {
      selectedDetailHit = null;
      showWifiModal = true;
    }}
    ontogglepin={(book) => void handleTogglePin(book)}
    onexport={(book, fmt) => void handleExportBook(book, fmt)}
  />
{/if}

{#if showRpkModal}
  <RpkBrowserModal
    initialPath={rpkInitialPath}
    refreshNonce={rpkRefreshNonce}
    locale={activeLocale}
    onclose={() => (showRpkModal = false)}
    onopenbook={(rpkPath, entry) => handleOpenBookFromRpk(rpkPath, entry)}
    onimported={() => void refreshAll()}
  />
{/if}

{#if showWifiModal}
  <WifiSyncModal
    status={wifiSync}
    defaultPort={status?.settings.wifi_sync_port ?? 0}
    defaultRequirePin={status?.settings.wifi_sync_require_pin ?? true}
    locale={activeLocale}
    onstatuschange={(next) => {
      wifiSync = next;
      if (status) status = { ...status, wifi_sync: next };
    }}
    onclose={() => (showWifiModal = false)}
  />
{/if}

{#if importPreview}
  <CuratorImportModal
    preview={importPreview}
    busy={importModalBusy}
    error={importModalError}
    locale={activeLocale}
    onconfirminvite={(invite) => void handleConfirmInvite(invite)}
    onconfirmpack={(pack) => void handleConfirmPack(pack)}
    onclose={() => {
      importPreview = null;
      importModalError = null;
    }}
  />
{/if}

{#if showPublishModal}
  <PublishShardModal
    profiles={publishedShards}
    localBookCount={localBooks.length}
    initialIncludeLibrary={publishInitialLibrary}
    locale={activeLocale}
    onpublished={(res) => void handleShardPublished(res)}
    onclose={() => {
      showPublishModal = false;
    }}
  />
{/if}

{#if dragDropActive}
  <div class="drop-overlay" role="status" aria-live="polite">
    <div class="drop-overlay-card">
      <div class="drop-overlay-icon" aria-hidden="true">↓</div>
      <h2>{t('drop.overlay_title')}</h2>
      <p>{t('drop.overlay_sub')}</p>
      {#if dragPreviewFiles.length > 0}
        <div class="drop-overlay-files">
          {#each dragPreviewFiles.slice(0, 6) as item (item.path)}
            <span class={`drop-file-pill ${item.kind === 'unsupported' ? 'is-unsupported' : ''}`}>
              <span class="tag tag-format">{item.badgeLabel}</span>
              <span class="drop-file-name">{item.filename}</span>
            </span>
          {/each}
          {#if dragPreviewFiles.length > 6}
            <span class="drop-file-pill">
              {t('drop.overlay_files_count', { count: dragPreviewFiles.length })}
            </span>
          {/if}
        </div>
      {/if}
      <div class="drop-format-chips">
        {#each SUPPORTED_DROP_BADGES as badge (badge)}
          <span class="tag tag-format">{badge}</span>
        {/each}
      </div>
    </div>
  </div>
{/if}
