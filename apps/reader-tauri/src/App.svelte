<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import {
    addCuratorSubscription,
    deleteLocalBook,
    getAppStatus,
    importLocalBook,
    isTauriRuntime,
    listCurators,
    listLocalLibrary,
    removeCuratorSubscription,
    searchCatalog,
    seedSampleCatalog,
    startDownload,
    togglePinBook,
    updateSettings,
  } from './lib/backend';
  import { formatBytes, governanceLabel, shortHash, sourceTierLabel } from './lib/format';
  import ReaderModal from './lib/components/ReaderModal.svelte';
  import WifiSyncModal from './lib/components/WifiSyncModal.svelte';
  import type {
    AppStatusSnapshot,
    CachedBookEntry,
    CatalogDocument,
    CuratorSubscription,
    FederatedSearchResponse,
    PrivacyTransport,
    ReaderSettings,
    WifiSyncStatus,
  } from './lib/types';

  type ActiveTab = 'discover' | 'library' | 'curators' | 'settings';

  let activeTab = $state<ActiveTab>('discover');
  let status = $state<AppStatusSnapshot | null>(null);
  let searchResult = $state<FederatedSearchResponse | null>(null);
  let localBooks = $state<CachedBookEntry[]>([]);
  let curators = $state<CuratorSubscription[]>([]);
  let wifiSync = $state<WifiSyncStatus | null>(null);

  let notice = $state<{ kind: 'info' | 'error'; text: string } | null>(null);
  let searching = $state<boolean>(false);
  let downloadingSha = $state<Record<string, boolean>>({});
  let openReaderBook = $state<CachedBookEntry | null>(null);
  let showWifiModal = $state<boolean>(false);
  let searchInputEl = $state<HTMLInputElement | null>(null);

  // Faceted search filters
  let queryText = $state<string>('');
  let filterFormat = $state<string>('');
  let filterLanguage = $state<string>('');
  let filterYearMin = $state<string>('');
  let filterYearMax = $state<string>('');
  let filterStemOnly = $state<boolean>(false);
  let filterCurator = $state<string>('');

  // Curator form
  let newCuratorAlias = $state<string>('');
  let newCuratorKey = $state<string>('');
  let newCuratorPriority = $state<number>(70);
  let newCuratorShardDir = $state<string>('');
  let newCuratorRelay = $state<string>('');

  // Local import form
  let importPath = $state<string>('');
  let importTitle = $state<string>('');

  // Settings draft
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

  const localBySha = $derived(
    new Map(localBooks.map((b) => [b.file_sha256.toLowerCase(), b]))
  );

  const enrichedHits = $derived(
    (searchResult?.hits ?? []).map((hit) => {
      const sha = hit.doc.file_sha256?.toLowerCase() ?? '';
      return {
        hit,
        cached: sha ? localBySha.get(sha) : undefined,
        busy: Boolean(downloadingSha[sha || hit.doc.work_cluster_id.toLowerCase()]),
      };
    })
  );

  const cachePercent = $derived(
    status && status.cache.budget_bytes > 0
      ? Math.min(100, (status.cache.used_bytes / status.cache.budget_bytes) * 100)
      : 0
  );

  function syncSettingsForm(s: ReaderSettings) {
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
      const [st, books, curs] = await Promise.all([
        getAppStatus(),
        listLocalLibrary(),
        listCurators(),
      ]);
      status = st;
      wifiSync = st.wifi_sync;
      localBooks = books;
      curators = curs;
      syncSettingsForm(st.settings);
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
    }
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

  async function handleDownload(doc: CatalogDocument) {
    const key = (doc.file_sha256 ?? doc.work_cluster_id).toLowerCase();
    downloadingSha = { ...downloadingSha, [key]: true };
    notice = null;
    try {
      const job = await startDownload(doc);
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
        text: `Loaded ${res.books_imported} verified public-domain works across ${res.curators_added} curators.`,
      };
    } catch (err) {
      notice = { kind: 'error', text: err instanceof Error ? err.message : String(err) };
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

  function handleGlobalKey(ev: KeyboardEvent) {
    if (ev.key === '/' && document.activeElement?.tagName !== 'INPUT' && document.activeElement?.tagName !== 'TEXTAREA') {
      ev.preventDefault();
      activeTab = 'discover';
      searchInputEl?.focus();
    }
  }

  onMount(async () => {
    window.addEventListener('keydown', handleGlobalKey);
    await refreshAll();
    await runSearch();
  });

  onDestroy(() => {
    window.removeEventListener('keydown', handleGlobalKey);
  });
</script>

<div class="app-shell">
  <header class="topbar">
    <div class="topbar-inner">
      <div class="brand">
        <div class="brand-mark" aria-hidden="true">R</div>
        <h1>Raivo Archive</h1>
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
            if (activeTab === 'discover') void runSearch();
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
          Curators ({curators.length})
        </button>
        <button
          id="tab-settings"
          class={`nav-tab ${activeTab === 'settings' ? 'active' : ''}`}
          onclick={() => (activeTab = 'settings')}>Seeding</button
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

        {#if curators.length > 1}
          <div class="facet-group">
            <label for="facet-curator">Curator</label>
            <select id="facet-curator" bind:value={filterCurator} onchange={() => void runSearch()}>
              <option value="">All ({curators.length})</option>
              {#each curators as c (c.alias)}
                <option value={c.alias}>{c.alias}</option>
              {/each}
            </select>
          </div>
        {/if}

        <div class="facet-meta">
          {#if searching}
            Querying shards…
          {:else if searchResult}
            {searchResult.hits.length} result{searchResult.hits.length === 1 ? '' : 's'} ·
            {searchResult.curators_queried} curator{searchResult.curators_queried === 1 ? '' : 's'} ·
            {formatBytes(searchResult.telemetry.remote_bytes_fetched)} fetched
          {/if}
        </div>
      </section>

      {#if curators.length === 0 && !status?.settings.offline_sqlite_path}
        <div class="empty-state">
          <h2>Zero-Backend Local Search Ready</h2>
          <p>
            Subscribe to an Ed25519 or M-of-N quorum curator shard in the Curators tab, or load the
            built-in verified public-domain sample library to try instant faceted search, EPUB/PDF
            reading, and KOReader Wi-Fi Sync immediately.
          </p>
          <div class="action-row" style="justify-content: center;">
            <button id="bootstrap-sample-btn" class="btn btn-primary" onclick={handleBootstrapSample}>
              Load Public-Domain Sample Catalog
            </button>
            <button class="btn btn-secondary" onclick={() => (activeTab = 'curators')}>
              Add Curator Key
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
                  <span>{formatBytes(hit.doc.filesize)}</span>
                  {#if hit.doc.is_stem}
                    <span class="tag tag-amber">STEM</span>
                  {/if}
                  {#each hit.curators_vouching as voucher}
                    <span class="tag tag-sage">✓ {voucher}</span>
                  {/each}
                  {#if hit.doc.file_sha256}
                    <span class="mono" title={hit.doc.file_sha256}>sha256:{shortHash(hit.doc.file_sha256)}</span>
                  {/if}
                </div>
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
                    onclick={() => void handleDownload(hit.doc)}
                  >
                    {busy ? 'Fetching from Swarm…' : '1-Click Download'}
                  </button>
                  <span style="font-size: 0.78rem; color: var(--ink-muted);">
                    {hit.doc.bt2_merkle_root ? 'Hot BT v2 / Cold Fallback' : 'Cold v1 Piece Slice'}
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
                <div class="action-row">
                  <button class="btn btn-primary" onclick={() => (openReaderBook = book)}>Open Reader</button>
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
        <h2>Subscribe to a Curator</h2>
        <p class="panel-sub">
          Pin any independent curator's Ed25519 PKARR key (<code>pk:...</code>) or M-of-N threshold quorum JSON. Search results merge locally and deduplicate by <code>file_sha256</code>.
        </p>
        <form onsubmit={handleAddCurator}>
          <div class="form-grid">
            <div class="field">
              <label for="cur-alias">Curator Alias</label>
              <input id="cur-alias" required placeholder="e.g. Open Science Collective" bind:value={newCuratorAlias} />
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
              <label for="cur-shard">Local Phase 3 Shard Directory (optional)</label>
              <input id="cur-shard" placeholder="/data/search_base_shard" bind:value={newCuratorShardDir} />
            </div>
            <div class="field">
              <label for="cur-relay">Nostr Mirror Relay (optional)</label>
              <input id="cur-relay" placeholder="wss://relay.example.invalid" bind:value={newCuratorRelay} />
            </div>
          </div>
          <button type="submit" class="btn btn-primary">Verify &amp; Subscribe</button>
        </form>
      </section>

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
              <button class="btn btn-danger" onclick={() => void handleRemoveCurator(cur.alias)}>Unsubscribe</button>
            </div>
          </article>
        {/each}
      </div>
    {:else if activeTab === 'settings'}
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
    {/if}
  </main>

  <footer class="footer-bar">
    <div class="footer-inner">
      <span>
        {isTauriRuntime() ? 'Native Tauri v2' : 'Browser Preview'} · libtorrent-rasterbar {status?.libtorrent_version ?? '2.0'}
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
