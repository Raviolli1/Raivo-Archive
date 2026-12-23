<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { searchCatalog } from '../backend';
  import { formatBytes, shortHash } from '../format';
  import {
    createTranslator,
    formatCatalogLanguage,
    formatCount,
    shortCatalogLanguageName,
    type UiLocaleCode,
  } from '../i18n';
  import {
    formatNumericInput,
    hasNumericInput,
    parseOptionalFloat,
    parseOptionalInt,
  } from '../numericInput';
  import type {
    CachedBookEntry,
    CatalogDocument,
    CuratorSubscription,
    FacetBucket,
    NostrRelaySubscription,
    OpdsCatalogView,
    FederatedSearchHit,
    FederatedSearchResponse,
    SearchSort,
    StarterCatalogInfo,
    WorkMirrorSource,
  } from '../types';

  interface Props {
    queryText: string;
    searchRefreshNonce: number;
    searchResetNonce: number;
    searchInputNonce: number;
    activeLocale: UiLocaleCode;
    curators: CuratorSubscription[];
    opdsCatalogs: OpdsCatalogView[];
    nostrRelays: NostrRelaySubscription[];
    offlineSqlitePath: string | null;
    localBySha: Map<string, CachedBookEntry>;
    localByWorkId: Map<string, CachedBookEntry>;
    downloadingSha: Record<string, boolean>;
    enablingStarter: boolean;
    starterInfo: StarterCatalogInfo | null;
    totalSourceCount: number;
    ondownload: (doc: CatalogDocument, fallbackSources?: WorkMirrorSource[]) => void;
    ondownloadmirror: (
      doc: CatalogDocument,
      preferred: WorkMirrorSource,
      allMirrors: WorkMirrorSource[]
    ) => void;
    onopenbook: (book: CachedBookEntry) => void;
    onopendetail: (hit: FederatedSearchHit) => void;
    onenablestarter: () => void;
    onbootstrapsample: () => void;
    onopensources: () => void;
    onopenrpk: () => void;
    onopenwifi: () => void;
    onnotice: (next: { kind: 'info' | 'error'; text: string } | null) => void;
  }

  let {
    queryText = $bindable(''),
    searchRefreshNonce,
    searchResetNonce,
    searchInputNonce,
    activeLocale,
    curators,
    opdsCatalogs,
    nostrRelays,
    offlineSqlitePath,
    localBySha,
    localByWorkId,
    downloadingSha,
    enablingStarter,
    starterInfo,
    totalSourceCount,
    ondownload,
    ondownloadmirror,
    onopenbook,
    onopendetail,
    onenablestarter,
    onbootstrapsample,
    onopensources,
    onopenrpk,
    onopenwifi,
    onnotice,
  }: Props = $props();

  const t = $derived(createTranslator(activeLocale));

  let searchResult = $state<FederatedSearchResponse | null>(null);
  let searching = $state<boolean>(false);
  let searchDebounceTimer: ReturnType<typeof setTimeout> | null = null;
  // Faceted search filters, sorting & pagination
  let filterFormat = $state<string>('');
  let filterLanguage = $state<string>('');
  let filterYearMin = $state<number | null>(null);
  let filterYearMax = $state<number | null>(null);
  let filterStemOnly = $state<boolean>(false);
  let filterCurator = $state<string>('');
  let filterIsbn13 = $state<string>('');
  let filterDoi = $state<string>('');
  let filterMinSizeMb = $state<number | null>(null);
  let filterMaxSizeMb = $state<number | null>(null);
  let filterP2pOnly = $state<boolean>(false);
  let showMoreFilters = $state<boolean>(false);
  let sortBy = $state<SearchSort>('relevance');
  let pageSize = $state<number>(40);
  let currentPage = $state<number>(1);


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


  const enrichedHits = $derived(
    (searchResult?.hits ?? []).map((hit) => {
      const sha = hit.doc.file_sha256?.trim().toLowerCase() ?? '';
      const wid = hit.doc.work_cluster_id.trim().toLowerCase();
      return {
        hit,
        cached: (sha ? localBySha.get(sha) : undefined) ?? localByWorkId.get(wid),
        busy: Boolean(downloadingSha[sha || wid]),
      };
    })
  );


  const activeAdvancedFilterCount = $derived(
    (filterIsbn13.trim() ? 1 : 0) +
      (filterDoi.trim() ? 1 : 0) +
      (hasNumericInput(filterMinSizeMb) ? 1 : 0) +
      (hasNumericInput(filterMaxSizeMb) ? 1 : 0) +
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
    if (hasNumericInput(filterYearMin) || hasNumericInput(filterYearMax)) {
      chips.push({
        id: 'years',
        label: `${t('discover.years')}: ${formatNumericInput(filterYearMin) || '…'}–${formatNumericInput(filterYearMax) || '…'}`,
        clear: () => {
          filterYearMin = null;
          filterYearMax = null;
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
    if (hasNumericInput(filterMinSizeMb) || hasNumericInput(filterMaxSizeMb)) {
      chips.push({
        id: 'size',
        label: `${t('discover.size_label')}: ${formatNumericInput(filterMinSizeMb) || '0'}–${formatNumericInput(filterMaxSizeMb) || '∞'}`,
        clear: () => {
          filterMinSizeMb = null;
          filterMaxSizeMb = null;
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


  let searchSeq = 0;
  let mounted = true;

  function clearSearchDebounce() {
    if (searchDebounceTimer) {
      clearTimeout(searchDebounceTimer);
      searchDebounceTimer = null;
    }
  }

  function resetPageAndSearch() {
    clearSearchDebounce();
    currentPage = 1;
    void runSearch();
  }

  function clearAllFilters() {
    clearSearchDebounce();
    queryText = '';
    filterFormat = '';
    filterLanguage = '';
    filterYearMin = null;
    filterYearMax = null;
    filterStemOnly = false;
    filterCurator = '';
    filterIsbn13 = '';
    filterDoi = '';
    filterMinSizeMb = null;
    filterMaxSizeMb = null;
    filterP2pOnly = false;
    sortBy = 'relevance';
    currentPage = 1;
    void runSearch();
  }

  function goToPage(nextPage: number) {
    clearSearchDebounce();
    currentPage = Math.max(1, nextPage);
    void runSearch();
    if (typeof window !== 'undefined') {
      window.scrollTo({ top: 0, behavior: 'smooth' });
    }
  }

  function scheduleSearch() {
    clearSearchDebounce();
    searchDebounceTimer = setTimeout(() => {
      searchDebounceTimer = null;
      currentPage = 1;
      void runSearch();
    }, 180);
  }

  async function runSearch() {
    const seq = ++searchSeq;
    searching = true;
    try {
      const parsedMin = parseOptionalInt(filterYearMin);
      const parsedMax = parseOptionalInt(filterYearMax);
      const parsedMinMb = parseOptionalFloat(filterMinSizeMb, { min: 0 });
      const parsedMaxMb = parseOptionalFloat(filterMaxSizeMb, { min: 0 });
      const res = await searchCatalog({
        text: queryText,
        format: filterFormat || null,
        language: filterLanguage || null,
        isbn13: filterIsbn13.trim() || null,
        doi: filterDoi.trim() || null,
        is_stem: filterStemOnly ? true : null,
        year_min: parsedMin,
        year_max: parsedMax,
        min_filesize: parsedMinMb !== null ? Math.round(parsedMinMb * 1024 * 1024) : null,
        max_filesize: parsedMaxMb !== null ? Math.round(parsedMaxMb * 1024 * 1024) : null,
        sort_by: sortBy,
        p2p_only: filterP2pOnly ? true : null,
        curator_alias: filterCurator || null,
        limit: pageSize,
        offset: (currentPage - 1) * pageSize,
      });
      if (!mounted || seq !== searchSeq) return;
      searchResult = res;
    } catch (err) {
      if (!mounted || seq !== searchSeq) return;
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      if (mounted && seq === searchSeq) {
        searching = false;
      }
    }
  }


  let lastRefreshNonce = 0;
  let lastResetNonce = 0;
  let lastInputNonce = 0;

  $effect(() => {
    const n = searchRefreshNonce;
    if (n > 0 && n !== lastRefreshNonce) {
      lastRefreshNonce = n;
      untrack(() => void runSearch());
    }
  });

  $effect(() => {
    const n = searchResetNonce;
    if (n > 0 && n !== lastResetNonce) {
      lastResetNonce = n;
      untrack(() => resetPageAndSearch());
    }
  });

  $effect(() => {
    const n = searchInputNonce;
    if (n > 0 && n !== lastInputNonce) {
      lastInputNonce = n;
      untrack(() => scheduleSearch());
    }
  });

  onDestroy(() => {
    mounted = false;
    clearSearchDebounce();
  });
</script>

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
              {#each curators as c, idx (`${idx}:${c.alias}`)}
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

      {#if totalSourceCount === 0 && !offlineSqlitePath}
        <div class="empty-state">
          <h2>{t('discover.empty_title')}</h2>
          <p>{t('discover.empty_body')}</p>
          <div class="action-row" style="justify-content: center; flex-wrap: wrap;">
            <button
              id="enable-starter-catalog-btn"
              class="btn btn-primary"
              disabled={enablingStarter}
              onclick={() => void onenablestarter()}
            >
              {enablingStarter ? t('discover.connecting_starter') : t('discover.connect_starter')}
            </button>
            <button class="btn btn-secondary" onclick={() => (onopensources())}>
              {t('discover.connect_sources_btn')}
            </button>
            <button id="bootstrap-sample-btn" class="btn btn-secondary" onclick={onbootstrapsample}>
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
          {#each enrichedHits as { hit, cached, busy }, idx (`${hit.doc.file_sha256 || hit.doc.work_cluster_id || ''}:${hit.primary_shard_id}:${idx}`)}
            <article class="book-row">
              <div class="book-info">
                <h2 class="book-title">
                  <button
                    type="button"
                    class="book-title-btn"
                    onclick={() => (onopendetail(hit))}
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
                        onclick={() => void ondownloadmirror(hit.doc, mirror, hit.sources ?? [])}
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
                    <button class="btn btn-primary" onclick={() => (onopenbook(cached))}>
                      {t('discover.read_format', { format: cached.format.toUpperCase() })}
                    </button>
                    <button class="btn btn-secondary" onclick={() => (onopendetail(hit))}>
                      {t('discover.details_btn')}
                    </button>
                    <button class="btn btn-secondary" onclick={() => (onopenwifi())}>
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
                      onclick={() => void ondownload(hit.doc, hit.sources ?? [])}
                    >
                      {busy ? t('discover.fetching') : t('discover.one_click_download')}
                    </button>
                    <button class="btn btn-secondary" onclick={() => (onopendetail(hit))}>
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
