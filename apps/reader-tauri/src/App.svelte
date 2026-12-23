<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import {
    cancelDownload,
    checkForUpdates,
    clearFinishedDownloads,
    confirmImportCuratorPack,
    confirmSubscribeInvite,
    deleteLocalBook,
    enableStarterCatalog,
    enqueueDownload,
    exportBookEpub3,
    exportBookHtml,
    getAppStatus,
    getNostrIdentity,
    getStarterCatalogInfo,
    getSwarmTelemetry,
    importLocalBook,
    installCodecArtifact,
    installLatestUpdate,
    isTauriRuntime,
    listAnnotationCounts,
    listCurators,
    listLibraryShelves,
    listLocalLibrary,
    listNostrRelayPresets,
    listNostrRelays,
    listOpdsCatalogs,
    listOpdsPresets,
    listPublishedShards,
    listQueuedDownloads,
    listReadingProgress,
    listRecommendedCurators,
    listenDeepLinks,
    listenOpenFiles,
    listenWindowFileDrop,
    openBookExternal,
    openReleasePage,
    pauseDownload,
    pickExportSavePath,
    previewCuratorInput,
    publishBookToNostr,
    resumeDownload,
    seedSampleCatalog,
    setUiLocale,
    syncCurators,
    takePendingDeepLinks,
    takePendingOpenFiles,
    togglePinBook,
  } from './lib/backend';
  import {
    SUPPORTED_DROP_BADGES,
    partitionDroppedPaths,
    shouldAutoOpenSingleBook,
    type ClassifiedDroppedFile,
  } from './lib/fileIntake';
  import { formatBytes, formatRate, shortHash, sourceTierLabel } from './lib/format';
  import {
    SUPPORTED_UI_LOCALES,
    applyDocumentLocale,
    createTranslator,
    detectSystemUiLocale,
    getLocaleDirection,
    getLocaleMeta,
    resolveUiLocale,
    type UiLocaleCode,
  } from './lib/i18n';
  import { extractLibraryTaxonomies } from './lib/libraryTools';
  import { readerModalInstanceKey } from './lib/readerTools';
  import BookMetadataModal from './lib/components/BookMetadataModal.svelte';
  import CuratorImportModal from './lib/components/CuratorImportModal.svelte';
  import DownloadQueuePanel from './lib/components/DownloadQueuePanel.svelte';
  import PublishShardModal from './lib/components/PublishShardModal.svelte';
  import ReaderModal from './lib/components/ReaderModal.svelte';
  import RpkBrowserModal from './lib/components/RpkBrowserModal.svelte';
  import WifiSyncModal from './lib/components/WifiSyncModal.svelte';
  import WorkDetailDrawer from './lib/components/WorkDetailDrawer.svelte';
  import DiscoverView from './lib/views/DiscoverView.svelte';
  import LibraryView from './lib/views/LibraryView.svelte';
  import SettingsView from './lib/views/SettingsView.svelte';
  import SourcesView from './lib/views/SourcesView.svelte';
  import type {
    AppStatusSnapshot,
    CachedBookEntry,
    CatalogDocument,
    CuratorImportPreview,
    CuratorInvite,
    CuratorPack,
    CuratorSubscription,
    DiscoveredCurator,
    DownloadJob,
    FederatedSearchHit,
    NostrIdentityView,
    NostrRelayPreset,
    NostrRelaySubscription,
    OpdsCatalogPreset,
    OpdsCatalogView,
    PublishShardResult,
    PublishedShardProfile,
    ReadingProgress,
    RpkBookSummary,
    RpkReaderSource,
    StarterCatalogInfo,
    SwarmTelemetrySnapshot,
    UpdateCheckResult,
    WifiSyncStatus,
    WorkMirrorSource,
  } from './lib/types';

  type ActiveTab = 'discover' | 'library' | 'curators' | 'settings';

  let activeTab = $state<ActiveTab>('discover');
  let status = $state<AppStatusSnapshot | null>(null);
  let localBooks = $state<CachedBookEntry[]>([]);
  let readingProgressMap = $state<Record<string, ReadingProgress>>({});
  let annotationCountMap = $state<Record<string, number>>({});
  let libraryShelves = $state<string[]>([]);
  let editingMetaBook = $state<CachedBookEntry | null>(null);

  let downloadJobs = $state<DownloadJob[]>([]);
  let swarmTelemetry = $state<SwarmTelemetrySnapshot>({
    active_downloads: 0,
    paused_downloads: 0,
    completed_downloads: 0,
    failed_downloads: 0,
    total_download_rate_bps: 0,
    total_upload_rate_bps: 0,
    total_active_peers: 0,
    total_active_seeds: 0,
    seeding_books: 0,
    upload_limit_kbps: 256,
  });
  let showDownloadQueue = $state<boolean>(false);
  let queuePollTimer: ReturnType<typeof setInterval> | null = null;
  let queuePollInFlight = false;
  let queuePollDirty = false;
  let queuePollSeq = 0;
  let appDestroyed = false;
  const pendingDownloadJobs = new Map<string, string | null>();
  const seenCompletedJobs = new Set<string>();

  let curators = $state<CuratorSubscription[]>([]);
  let publishedShards = $state<PublishedShardProfile[]>([]);
  let recommendedCurators = $state<DiscoveredCurator[]>([]);
  let opdsCatalogs = $state<OpdsCatalogView[]>([]);
  let opdsPresets = $state<OpdsCatalogPreset[]>([]);
  let nostrRelays = $state<NostrRelaySubscription[]>([]);
  let nostrPresets = $state<NostrRelayPreset[]>([]);
  let nostrIdentity = $state<NostrIdentityView | null>(null);
  let starterInfo = $state<StarterCatalogInfo | null>(null);

  let wifiSync = $state<WifiSyncStatus | null>(null);
  let notice = $state<{ kind: 'info' | 'error'; text: string } | null>(null);
  let enablingStarter = $state<boolean>(false);
  let syncingCurators = $state<boolean>(false);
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

  let queryText = $state<string>('');
  let searchRefreshNonce = $state<number>(0);
  let searchResetNonce = $state<number>(0);
  let searchInputNonce = $state<number>(0);
  let searchInputEl = $state<HTMLInputElement | null>(null);
  let autoUpdateTimer: ReturnType<typeof setTimeout> | null = null;

  let dragDropActive = $state<boolean>(false);
  let dragPreviewFiles = $state<ClassifiedDroppedFile[]>([]);

  let showUpdatePopover = $state<boolean>(false);
  let versionWrapEl = $state<HTMLDivElement | null>(null);
  let updateInfo = $state<UpdateCheckResult | null>(null);
  let checkingUpdates = $state<boolean>(false);
  let installingUpdate = $state<boolean>(false);
  let updateError = $state<string | null>(null);

  let importPreview = $state<CuratorImportPreview | null>(null);
  let importModalBusy = $state<boolean>(false);
  let importModalError = $state<string | null>(null);
  let unlistenDeepLinks: (() => void) | null = null;
  let unlistenOpenFiles: (() => void) | null = null;
  let unlistenFileDrop: (() => void) | null = null;

  let uiLocalePref = $state<string>('auto');
  const systemDetectedLocale = detectSystemUiLocale();
  const activeLocale = $derived<UiLocaleCode>(resolveUiLocale(uiLocalePref));
  const activeLocaleDir = $derived(getLocaleDirection(activeLocale));
  const t = $derived(createTranslator(activeLocale));

  $effect(() => {
    applyDocumentLocale(activeLocale);
  });

  const availableShelves = $derived(extractLibraryTaxonomies(localBooks, libraryShelves).shelves);
  const enabledOpdsCount = $derived(opdsCatalogs.filter((c) => c.enabled).length);
  const enabledNostrNip35Count = $derived(
    nostrRelays.filter((r) => r.enabled && r.nip35_enabled).length
  );
  const totalSourceCount = $derived(curators.length + enabledOpdsCount + enabledNostrNip35Count);
  const localBySha = $derived(
    new Map(localBooks.map((b) => [b.file_sha256.toLowerCase(), b]))
  );
  const localByWorkId = $derived(
    new Map(
      localBooks
        .filter((b) => b.work_cluster_id)
        .map((b) => [(b.work_cluster_id as string).trim().toLowerCase(), b])
    )
  );
  const selectedDetailCached = $derived.by<CachedBookEntry | null>(() => {
    if (!selectedDetailHit) return null;
    const d = selectedDetailHit.doc;
    return (
      (d.file_sha256 ? localBySha.get(d.file_sha256.trim().toLowerCase()) : undefined) ??
      localByWorkId.get(d.work_cluster_id.trim().toLowerCase()) ??
      null
    );
  });
  const selectedDetailBusy = $derived.by<boolean>(() => {
    if (!selectedDetailHit) return false;
    const d = selectedDetailHit.doc;
    const key = (d.file_sha256?.trim() || d.work_cluster_id.trim()).toLowerCase();
    return Boolean(downloadingSha[key]);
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


  const versionTooltip = $derived.by(() => {
    const version = status?.app_version ?? '0.16.3';
    if (checkingUpdates) return t('version.tooltip.checking', { version });
    if (updateInfo?.update_available) {
      return t('version.tooltip.available', { version, tag: updateInfo.latest_tag });
    }
    if (updateInfo) {
      return t('version.tooltip.uptodate', { version, tag: updateInfo.latest_tag });
    }
    return t('version.tooltip.default', { version });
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
        shelves,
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
        listLibraryShelves(),
      ]);
      status = st;
      wifiSync = st.wifi_sync;
      localBooks = books;
      libraryShelves = shelves;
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
        void refreshDownloadQueue();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  function stopQueuePolling() {
    if (queuePollTimer) {
      clearInterval(queuePollTimer);
      queuePollTimer = null;
    }
  }

  function ensureQueuePolling() {
    if (queuePollTimer) return;
    queuePollTimer = setInterval(() => {
      void refreshDownloadQueue();
    }, 600);
  }

  async function refreshDownloadQueue() {
    if (appDestroyed) return;
    if (queuePollInFlight) {
      queuePollDirty = true;
      return;
    }
    queuePollInFlight = true;
    const seq = ++queuePollSeq;
    try {
      const [jobs, tel] = await Promise.all([listQueuedDownloads(), getSwarmTelemetry()]);
      if (appDestroyed || seq !== queuePollSeq) return;
      downloadJobs = jobs;
      swarmTelemetry = tel;

      let newlyCompleted: DownloadJob | null = null;
      const activeKeys = new Set<string>();
      const activeJobIds = new Set<string>();
      for (const j of jobs) {
        const isActive =
          j.state === 'queued' ||
          j.state === 'fetching_hot' ||
          j.state === 'fetching_magnet' ||
          j.state === 'slicing_cold' ||
          j.state === 'fetching_open_access' ||
          j.state === 'verifying';
        if (isActive) {
          activeJobIds.add(j.job_id);
          if (j.target_sha256) {
            activeKeys.add(j.target_sha256.trim().toLowerCase());
          }
        }
        if (j.state === 'completed' && !seenCompletedJobs.has(j.job_id)) {
          seenCompletedJobs.add(j.job_id);
          newlyCompleted = j;
        }
      }

      for (const [k, jid] of pendingDownloadJobs.entries()) {
        if (jid !== null && !activeJobIds.has(jid)) {
          pendingDownloadJobs.delete(k);
        }
      }

      if (Object.values(downloadingSha).some(Boolean)) {
        const nextBusy: Record<string, boolean> = {};
        for (const [k, v] of Object.entries(downloadingSha)) {
          if (!v) continue;
          const pendingJobId = pendingDownloadJobs.get(k);
          if (
            activeKeys.has(k) ||
            pendingJobId === null ||
            (pendingJobId !== undefined && activeJobIds.has(pendingJobId))
          ) {
            nextBusy[k] = true;
          }
        }
        downloadingSha = nextBusy;
      }

      if (newlyCompleted) {
        const [st, books, progressMap, noteCounts] = await Promise.all([
          getAppStatus(),
          listLocalLibrary(),
          listReadingProgress(),
          listAnnotationCounts(),
        ]);
        if (appDestroyed || seq !== queuePollSeq) return;
        status = st;
        localBooks = books;
        readingProgressMap = progressMap;
        annotationCountMap = noteCounts;
        notice = {
          kind: 'info',
          text: t('queue.notice_ready', {
            title: newlyCompleted.completed_book?.title ?? newlyCompleted.title,
            tier: sourceTierLabel(newlyCompleted.source_tier),
          }),
        };
      }

      const hasOngoing = jobs.some(
        (j) =>
          j.state === 'queued' ||
          j.state === 'fetching_hot' ||
          j.state === 'fetching_magnet' ||
          j.state === 'slicing_cold' ||
          j.state === 'fetching_open_access' ||
          j.state === 'verifying' ||
          j.state === 'paused'
      );
      if (hasOngoing || showDownloadQueue) {
        ensureQueuePolling();
      } else {
        stopQueuePolling();
      }
    } catch {
      // Non-fatal telemetry polling error
    } finally {
      queuePollInFlight = false;
      if (queuePollDirty && !appDestroyed) {
        queuePollDirty = false;
        void refreshDownloadQueue();
      }
    }
  }

  async function handlePauseJob(jobId: string) {
    try {
      await pauseDownload(jobId);
      await refreshDownloadQueue();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleResumeJob(jobId: string) {
    try {
      await resumeDownload(jobId);
      await refreshDownloadQueue();
      ensureQueuePolling();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleCancelJob(jobId: string) {
    try {
      await cancelDownload(jobId);
      await refreshDownloadQueue();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }

  async function handleClearFinishedJobs() {
    try {
      await clearFinishedDownloads();
      await refreshDownloadQueue();
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
  }


  async function handleMetadataSaved(updated: CachedBookEntry) {
    localBooks = localBooks.map((b) =>
      b.file_sha256.toLowerCase() === updated.file_sha256.toLowerCase() ? updated : b
    );
    libraryShelves = await listLibraryShelves();
    notice = { kind: 'info', text: t('modal.meta.saved_notice', { title: updated.title }) };
  }


  function openPublishStudio(includeLibrary = false) {
    publishInitialLibrary = includeLibrary;
    showPublishModal = true;
  }

  async function handleShardPublished(result: PublishShardResult) {
    await refreshAll();
    if (result.subscribed_locally) {
      searchRefreshNonce += 1;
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


  async function handleDownload(doc: CatalogDocument, fallbackSources: WorkMirrorSource[] = []) {
    const key = (doc.file_sha256?.trim() || doc.work_cluster_id.trim()).toLowerCase();
    pendingDownloadJobs.set(key, null);
    downloadingSha = { ...downloadingSha, [key]: true };
    notice = null;
    try {
      const job = await enqueueDownload(doc, fallbackSources);
      const isActive =
        job.state === 'queued' ||
        job.state === 'fetching_hot' ||
        job.state === 'fetching_magnet' ||
        job.state === 'slicing_cold' ||
        job.state === 'fetching_open_access' ||
        job.state === 'verifying';
      if (isActive) {
        pendingDownloadJobs.set(key, job.job_id);
      } else {
        pendingDownloadJobs.delete(key);
      }
      if (appDestroyed) return;
      downloadJobs = [job, ...downloadJobs.filter((j) => j.job_id !== job.job_id)];
      ensureQueuePolling();
      await refreshDownloadQueue();
      if (job.state === 'completed' && job.completed_book) {
        pendingDownloadJobs.delete(key);
        const nextBusy = { ...downloadingSha };
        delete nextBusy[key];
        downloadingSha = nextBusy;
      } else if (isActive) {
        notice = {
          kind: 'info',
          text: t('queue.notice_queued', { title: job.title }),
        };
      }
    } catch (err) {
      pendingDownloadJobs.delete(key);
      if (appDestroyed) return;
      const nextBusy = { ...downloadingSha };
      delete nextBusy[key];
      downloadingSha = nextBusy;
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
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
      searchRefreshNonce += 1;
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
      searchRefreshNonce += 1;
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
      searchRefreshNonce += 1;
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


  async function openInvitePreview(rawInput: string) {
    const trimmed = rawInput.trim();
    if (!trimmed) return;
    importModalError = null;
    notice = null;
    try {
      importPreview = await previewCuratorInput(trimmed);
      activeTab = 'curators';
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    } finally {
      }
  }


  async function handleConfirmInvite(invite: CuratorInvite) {
    importModalBusy = true;
    importModalError = null;
    try {
      curators = await confirmSubscribeInvite(invite);
      importPreview = null;
      await refreshAll();
      searchRefreshNonce += 1;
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
      await refreshAll();
      searchRefreshNonce += 1;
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
    if (appDestroyed) return;
    searchRefreshNonce += 1;

    const dlUnlisten = await listenDeepLinks((uri) => {
      void openInvitePreview(uri);
    });
    if (appDestroyed) {
      dlUnlisten?.();
      return;
    }
    unlistenDeepLinks = dlUnlisten;
    const pending = await takePendingDeepLinks();
    if (appDestroyed) return;
    if (pending.length > 0) {
      await openInvitePreview(pending[0]);
      if (appDestroyed) return;
    }

    const ofUnlisten = await listenOpenFiles((paths) => {
      void handleIncomingFilePaths(paths);
    });
    if (appDestroyed) {
      ofUnlisten?.();
      return;
    }
    unlistenOpenFiles = ofUnlisten;
    const pendingFiles = await takePendingOpenFiles();
    if (appDestroyed) return;
    if (pendingFiles.length > 0) {
      await handleIncomingFilePaths(pendingFiles);
      if (appDestroyed) return;
    }

    const fdUnlisten = await listenWindowFileDrop((ev) => {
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
    if (appDestroyed) {
      fdUnlisten?.();
      return;
    }
    unlistenFileDrop = fdUnlisten;

    if (isTauriRuntime() && status?.settings.privacy_transport.mode !== 'i2p_sam') {
      autoUpdateTimer = setTimeout(() => {
        void handleCheckUpdates(true);
      }, 2000);
    }
  });

  onDestroy(() => {
    appDestroyed = true;
    window.removeEventListener('keydown', handleGlobalKey);
    window.removeEventListener('click', handleWindowClick);
    window.removeEventListener('dragover', handleWindowDragOver);
    window.removeEventListener('drop', handleWindowDropPreventNav);
    window.removeEventListener('blur', handleWindowBlur);
    unlistenDeepLinks?.();
    unlistenDeepLinks = null;
    unlistenOpenFiles?.();
    unlistenOpenFiles = null;
    unlistenFileDrop?.();
    unlistenFileDrop = null;
    if (autoUpdateTimer) clearTimeout(autoUpdateTimer);
    stopQueuePolling();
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
              v{status?.app_version ?? '0.16.3'}
            {/if}
          </button>

          {#if showUpdatePopover}
            <div class="version-popover" role="dialog" aria-label={t('version.panel_title')}>
              <div class="version-popover-head">
                <strong>{t('app.name')} v{status?.app_version ?? '0.16.3'}</strong>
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
          searchResetNonce += 1;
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
            if (activeTab === 'discover') searchInputNonce += 1;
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
        id="open-download-queue-btn"
        type="button"
        class={`telemetry-pill ${swarmTelemetry.active_downloads > 0 ? 'is-active' : ''}`}
        title={t('queue.title')}
        onclick={() => {
          showDownloadQueue = true;
          void refreshDownloadQueue();
        }}
      >
        {#if swarmTelemetry.active_downloads > 0}
          <span class="dot live"></span>
          <span class="mono">
            {swarmTelemetry.active_downloads} · ↓{formatRate(swarmTelemetry.total_download_rate_bps)}
            {#if swarmTelemetry.total_upload_rate_bps > 0}
              · ↑{formatRate(swarmTelemetry.total_upload_rate_bps)}
            {/if}
          </span>
        {:else if swarmTelemetry.paused_downloads > 0}
          <span class="mono">{t('queue.pill_paused', { count: swarmTelemetry.paused_downloads })}</span>
        {:else}
          <span class="mono">
            {downloadJobs.length > 0
              ? t('queue.pill_count', { count: downloadJobs.length })
              : t('queue.pill_idle', { seeds: swarmTelemetry.seeding_books })}
          </span>
        {/if}
      </button>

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


    <div class={activeTab !== 'discover' ? 'tab-panel-hidden' : undefined}>
      <DiscoverView
        bind:queryText
        {searchRefreshNonce}
        {searchResetNonce}
        {searchInputNonce}
        {activeLocale}
        {curators}
        {opdsCatalogs}
        {nostrRelays}
        offlineSqlitePath={status?.settings.offline_sqlite_path ?? null}
        {localBySha}
        {localByWorkId}
        {downloadingSha}
        {enablingStarter}
        {starterInfo}
        {totalSourceCount}
        ondownload={(doc, sources) => void handleDownload(doc, sources)}
        ondownloadmirror={(doc, mirror, all) => void handleDownloadPreferredMirror(doc, mirror, all)}
        onopenbook={(book) => {
          openReaderRpk = null;
          openReaderBook = book;
        }}
        onopendetail={(hit) => (selectedDetailHit = hit)}
        onenablestarter={() => void handleEnableStarterCatalog()}
        onbootstrapsample={() => void handleBootstrapSample()}
        onopensources={() => (activeTab = 'curators')}
        onopenrpk={() => {
          rpkInitialPath = '';
          showRpkModal = true;
        }}
        onopenwifi={() => (showWifiModal = true)}
        onnotice={(next) => (notice = next)}
      />
    </div>

    <div class={activeTab !== 'library' ? 'tab-panel-hidden' : undefined}>
      <LibraryView
        {localBooks}
        {libraryShelves}
        {readingProgressMap}
        {annotationCountMap}
        {status}
        {enabledNostrNip35Count}
        {exportingBookSha}
        {publishingBookSha}
        {activeLocale}
        onopenbook={(book) => {
          openReaderRpk = null;
          openReaderBook = book;
        }}
        onopendetail={(book) => openBookDetailFromLibrary(book)}
        oneditmeta={(book) => (editingMetaBook = book)}
        onexportbook={(book, fmt) => void handleExportBook(book, fmt)}
        onopenexternal={(book) => void handleOpenExternalBook(book)}
        onpublishnostr={(book) => void handlePublishBookToNostr(book)}
        ontogglepin={(book) => void handleTogglePin(book)}
        ondeletebook={(book) => void handleDeleteBook(book)}
        onopenrpk={(path) => {
          if (path) {
            rpkInitialPath = path;
            rpkRefreshNonce += 1;
          } else {
            rpkInitialPath = '';
          }
          showRpkModal = true;
        }}
        onopenpaths={(paths) => handleIncomingFilePaths(paths)}
        onbootstrapsample={() => void handleBootstrapSample()}
        onopenpublish={(inc) => openPublishStudio(inc)}
        onshelveschange={(next) => (libraryShelves = next)}
        onrefresh={() => refreshAll()}
        onnotice={(next) => (notice = next)}
      />
    </div>

    <div class={activeTab !== 'curators' ? 'tab-panel-hidden' : undefined}>
      <SourcesView
        {curators}
        {publishedShards}
        {recommendedCurators}
        {opdsCatalogs}
        {opdsPresets}
        {nostrRelays}
        {nostrPresets}
        {nostrIdentity}
        {starterInfo}
        {enablingStarter}
        {syncingCurators}
        {activeLocale}
        onrefresh={async (shouldSearch) => {
          await refreshAll();
          if (shouldSearch) searchRefreshNonce += 1;
        }}
        onsynccurators={() => void handleSyncCurators()}
        onenablestarter={() => void handleEnableStarterCatalog()}
        onopeninvitepreview={(raw) => void openInvitePreview(raw)}
        onshowpreview={(prev) => {
          importModalError = null;
          importPreview = prev;
        }}
        onopenpublish={(inc) => openPublishStudio(inc)}
        onnotice={(next) => (notice = next)}
      />
    </div>

    <div class={activeTab !== 'settings' ? 'tab-panel-hidden' : undefined}>
      <SettingsView
        {status}
        {uiLocalePref}
        {activeLocale}
        {systemDetectedLocale}
        {nostrRelays}
        {nostrIdentity}
        localBookCount={localBooks.length}
        {updateInfo}
        {checkingUpdates}
        {installingUpdate}
        {updateError}
        onchangelocale={(nextPref) => void handleChangeUiLocale(nextPref)}
        oncheckupdates={(silent) => void handleCheckUpdates(silent)}
        oninstallupdate={() => void handleInstallUpdate()}
        onopenreleases={(url) => void handleOpenReleases(url)}
        onbootstrapsample={() => void handleBootstrapSample()}
        onrefresh={() => refreshAll()}
        onstatusupdate={(next) => (status = next)}
        onnotice={(next) => (notice = next)}
      />
    </div>
  </main>

  <footer class="footer-bar">
    <div class="footer-inner">
      <span>
        {t('app.name')} v{status?.app_version ?? '0.16.3'} · {isTauriRuntime() ? 'Native Tauri v2' : 'Browser Preview'} · libtorrent-rasterbar {status?.libtorrent_version ?? '2.0'}
      </span>
      <span>
        {t('footer.zero_servers', { port: status?.listen_port ?? '—' })}
      </span>
    </div>
  </footer>
</div>

{#if openReaderBook}
  {#key readerModalInstanceKey(openReaderBook, openReaderRpk)}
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
  {/key}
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

{#if showDownloadQueue}
  <DownloadQueuePanel
    jobs={downloadJobs}
    telemetry={swarmTelemetry}
    locale={activeLocale}
    onclose={() => {
      showDownloadQueue = false;
    }}
    onpause={(id) => void handlePauseJob(id)}
    onresume={(id) => void handleResumeJob(id)}
    oncancel={(id) => void handleCancelJob(id)}
    onclear={() => void handleClearFinishedJobs()}
    onopenbook={(book) => {
      openReaderRpk = null;
      openReaderBook = book;
    }}
  />
{/if}

{#if editingMetaBook}
  {#key editingMetaBook.file_sha256}
    <BookMetadataModal
      book={editingMetaBook}
      availableShelves={availableShelves}
      locale={activeLocale}
      onclose={() => {
        editingMetaBook = null;
      }}
      onsaved={(updated) => void handleMetadataSaved(updated)}
    />
  {/key}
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
