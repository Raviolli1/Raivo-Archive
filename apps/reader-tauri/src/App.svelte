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
    exportCuratorInvite,
    exportCuratorPack,
    exportSwarmTrackerPinCatalog,
    getAppStatus,
    getNostrIdentity,
    getStarterCatalogInfo,
    importLocalBook,
    importSwarmTrackerCatalog,
    installLatestUpdate,
    isTauriRuntime,
    listCurators,
    listLocalLibrary,
    listNostrRelayPresets,
    listNostrRelays,
    listOpdsCatalogs,
    listOpdsPresets,
    listRecommendedCurators,
    listenDeepLinks,
    openBooksFolder,
    openReleasePage,
    pickBooksStorageFolder,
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
    startDownload,
    subscribeRecommendedCurator,
    syncCurators,
    takePendingDeepLinks,
    toggleOpdsCatalog,
    togglePinBook,
    updateNostrRelay,
    updateSettings,
  } from './lib/backend';
  import { formatBytes, governanceLabel, shortHash, sourceTierLabel } from './lib/format';
  import CuratorImportModal from './lib/components/CuratorImportModal.svelte';
  import ReaderModal from './lib/components/ReaderModal.svelte';
  import WifiSyncModal from './lib/components/WifiSyncModal.svelte';
  import type {
    AppStatusSnapshot,
    CachedBookEntry,
    CatalogDocument,
    CuratorImportPreview,
    CuratorInvite,
    CuratorPack,
    CuratorSubscription,
    DiscoveredCurator,
    FederatedSearchResponse,
    NostrDirectoryCurator,
    NostrDirectoryRefreshReport,
    NostrIdentityView,
    NostrRelayPreset,
    NostrRelaySubscription,
    OpdsCatalogPreset,
    OpdsCatalogView,
    PrivacyTransport,
    ReaderSettings,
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
  let curators = $state<CuratorSubscription[]>([]);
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
  let downloadingSha = $state<Record<string, boolean>>({});
  let openReaderBook = $state<CachedBookEntry | null>(null);
  let showWifiModal = $state<boolean>(false);
  let searchInputEl = $state<HTMLInputElement | null>(null);
  let searchDebounceTimer: ReturnType<typeof setTimeout> | null = null;
  let autoUpdateTimer: ReturnType<typeof setTimeout> | null = null;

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

  // Faceted search filters
  let queryText = $state<string>('');
  let filterFormat = $state<string>('');
  let filterLanguage = $state<string>('');
  let filterYearMin = $state<string>('');
  let filterYearMax = $state<string>('');
  let filterStemOnly = $state<boolean>(false);
  let filterCurator = $state<string>('');

  // Manual Curator form (Advanced)
  let newCuratorAlias = $state<string>('');
  let newCuratorKey = $state<string>('');
  let newCuratorPriority = $state<number>(70);
  let newCuratorShardDir = $state<string>('');
  let newCuratorRelay = $state<string>('');

  // Local import form
  let importPath = $state<string>('');
  let importTitle = $state<string>('');

  // Settings & storage location draft
  let booksStorageDirDraft = $state<string>('');
  let migrateExistingBooks = $state<boolean>(true);
  let savingStorage = $state<boolean>(false);
  let cacheBudgetGb = $state<number>(10);
  let uploadLimitKbps = $state<number>(256);
  let backgroundSeeding = $state<boolean>(true);
  let privacyMode = $state<'clearnet' | 'i2p_sam' | 'socks5' | 'wire_guard_interface'>('clearnet');
  let i2pSamHost = $state<string>('127.0.0.1');
  let i2pSamPort = $state<number>(7656);
  let socksHost = $state<string>('127.0.0.1');
  let socksPort = $state<number>(9050);
  let wgInterface = $state<string>('wg0');
  let offlineSqlitePath = $state<string>('');

  const versionTooltip = $derived.by(() => {
    const cur = status?.app_version ?? '0.7.0';
    if (checkingUpdates) return `Raivo Archive v${cur} — Checking GitHub Releases…`;
    if (updateInfo?.update_available) {
      return `Raivo Archive v${cur} — Update available: ${updateInfo.latest_tag} (click to update)`;
    }
    if (updateInfo) {
      return `Raivo Archive v${cur} — Up to date (latest ${updateInfo.latest_tag}). Click to check again.`;
    }
    return `Raivo Archive v${cur} — Click for version info & GitHub updates`;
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
    booksStorageDirDraft = s.books_storage_dir ?? '';
    cacheBudgetGb = Math.max(1, Math.round(s.rolling_cache_budget_bytes / (1024 * 1024 * 1024)));
    uploadLimitKbps = s.upload_rate_limit_kbps;
    backgroundSeeding = s.background_seeding_enabled;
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

  async function refreshAll() {
    try {
      const [st, books, curs, recs, opdsList, presets, nRelays, nPresets, nId, starter] =
        await Promise.all([
          getAppStatus(),
          listLocalLibrary(),
          listCurators(),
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
      curators = curs;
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

  function scheduleSearch() {
    if (searchDebounceTimer) clearTimeout(searchDebounceTimer);
    searchDebounceTimer = setTimeout(() => {
      void runSearch();
    }, 180);
  }

  async function runSearch() {
    searching = true;
    try {
      const parsedMin = filterYearMin.trim() ? Number.parseInt(filterYearMin, 10) : null;
      const parsedMax = filterYearMax.trim() ? Number.parseInt(filterYearMax, 10) : null;
      searchResult = await searchCatalog({
        text: queryText,
        format: filterFormat || null,
        language: filterLanguage || null,
        isbn13: null,
        doi: null,
        is_stem: filterStemOnly ? true : null,
        year_min: Number.isFinite(parsedMin) ? parsedMin : null,
        year_max: Number.isFinite(parsedMax) ? parsedMax : null,
        curator_alias: filterCurator || null,
        limit: 40,
        offset: 0,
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

  async function handleImportBook(ev: SubmitEvent) {
    ev.preventDefault();
    if (!importPath.trim()) return;
    notice = null;
    try {
      const added = await importLocalBook({
        path: importPath.trim(),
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
        privacy_transport: transport,
        offline_sqlite_path: offlineSqlitePath.trim() || null,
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

  function handleGlobalKey(ev: KeyboardEvent) {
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
    await refreshAll();
    await runSearch();

    unlistenDeepLinks = await listenDeepLinks((uri) => {
      void openInvitePreview(uri);
    });
    const pending = await takePendingDeepLinks();
    if (pending.length > 0) {
      await openInvitePreview(pending[0]);
    }

    if (isTauriRuntime() && status?.settings.privacy_transport.mode !== 'i2p_sam') {
      autoUpdateTimer = setTimeout(() => {
        void handleCheckUpdates(true);
      }, 2000);
    }
  });

  onDestroy(() => {
    window.removeEventListener('keydown', handleGlobalKey);
    window.removeEventListener('click', handleWindowClick);
    unlistenDeepLinks?.();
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
              Checking…
            {:else if updateInfo?.update_available}
              Update {updateInfo.latest_tag}
            {:else}
              v{status?.app_version ?? '0.7.0'}
            {/if}
          </button>

          {#if showUpdatePopover}
            <div class="version-popover" role="dialog" aria-label="Raivo Archive Version and Updates">
              <div class="version-popover-head">
                <strong>Raivo Archive v{status?.app_version ?? '0.7.0'}</strong>
                {#if updateInfo?.update_available}
                  <span class="tag tag-accent">{updateInfo.latest_tag} ready</span>
                {:else if updateInfo}
                  <span class="tag tag-sage">Up to date</span>
                {/if}
              </div>

              {#if updateError}
                <p style="margin: 6px 0 10px; font-size: 0.82rem; color: var(--danger);">
                  {updateError}
                </p>
              {:else if updateInfo?.update_available}
                <p style="margin: 4px 0 6px; font-size: 0.82rem; color: var(--ink-secondary);">
                  GitHub Release <strong>{updateInfo.latest_tag}</strong> is available{#if updateInfo.installer_size_bytes} ({formatBytes(updateInfo.installer_size_bytes)}){/if}.
                  {#if updateInfo.direct_install_supported}
                    Verified against <code>SHA256SUMS.txt</code> before launch.
                  {/if}
                </p>
                {#if updateInfo.release_notes}
                  <div class="version-popover-notes">{updateInfo.release_notes.slice(0, 600)}</div>
                {/if}
              {:else if updateInfo}
                <p style="margin: 4px 0 10px; font-size: 0.82rem; color: var(--ink-secondary);">
                  Running the latest GitHub Release ({updateInfo.latest_tag}).
                </p>
              {:else}
                <p style="margin: 4px 0 10px; font-size: 0.82rem; color: var(--ink-secondary);">
                  {checkingUpdates
                    ? 'Checking GitHub Releases for a newer version…'
                    : 'Check GitHub Releases for newer builds and SHA-256 verified installers.'}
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
                      Downloading &amp; Verifying…
                    {:else if updateInfo.direct_install_supported}
                      Download &amp; Install {updateInfo.latest_tag}
                    {:else}
                      Open {updateInfo.latest_tag} on GitHub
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
                  {checkingUpdates ? 'Checking…' : 'Check for Updates'}
                </button>
                <button
                  type="button"
                  class="btn btn-ghost"
                  onclick={() => void handleOpenReleases()}
                >
                  Releases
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
          void runSearch();
        }}
      >
        <input
          id="global-search-input"
          bind:this={searchInputEl}
          class="search-input"
          type="search"
          placeholder="Search titles, authors, ISBN, DOI across subscribed curators…"
          bind:value={queryText}
          oninput={() => {
            if (activeTab === 'discover') scheduleSearch();
          }}
        />
        <span class="search-shortcut">/</span>
      </form>

      <nav class="nav-tabs" aria-label="Primary Navigation">
        <button
          id="tab-discover"
          class={`nav-tab ${activeTab === 'discover' ? 'active' : ''}`}
          onclick={() => (activeTab = 'discover')}>Discover</button
        >
        <button
          id="tab-library"
          class={`nav-tab ${activeTab === 'library' ? 'active' : ''}`}
          onclick={() => (activeTab = 'library')}
        >
          Library ({localBooks.length})
        </button>
        <button
          id="tab-curators"
          class={`nav-tab ${activeTab === 'curators' ? 'active' : ''}`}
          onclick={() => (activeTab = 'curators')}
        >
          Sources ({totalSourceCount})
        </button>
        <button
          id="tab-settings"
          class={`nav-tab ${activeTab === 'settings' ? 'active' : ''}`}
          onclick={() => (activeTab = 'settings')}>Settings</button
        >
      </nav>

      <button
        id="open-wifi-sync-btn"
        class={`sync-trigger ${wifiSync?.running ? 'live' : ''}`}
        onclick={() => (showWifiModal = true)}
      >
        <span class={`dot ${wifiSync?.running ? 'live' : ''}`}></span>
        {wifiSync?.running ? `Wi-Fi Sync :${wifiSync.port}` : 'Send to eReader'}
      </button>
    </div>
  </header>

  <main class="main-content">
    {#if notice}
      <div class={`notice ${notice.kind === 'error' ? 'notice-error' : 'notice-info'}`}>
        <span>{notice.text}</span>
        <button class="btn btn-ghost" onclick={() => (notice = null)}>Dismiss</button>
      </div>
    {/if}

    {#if activeTab === 'discover'}
      <section class="facet-bar" aria-label="Search Facet Filters">
        <div class="facet-group">
          <label for="facet-format">Format</label>
          <select id="facet-format" bind:value={filterFormat} onchange={() => void runSearch()}>
            <option value="">All</option>
            <option value="epub">EPUB</option>
            <option value="pdf">PDF</option>
          </select>
        </div>

        <div class="facet-group">
          <label for="facet-lang">Language</label>
          <select id="facet-lang" bind:value={filterLanguage} onchange={() => void runSearch()}>
            <option value="">Any</option>
            <option value="en">English</option>
            <option value="de">German</option>
            <option value="fr">French</option>
            <option value="es">Spanish</option>
          </select>
        </div>

        <div class="facet-group">
          <label for="facet-year-min">Years</label>
          <input
            id="facet-year-min"
            type="number"
            placeholder="From"
            bind:value={filterYearMin}
            onchange={() => void runSearch()}
          />
          <span>–</span>
          <input
            id="facet-year-max"
            type="number"
            placeholder="To"
            bind:value={filterYearMax}
            onchange={() => void runSearch()}
          />
        </div>

        <label class="facet-toggle">
          <input
            id="facet-stem-toggle"
            type="checkbox"
            bind:checked={filterStemOnly}
            onchange={() => void runSearch()}
          />
          STEM / Vector PDF
        </label>

        {#if totalSourceCount > 1}
          <div class="facet-group">
            <label for="facet-curator">Source</label>
            <select id="facet-curator" bind:value={filterCurator} onchange={() => void runSearch()}>
              <option value="">All ({totalSourceCount})</option>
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

        <div class="facet-meta">
          {#if searching}
            Querying sources…
          {:else if searchResult}
            {searchResult.hits.length} result{searchResult.hits.length === 1 ? '' : 's'} ·
            {searchResult.curators_queried} source{searchResult.curators_queried === 1 ? '' : 's'} ·
            {formatBytes(searchResult.telemetry.remote_bytes_fetched)} fetched
          {/if}
        </div>
      </section>

      {#if totalSourceCount === 0 && !status?.settings.offline_sqlite_path}
        <div class="empty-state">
          <h2>Zero-Backend Local Search Ready</h2>
          <p>
            Connect the opt-in signed <strong>Public-Domain &amp; Open-Access Starter Catalog</strong>
            (Project Gutenberg EPUBs, Internet Archive BitTorrent swarms, OAPEN academic books, arXiv STEM PDFs,
            and Standard Ebooks — 1-click removable anytime), connect live <strong>OPDS 1.2 / 2.0</strong> libraries
            or <strong>Nostr NIP-35</strong> relays &amp; Community Directory, or load the offline 3-book demo.
          </p>
          <div class="action-row" style="justify-content: center; flex-wrap: wrap;">
            <button
              id="enable-starter-catalog-btn"
              class="btn btn-primary"
              disabled={enablingStarter}
              onclick={() => void handleEnableStarterCatalog()}
            >
              {enablingStarter ? 'Verifying & Syncing…' : 'Connect Public-Domain Starter Catalog'}
            </button>
            <button class="btn btn-secondary" onclick={() => (activeTab = 'curators')}>
              Connect OPDS, Nostr &amp; Curators
            </button>
            <button id="bootstrap-sample-btn" class="btn btn-secondary" onclick={handleBootstrapSample}>
              Load Offline 3-Book Demo
            </button>
          </div>
        </div>
      {:else if searchResult && searchResult.hits.length === 0}
        <div class="empty-state">
          <h2>No matching works</h2>
          <p>Try broadening your query or clearing one of the format, language, or year filters.</p>
          <button
            class="btn btn-secondary"
            onclick={() => {
              queryText = '';
              filterFormat = '';
              filterLanguage = '';
              filterYearMin = '';
              filterYearMax = '';
              filterStemOnly = false;
              filterCurator = '';
              void runSearch();
            }}>Clear Filters</button
          >
        </div>
      {:else if searchResult}
        <div class="book-list">
          {#each enrichedHits as { hit, cached, busy } (hit.doc.file_sha256 ?? hit.doc.work_cluster_id)}
            <article class="book-row">
              <div class="book-info">
                <h2 class="book-title">{hit.doc.title}</h2>
                <p class="book-author">{hit.doc.author ?? 'Unknown Author'}</p>
                <div class="meta-line">
                  <span class="tag tag-format">{hit.doc.format}</span>
                  {#if hit.doc.year}
                    <span>{hit.doc.year}</span>
                  {/if}
                  {#if hit.doc.language}
                    <span>{hit.doc.language.toUpperCase()}</span>
                  {/if}
                  {#if hit.doc.filesize > 0}
                    <span>{formatBytes(hit.doc.filesize)}</span>
                  {/if}
                  {#if hit.doc.is_stem}
                    <span class="tag tag-amber">STEM</span>
                  {/if}
                  {#if (hit.sources?.length ?? 0) > 1}
                    <span class="tag tag-accent">{hit.sources?.length} sources merged</span>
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
                        title={`Download from ${mirror.source_label}${mirror.trackers?.length ? ` (${mirror.trackers.length} tracker${mirror.trackers.length === 1 ? '' : 's'})` : ''} with automatic fallback to remaining sources`}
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
                      Read {cached.format.toUpperCase()}
                    </button>
                    <button class="btn btn-secondary" onclick={() => (showWifiModal = true)}>
                      eReader
                    </button>
                  </div>
                  <span class="tag tag-sage">
                    {cached.seeding_active ? 'Cached · Seeding Hot v2' : 'Saved Locally'}
                  </span>
                {:else}
                  <button
                    class="btn btn-primary"
                    disabled={busy}
                    onclick={() => void handleDownload(hit.doc, hit.sources ?? [])}
                  >
                    {busy ? 'Fetching…' : '1-Click Download'}
                  </button>
                  <span style="font-size: 0.78rem; color: var(--ink-muted);">
                    {transportHint(hit.doc, hit.sources)}
                  </span>
                {/if}
              </div>
            </article>
          {/each}
        </div>
      {/if}
    {:else if activeTab === 'library'}
      {#if status}
        <section class="panel">
          <div class="meter-header">
            <div>
              <strong>Rolling Hot-Tier Cache</strong>
              <span style="margin-left: 8px; color: var(--ink-secondary);">
                {formatBytes(status.cache.used_bytes)} of {formatBytes(status.cache.budget_bytes)}
              </span>
            </div>
            <div class="meta-line">
              <span class="tag tag-sage">{status.cache.active_seeds} active Hot v2 seed{status.cache.active_seeds === 1 ? '' : 's'}</span>
              <span>Uploaded {formatBytes(status.cache.total_uploaded_bytes)}</span>
              <span>Cap {status.settings.upload_rate_limit_kbps === 0 ? 'Unlimited' : `${status.settings.upload_rate_limit_kbps} KiB/s`}</span>
            </div>
          </div>
          <div class="meter-track">
            <div class="meter-fill" style={`width: ${cachePercent.toFixed(1)}%;`}></div>
          </div>
        </section>
      {/if}

      <section class="panel">
        <h2>Import Local EPUB / PDF</h2>
        <p class="panel-sub">
          Add a verified local book to your shelf, promote it to a BitTorrent v2 Hot swarm, and make it immediately available over KOReader Wi-Fi Sync.
        </p>
        <form class="form-grid" onsubmit={handleImportBook}>
          <div class="field">
            <label for="import-path">Local File Path (.epub or .pdf)</label>
            <input id="import-path" type="text" placeholder="/path/to/book.epub" bind:value={importPath} />
          </div>
          <div class="field">
            <label for="import-title">Optional Title Override</label>
            <input id="import-title" type="text" placeholder="Auto-detected for EPUB" bind:value={importTitle} />
          </div>
          <div class="field" style="justify-content: flex-end;">
            <button type="submit" class="btn btn-secondary">Import &amp; Seed</button>
          </div>
        </form>
      </section>

      {#if localBooks.length === 0}
        <div class="empty-state">
          <h2>Your shelf is empty</h2>
          <p>Download any work from Discover or load the public-domain sample library to begin reading offline.</p>
          <button class="btn btn-primary" onclick={handleBootstrapSample}>
            Load Public-Domain Sample Books
          </button>
        </div>
      {:else}
        <div class="book-list">
          {#each localBooks as book (book.file_sha256)}
            <article class="book-row">
              <div class="book-info">
                <h2 class="book-title">{book.title}</h2>
                <p class="book-author">{book.author ?? 'Unknown Author'}</p>
                <div class="meta-line">
                  <span class="tag tag-format">{book.format}</span>
                  <span>{formatBytes(book.size_bytes)}</span>
                  <span class="tag">{sourceTierLabel(book.source_tier)}</span>
                  {#if book.pinned_by_user}
                    <span class="tag tag-accent">Pinned Favorite</span>
                  {/if}
                  {#if book.seeding_active}
                    <span class="tag tag-sage">Seeding · ↑ {formatBytes(book.bytes_uploaded)}</span>
                  {/if}
                </div>
              </div>
              <div class="book-actions">
                <div class="action-row" style="flex-wrap: wrap;">
                  <button class="btn btn-primary" onclick={() => (openReaderBook = book)}>Open Reader</button>
                  {#if book.v2_infohash && enabledNostrNip35Count > 0}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={publishingBookSha === book.file_sha256}
                      title="Announce this Hot BitTorrent v2 book as a signed NIP-35 event on your enabled Nostr relays"
                      onclick={() => void handlePublishBookToNostr(book)}
                    >
                      {publishingBookSha === book.file_sha256 ? 'Sharing…' : 'Share NIP-35'}
                    </button>
                  {/if}
                  <button class="btn btn-secondary" onclick={() => void handleTogglePin(book)}>
                    {book.pinned_by_user ? 'Unpin' : 'Pin'}
                  </button>
                  <button class="btn btn-danger" onclick={() => void handleDeleteBook(book)}>Remove</button>
                </div>
              </div>
            </article>
          {/each}
        </div>
      {/if}
    {:else if activeTab === 'curators'}
      <section class="panel">
        <h2>Add Curator by Invite Link or Pack</h2>
        <p class="panel-sub">
          Paste any clickable <code>raivo://subscribe?...</code> invite link, a community Curator Pack URL (<code>https://.../pack.json</code>), or load a local <code>.json</code> Curator Pack—no raw keys required.
        </p>
        <form
          class="form-grid"
          onsubmit={(e) => {
            e.preventDefault();
            void openInvitePreview(inviteOrPackInput);
          }}
        >
          <div class="field" style="grid-column: 1 / -1;">
            <label for="invite-or-pack-input">Invite Link or Curator Pack URL / JSON</label>
            <input
              id="invite-or-pack-input"
              type="text"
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
                {previewLoading ? 'Checking…' : 'Preview & Subscribe'}
              </button>
              <label class="btn btn-secondary" style="cursor: pointer; display: inline-flex; align-items: center;">
                Import Pack (.json)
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
                  {syncingCurators ? 'Syncing…' : 'Sync Curators'}
                </button>
                <button type="button" class="btn btn-secondary" onclick={() => void handleExportPack()}>
                  Export My Pack (.json)
                </button>
              </div>
            {/if}
          </div>
        </form>
      </section>

      {#if starterInfo && !starterInfo.already_subscribed}
        <section class="panel">
          <h2>Public-Domain Starter Catalog (Opt-In)</h2>
          <p class="panel-sub">
            {starterInfo.invite.description}
          </p>
          <div class="meta-line" style="margin-bottom: 12px;">
            <span class="tag tag-sage">{governanceLabel(starterInfo.invite.governance)}</span>
            <span class="mono">{starterInfo.invite.mirror_urls[0]}</span>
          </div>
          <div class="action-row">
            <button
              class="btn btn-primary"
              disabled={enablingStarter}
              onclick={() => void handleEnableStarterCatalog()}
            >
              {enablingStarter ? 'Verifying & Syncing…' : '1-Click Subscribe to Starter Catalog'}
            </button>
          </div>
        </section>
      {/if}

      {#if recommendedCurators.length > 0}
        <section class="panel">
          <h2>Recommended by Your Curators</h2>
          <p class="panel-sub">
            Peer curators cryptographically vouched for inside your subscribed curators' signed manifests (Web of Trust).
          </p>
          <div class="book-list">
            {#each recommendedCurators as rec (rec.canonical_id)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 1rem;">{rec.alias}</h3>
                  {#if rec.description}
                    <p class="book-author" style="margin-top: 2px;">{rec.description}</p>
                  {/if}
                  <div class="meta-line" style="margin-top: 6px;">
                    <span class="tag tag-sage">✓ Vouched by {rec.recommended_by.join(', ')}</span>
                    <span class="tag">{governanceLabel(rec.governance)}</span>
                    <span class="tag">Priority {rec.suggested_priority}</span>
                  </div>
                </div>
                <div class="book-actions">
                  {#if rec.already_subscribed}
                    <span class="tag tag-sage">Subscribed</span>
                  {:else}
                    <button
                      class="btn btn-primary"
                      onclick={() => void handleSubscribeRecommended(rec)}
                    >
                      1-Click Subscribe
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
                <span class="tag">Priority {cur.trust_priority}</span>
                <span class="mono">seq:{cur.last_seen_sequence}</span>
                {#if cur.local_shard_dir}
                  <span class="mono">{cur.local_shard_dir}</span>
                {/if}
              </div>
            </div>
            <div class="book-actions">
              <div class="action-row" style="flex-wrap: wrap;">
                <button
                  class="btn btn-secondary"
                  onclick={() => void handleCopyInviteLink(cur.alias)}
                >
                  {copiedInviteAlias === cur.alias ? 'Copied Link' : 'Copy Invite Link'}
                </button>
                {#if enabledNostrDirectoryCount > 0}
                  <button
                    type="button"
                    class="btn btn-secondary"
                    disabled={publishingCuratorAlias === cur.alias}
                    title="Announce this curator invite to your enabled Nostr Community Directory relays (NIP-78 kind: 30078)"
                    onclick={() => void handlePublishCuratorToNostr(cur.alias)}
                  >
                    {publishingCuratorAlias === cur.alias ? 'Publishing…' : 'Publish to Nostr'}
                  </button>
                {/if}
                <button class="btn btn-danger" onclick={() => void handleRemoveCurator(cur.alias)}>
                  Unsubscribe
                </button>
              </div>
            </div>
          </article>
        {/each}
      </div>

      <section class="panel" style="margin-top: 16px;">
        <h2>External OPDS 1.2 / 2.0 Libraries</h2>
        <p class="panel-sub">
          Connect open digital libraries or any self-hosted <strong>Calibre-Web</strong>, <strong>Kavita</strong>,
          <strong>Komga</strong>, or Tor <code>.onion</code> OPDS catalog. Search results merge automatically with your
          Raivo Curators into unified multi-source book cards, and downloaded books promote into your Hot BitTorrent v2 swarm.
        </p>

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
                    <span class="tag tag-sage">✓ Connected</span>
                  {:else}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={addingOpds}
                      onclick={() => void handleAddOpdsPreset(preset)}
                    >
                      {preset.requires_auth ? 'Configure Auth…' : '1-Click Connect'}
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
                      {cat.enabled ? 'Active' : 'Paused'}
                    </span>
                    <span class="tag">{cat.feed_format.toUpperCase()}</span>
                    {#if cat.search_template}
                      <span class="tag tag-sage">Live Search</span>
                    {:else}
                      <span class="tag">Static Feed</span>
                    {/if}
                    {#if cat.has_credentials}
                      <span class="tag tag-amber">Auth: {cat.username}</span>
                    {/if}
                    <span class="mono">{cat.url}</span>
                  </div>
                  {#if cat.last_error}
                    <p style="margin: 6px 0 0; font-size: 0.8rem; color: var(--danger);">
                      Last query note: {cat.last_error}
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
                      {cat.enabled ? 'Pause' : 'Enable'}
                    </button>
                    <button
                      type="button"
                      class="btn btn-danger"
                      onclick={() => void handleRemoveOpds(cat)}
                    >
                      Remove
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
              <label for="opds-url">Custom OPDS 1.2 / 2.0 Feed URL (http://, https://, or .onion over SOCKS5)</label>
              <input
                id="opds-url"
                type="url"
                required
                placeholder="https://books.example.org/opds or https://manybooks.net/opds/index.php"
                bind:value={newOpdsUrl}
              />
            </div>
            <div class="field">
              <label for="opds-alias">Display Name (optional — auto-detected)</label>
              <input id="opds-alias" type="text" placeholder="e.g. Home Calibre-Web" bind:value={newOpdsAlias} />
            </div>
            <div class="field">
              <label for="opds-user">Username / Email (optional Basic Auth)</label>
              <input id="opds-user" type="text" placeholder="Optional" bind:value={newOpdsUsername} />
            </div>
            <div class="field">
              <label for="opds-pass">Password (optional — kept strictly local)</label>
              <input id="opds-pass" type="password" placeholder="Optional" bind:value={newOpdsPassword} />
            </div>
          </div>
          <button
            id="add-opds-btn"
            type="submit"
            class="btn btn-primary"
            disabled={addingOpds || !newOpdsUrl.trim()}
          >
            {addingOpds ? 'Probing OPDS Feed…' : 'Connect OPDS Library'}
          </button>
        </form>
      </section>

      <section class="panel" style="margin-top: 16px;">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">Nostr Community Directory &amp; NIP-35 Torrent Feeds</h2>
          </div>
          <div class="meta-line">
            {#if nostrIdentity}
              <span class="mono" title={`Local BIP-340 Nostr publisher key: ${nostrIdentity.pubkey_hex}`}>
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
                {refreshingNostrDir ? 'Querying Relays…' : 'Browse Community Directory'}
              </button>
            {/if}
          </div>
        </div>
        <p class="panel-sub">
          Connect public, self-hosted, or Tor <code>.onion</code> Nostr relays (<code>wss://</code> / <code>ws://</code>)
          with zero central directory server. Verified <strong>NIP-35</strong> (<code>kind: 2003</code>) book torrents
          merge live into Discover search cards alongside your Curators and OPDS libraries, while
          <strong>NIP-78</strong> (<code>kind: 30078</code>) lets anyone discover or publish signed Raivo Curators.
        </p>

        {#if nostrPresets.length > 0}
          <div class="preset-grid">
            {#each nostrPresets as preset (preset.id)}
              <div class="preset-card">
                <div>
                  <div class="meta-line" style="margin-bottom: 6px;">
                    <span class="tag">NIP-35 + DIR</span>
                    {#if preset.supports_nip50}
                      <span class="tag tag-accent">NIP-50 Search</span>
                    {:else}
                      <span class="tag tag-sage">Public Relay</span>
                    {/if}
                  </div>
                  <h3>{preset.alias}</h3>
                  <p>{preset.description}</p>
                </div>
                <div class="action-row">
                  {#if preset.already_added}
                    <span class="tag tag-sage">✓ Connected</span>
                  {:else}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={addingNostr}
                      onclick={() => void handleAddNostrPreset(preset)}
                    >
                      1-Click Connect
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
                      {relay.enabled ? 'Active' : 'Paused'}
                    </span>
                    {#if relay.supports_nip50}
                      <span class="tag tag-accent">NIP-50 Search</span>
                    {/if}
                    <span class={`tag ${relay.nip35_enabled ? 'tag-sage' : ''}`}>
                      {relay.nip35_enabled ? 'NIP-35 On' : 'NIP-35 Off'}
                    </span>
                    <span class={`tag ${relay.directory_enabled ? 'tag-sage' : ''}`}>
                      {relay.directory_enabled ? 'Directory On' : 'Directory Off'}
                    </span>
                    <span class="tag">
                      {relay.books_only ? 'Books Filter' : 'All Torrents'}
                    </span>
                    <span class="mono">{relay.url}</span>
                  </div>
                  {#if relay.last_error}
                    <p style="margin: 6px 0 0; font-size: 0.8rem; color: var(--danger);">
                      Last relay note: {relay.last_error}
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
                      {relay.enabled ? 'Pause' : 'Enable'}
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost"
                      title="Toggle NIP-35 torrent search on this relay"
                      onclick={() =>
                        void handleUpdateNostrRelay(relay, { nip35_enabled: !relay.nip35_enabled })}
                    >
                      {relay.nip35_enabled ? 'NIP-35 ✓' : 'NIP-35 ✗'}
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost"
                      title="Toggle book/academic filter vs all NIP-35 torrents"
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
                      Remove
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
              <strong>Community Curators Found on Nostr ({nostrDirectory.curators.length})</strong>
              <span style="font-size: 0.82rem; color: var(--ink-secondary);">
                {nostrDirectory.relays_succeeded}/{nostrDirectory.relays_queried} relays responded
              </span>
            </div>
            {#if nostrDirectory.curators.length === 0}
              <p class="panel-sub" style="margin-bottom: 0;">
                No community curators announced on your selected relays yet. Click
                <strong>Publish to Nostr</strong> on any subscribed curator above to seed the directory!
              </p>
            {:else}
              <div class="book-list">
                {#each nostrDirectory.curators as entry (entry.canonical_id)}
                  <article class="book-row">
                    <div class="book-info">
                      <h3 class="book-title" style="font-size: 1rem;">{entry.invite.alias}</h3>
                      {#if entry.invite.description}
                        <p class="book-author" style="margin-top: 2px;">{entry.invite.description}</p>
                      {/if}
                      <div class="meta-line" style="margin-top: 6px;">
                        <span class="tag tag-sage">
                          Announced by {entry.announced_by_pubkeys.length} Nostr key{entry.announced_by_pubkeys.length === 1 ? '' : 's'}
                        </span>
                        <span class="tag">{governanceLabel(entry.invite.governance)}</span>
                        <span class="tag">Relays: {entry.relays_seen_on.join(', ')}</span>
                        {#if entry.invite.mirror_urls.length > 0}
                          <span class="mono">{entry.invite.mirror_urls[0]}</span>
                        {/if}
                      </div>
                    </div>
                    <div class="book-actions">
                      {#if entry.already_subscribed}
                        <span class="tag tag-sage">Subscribed</span>
                      {:else}
                        <button
                          type="button"
                          class="btn btn-primary"
                          onclick={() => handlePreviewNostrDirectoryCurator(entry)}
                        >
                          Preview &amp; Subscribe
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
              <label for="nostr-url">Custom Nostr Relay URL (wss://, ws://, or .onion over SOCKS5)</label>
              <input
                id="nostr-url"
                type="text"
                required
                placeholder="wss://relay.ditto.pub or wss://nos.lol"
                bind:value={newNostrUrl}
              />
            </div>
            <div class="field">
              <label for="nostr-alias">Display Name (optional — auto-detected via NIP-11)</label>
              <input id="nostr-alias" type="text" placeholder="e.g. Community Library Relay" bind:value={newNostrAlias} />
            </div>
            <div class="field" style="justify-content: center; gap: 8px;">
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrNip35} />
                Query NIP-35 Torrents in Discover
              </label>
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrDirectory} />
                Use for Community Curator Directory
              </label>
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrBooksOnly} />
                Filter NIP-35 to Books &amp; Academic Docs
              </label>
            </div>
          </div>
          <button
            id="add-nostr-btn"
            type="submit"
            class="btn btn-primary"
            disabled={addingNostr || !newNostrUrl.trim()}
          >
            {addingNostr ? 'Probing Nostr Relay…' : 'Connect Nostr Relay'}
          </button>
        </form>
      </section>

      <section class="panel" style="margin-top: 16px;">
        <h2>Import Swarm Tracker / Magnet Feed (JSON, CSV, Magnets)</h2>
        <p class="panel-sub">
          Connect any third-party torrent/swarm tracker export (such as <strong>ATor</strong> JSON feeds,
          LibGen/Internet Archive CSV/NDJSON lists, Tor <code>.onion</code> feeds over SOCKS5, or plain magnet/infohash
          lists). Filter to endangered swarms, import them into a local searchable Discover shard, or export a
          ready-to-run <code>library-pin --catalog</code> JSON for volunteer seeding.
        </p>

        <div class="form-grid">
          <div class="field" style="grid-column: 1 / -1;">
            <label for="swarm-feed-input">Tracker Feed URL (http/https/.onion) or Pasted JSON / NDJSON / CSV / Magnets</label>
            <textarea
              id="swarm-feed-input"
              rows="3"
              style="width: 100%; resize: vertical; font-family: var(--font-mono); font-size: 0.82rem; padding: 10px 12px; border: 1px solid var(--border); border-radius: var(--radius-sm); background: var(--bg-canvas); color: var(--ink);"
              placeholder="https://example.org/torrents.json  OR  paste JSON/CSV/magnet:?xt=urn:btih:... lines"
              bind:value={swarmInput}
            ></textarea>
          </div>
          <div class="field">
            <label for="swarm-alias">Source Name (Discover Catalog Alias)</label>
            <input
              id="swarm-alias"
              type="text"
              placeholder="e.g. ATor Endangered Swarms"
              bind:value={swarmAlias}
            />
          </div>
          <div class="field">
            <label for="swarm-match">Keyword / Collection Filter (optional)</label>
            <input
              id="swarm-match"
              type="text"
              placeholder="e.g. scimag, libgen, physics"
              bind:value={swarmMatchQuery}
            />
          </div>
          <div class="field">
            <label for="swarm-min-seeders">Min Seeders (optional)</label>
            <input
              id="swarm-min-seeders"
              type="number"
              min="0"
              placeholder="e.g. 1"
              bind:value={swarmMinSeeders}
            />
          </div>
          <div class="field">
            <label for="swarm-max-seeders">Max Seeders (e.g. 3 for endangered)</label>
            <input
              id="swarm-max-seeders"
              type="number"
              min="0"
              placeholder="e.g. 3"
              bind:value={swarmMaxSeeders}
            />
          </div>
          <div class="field">
            <label for="swarm-limit">Max Imported Entries</label>
            <input
              id="swarm-limit"
              type="number"
              min="1"
              placeholder="2500"
              bind:value={swarmLimit}
            />
          </div>
          <div class="field" style="justify-content: flex-end;">
            <label class="facet-toggle">
              <input type="checkbox" bind:checked={swarmRarestFirst} />
              Sort rarest seeders first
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
              {swarmBusy ? 'Working…' : 'Preview Feed'}
            </button>
            <label class="btn btn-secondary" style="cursor: pointer; display: inline-flex; align-items: center;">
              Load Feed File (.json/.csv/.txt)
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
              Import to Discover Search
            </button>
            <button
              id="export-swarm-pin-btn"
              type="button"
              class="btn btn-secondary"
              disabled={swarmBusy || !swarmInput.trim()}
              onclick={() => void handleExportSwarmPinCatalog()}
            >
              Export library-pin Catalog (.json)
            </button>
          </div>
        </div>

        {#if swarmPreview}
          <div style="margin-top: 14px; padding-top: 12px; border-top: 1px solid var(--border-hairline);">
            <div class="meta-line" style="margin-bottom: 10px;">
              <span class="tag">{swarmPreview.total_parsed} parsed</span>
              <span class="tag tag-accent">{swarmPreview.matched_count} matched</span>
              {#if swarmPreview.endangered_count > 0}
                <span class="tag tag-amber">{swarmPreview.endangered_count} endangered (≤3 seeders)</span>
              {/if}
              {#if swarmPreview.total_bytes > 0}
                <span class="tag">{formatBytes(swarmPreview.total_bytes)} total</span>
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
                        <span class="mono">{shortHash(entry.infohash_v2 ?? entry.infohash_v1 ?? '')}</span>
                      </div>
                    </div>
                    <div style="flex-shrink: 0;">
                      {#if entry.seeders != null}
                        <span class={`tag ${entry.seeders <= 3 ? 'tag-amber' : 'tag-sage'}`}>
                          {entry.seeders} seed{entry.seeders === 1 ? '' : 's'}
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
            Advanced: Add Manually by Raw Ed25519 Key or M-of-N Quorum JSON
          </summary>
          <p class="panel-sub" style="margin-top: 10px;">
            Pin an independent curator's Ed25519 PKARR key (<code>pk:...</code>) or M-of-N threshold quorum JSON directly. Search results merge locally and deduplicate by <code>file_sha256</code>.
          </p>
          <form onsubmit={handleAddCurator}>
            <div class="form-grid">
              <div class="field">
                <label for="cur-alias">Curator Alias</label>
                <input id="cur-alias" required placeholder="e.g. Community Classics" bind:value={newCuratorAlias} />
              </div>
              <div class="field">
                <label for="cur-key">Ed25519 Key (pk:/ed25519:) or M-of-N Policy JSON</label>
                <input id="cur-key" required placeholder="pk:... or ed25519:..." bind:value={newCuratorKey} />
              </div>
              <div class="field">
                <label for="cur-prio">Trust Priority (higher wins metadata errata)</label>
                <input id="cur-prio" type="number" min="1" max="1000" bind:value={newCuratorPriority} />
              </div>
              <div class="field">
                <label for="cur-shard">Local Search Shard Directory (optional)</label>
                <input id="cur-shard" placeholder="/data/search_base_shard" bind:value={newCuratorShardDir} />
              </div>
              <div class="field">
                <label for="cur-relay">Nostr Mirror Relay (optional)</label>
                <input id="cur-relay" placeholder="wss://relay.example.invalid" bind:value={newCuratorRelay} />
              </div>
            </div>
            <button type="submit" class="btn btn-primary">Verify &amp; Subscribe</button>
          </form>
        </details>
      </section>
    {:else if activeTab === 'settings'}
      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">Downloaded Books Storage Location</h2>
          </div>
          <div class="meta-line">
            {#if status?.settings.books_storage_dir}
              <span class="tag tag-accent">Custom Folder</span>
            {:else}
              <span class="tag tag-sage">Default App Data</span>
            {/if}
            <button
              id="open-books-folder-btn"
              type="button"
              class="btn btn-secondary"
              onclick={() => void handleOpenBooksFolder()}
            >
              Open Folder
            </button>
          </div>
        </div>
        <p class="panel-sub">
          Choose where newly downloaded EPUBs and PDFs are stored and seeded from (for example, an external drive or synced folder).
        </p>

        {#if status}
          <div class="url-box" title={status.effective_books_dir}>
            <code>{status.effective_books_dir}</code>
          </div>
        {/if}

        <form onsubmit={handleSaveBooksStorageDir}>
          <div class="field" style="margin-bottom: 12px;">
            <label for="set-books-dir">Default Books Folder Path (leave blank for default)</label>
            <div class="path-input-row">
              <input
                id="set-books-dir"
                type="text"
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
                Browse…
              </button>
              <button
                id="reset-books-dir-btn"
                type="button"
                class="btn btn-ghost"
                disabled={savingStorage || (!status?.settings.books_storage_dir && !booksStorageDirDraft.trim())}
                onclick={() => void handleResetBooksStorageDir()}
              >
                Reset to Default
              </button>
            </div>
          </div>

          <label class="facet-toggle" style="cursor: pointer; margin-bottom: 14px; display: inline-flex;">
            <input id="set-migrate-books" type="checkbox" bind:checked={migrateExistingBooks} />
            Move existing downloaded books ({localBooks.length}) to the new folder and re-attach Hot v2 seeds
          </label>

          <div class="action-row">
            <button
              id="save-books-dir-btn"
              type="submit"
              class="btn btn-primary"
              disabled={savingStorage}
            >
              {savingStorage ? 'Applying Storage Location…' : 'Apply Storage Location'}
            </button>
          </div>
        </form>
      </section>

      <section class="panel">
        <h2>Gentle Background Seeding &amp; Privacy</h2>
        <p class="panel-sub">
          Casual readers strengthen the Hot BitTorrent v2 swarm automatically within a capped rolling cache (default 10 GiB) and polite upload bandwidth limit (default 256 KiB/s). Pinned books are never evicted.
        </p>

        <form onsubmit={handleSaveSettings}>
          <div class="form-grid">
            <div class="field">
              <label for="set-budget">Rolling Cache Budget ({cacheBudgetGb} GiB)</label>
              <input id="set-budget" type="range" min="1" max="200" bind:value={cacheBudgetGb} />
            </div>
            <div class="field">
              <label for="set-upload">Upload Rate Limit ({uploadLimitKbps === 0 ? 'Unlimited' : `${uploadLimitKbps} KiB/s`})</label>
              <input id="set-upload" type="number" min="0" max="50000" step="32" bind:value={uploadLimitKbps} />
            </div>
            <div class="field" style="justify-content: center;">
              <label class="facet-toggle" style="cursor: pointer;">
                <input id="set-seed-toggle" type="checkbox" bind:checked={backgroundSeeding} />
                Auto-seed cached Hot v2 books in background
              </label>
            </div>
          </div>

          <div class="form-grid">
            <div class="field">
              <label for="set-transport">Swarm Privacy Transport</label>
              <select id="set-transport" bind:value={privacyMode}>
                <option value="clearnet">Direct Clearnet (BitTorrent v2 + Mainline DHT)</option>
                <option value="i2p_sam">I2P SAM v3 Bridge (Anonymous; no clearnet DHT)</option>
                <option value="socks5">SOCKS5 Proxy (Tor / VPN proxy)</option>
                <option value="wire_guard_interface">WireGuard / VPN Interface Bind</option>
              </select>
            </div>

            {#if privacyMode === 'i2p_sam'}
              <div class="field">
                <label for="set-i2p-host">I2P SAM Host</label>
                <input id="set-i2p-host" bind:value={i2pSamHost} />
              </div>
              <div class="field">
                <label for="set-i2p-port">I2P SAM Port</label>
                <input id="set-i2p-port" type="number" bind:value={i2pSamPort} />
              </div>
            {:else if privacyMode === 'socks5'}
              <div class="field">
                <label for="set-socks-host">SOCKS5 Host</label>
                <input id="set-socks-host" bind:value={socksHost} />
              </div>
              <div class="field">
                <label for="set-socks-port">SOCKS5 Port</label>
                <input id="set-socks-port" type="number" bind:value={socksPort} />
              </div>
            {:else if privacyMode === 'wire_guard_interface'}
              <div class="field">
                <label for="set-wg-iface">Tunnel Interface (e.g. wg0)</label>
                <input id="set-wg-iface" bind:value={wgInterface} />
              </div>
            {/if}

            <div class="field">
              <label for="set-sqlite">Air-Gapped Offline SQLite FTS5 Catalog (optional)</label>
              <input
                id="set-sqlite"
                placeholder="/data/core_catalog.sqlite"
                bind:value={offlineSqlitePath}
              />
            </div>
          </div>

          <button id="save-settings-btn" type="submit" class="btn btn-primary">
            Apply Seeding &amp; Privacy Policy
          </button>
        </form>
      </section>

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">App Version &amp; Updates</h2>
          </div>
          <div class="meta-line">
            <span class="mono">v{status?.app_version ?? '0.5.0'}</span>
            {#if updateInfo?.update_available}
              <span class="tag tag-accent">Update {updateInfo.latest_tag} available</span>
            {:else if updateInfo}
              <span class="tag tag-sage">Up to date</span>
            {/if}
          </div>
        </div>
        <p class="panel-sub">
          Updates are fetched directly from official GitHub Releases and verified against <code>SHA256SUMS.txt</code> before installing.
          {#if status?.settings.privacy_transport.mode === 'i2p_sam'}
            Clearnet GitHub checks are paused while <strong>I2P SAM</strong> mode is active.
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
            {checkingUpdates ? 'Checking GitHub Releases…' : 'Check for Updates'}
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
                Downloading &amp; Verifying…
              {:else if updateInfo.direct_install_supported}
                Download &amp; Install {updateInfo.latest_tag}
              {:else}
                Open {updateInfo.latest_tag} on GitHub
              {/if}
            </button>
          {/if}
          <button
            type="button"
            class="btn btn-ghost"
            onclick={() => void handleOpenReleases()}
          >
            View GitHub Releases
          </button>
        </div>
      </section>
    {/if}
  </main>

  <footer class="footer-bar">
    <div class="footer-inner">
      <span>
        Raivo Archive v{status?.app_version ?? '0.5.0'} · {isTauriRuntime() ? 'Native Tauri v2' : 'Browser Preview'} · libtorrent-rasterbar {status?.libtorrent_version ?? '2.0'}
      </span>
      <span>
        Zero central servers · Zero DNS dependency · Peer port {status?.listen_port ?? '—'}
      </span>
    </div>
  </footer>
</div>

{#if openReaderBook}
  <ReaderModal book={openReaderBook} onclose={() => (openReaderBook = null)} />
{/if}

{#if showWifiModal}
  <WifiSyncModal
    status={wifiSync}
    defaultPort={status?.settings.wifi_sync_port ?? 0}
    defaultRequirePin={status?.settings.wifi_sync_require_pin ?? true}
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
    onconfirminvite={(invite) => void handleConfirmInvite(invite)}
    onconfirmpack={(pack) => void handleConfirmPack(pack)}
    onclose={() => {
      importPreview = null;
      importModalError = null;
    }}
  />
{/if}
