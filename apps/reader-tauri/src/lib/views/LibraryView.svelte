<script lang="ts">
  import {
    bulkImportFolder,
    createLibraryShelf,
    deleteLibraryShelf,
    importLocalBook,
    pickBookFile,
    pickFolderPath,
    renameLibraryShelf,
  } from '../backend';
  import { SUPPORTED_DROP_BADGES } from '../fileIntake';
  import { formatBytes, sourceTierLabel } from '../format';
  import {
    createTranslator,
    formatCatalogLanguage,
    shortCatalogLanguageName,
    type UiLocaleCode,
  } from '../i18n';
  import {
    extractLibraryTaxonomies,
    filterAndSortLibraryBooks,
    groupLibraryBooksBySeries,
    type LibrarySortMode,
  } from '../libraryTools';
  import { isSafeExternalBookFormat } from '../readerPrefs';
  import { computeReadingPercent } from '../readerTools';
  import type {
    AppStatusSnapshot,
    CachedBookEntry,
    ReadingProgress,
    ReadingStatus,
  } from '../types';

  interface Props {
    localBooks: CachedBookEntry[];
    libraryShelves: string[];
    readingProgressMap: Record<string, ReadingProgress>;
    annotationCountMap: Record<string, number>;
    status: AppStatusSnapshot | null;
    enabledNostrNip35Count: number;
    exportingBookSha: string | null;
    publishingBookSha: string | null;
    activeLocale: UiLocaleCode;
    onopenbook: (book: CachedBookEntry) => void;
    onopendetail: (book: CachedBookEntry) => void;
    oneditmeta: (book: CachedBookEntry) => void;
    onexportbook: (book: CachedBookEntry, format: 'epub' | 'html') => void;
    onopenexternal: (book: CachedBookEntry) => void;
    onpublishnostr: (book: CachedBookEntry) => void;
    ontogglepin: (book: CachedBookEntry) => void;
    ondeletebook: (book: CachedBookEntry) => void;
    onopenrpk: (path?: string) => void;
    onopenpaths: (paths: string[]) => Promise<void> | void;
    onbootstrapsample: () => void;
    onopenpublish: (includeLibrary?: boolean) => void;
    onshelveschange: (shelves: string[]) => void;
    onrefresh: () => Promise<void> | void;
    onnotice: (next: { kind: 'info' | 'error'; text: string } | null) => void;
  }

  let {
    localBooks,
    libraryShelves,
    readingProgressMap,
    annotationCountMap,
    status,
    enabledNostrNip35Count,
    exportingBookSha,
    publishingBookSha,
    activeLocale,
    onopenbook,
    onopendetail,
    oneditmeta,
    onexportbook,
    onopenexternal,
    onpublishnostr,
    ontogglepin,
    ondeletebook,
    onopenrpk,
    onopenpaths,
    onbootstrapsample,
    onopenpublish,
    onshelveschange,
    onrefresh,
    onnotice,
  }: Props = $props();

  const t = $derived(createTranslator(activeLocale));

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

  let libSearch = $state<string>('');
  let debouncedLibSearch = $state<string>('');
  let libSearchDebounceTimer: ReturnType<typeof setTimeout> | null = null;
  const LIBRARY_PAGE_SIZE = 120;
  let visibleLibraryCount = $state<number>(LIBRARY_PAGE_SIZE);
  let libStatusFilter = $state<'all' | ReadingStatus>('all');
  let libShelfFilter = $state<string | null>(null);
  let libTagFilter = $state<string | null>(null);
  let libFormatFilter = $state<string | null>(null);
  let libSort = $state<LibrarySortMode>('recent');
  let libGroupBySeries = $state<boolean>(false);
  let newShelfInput = $state<string>('');
  let renamingShelfMode = $state<boolean>(false);
  let renameShelfDraft = $state<string>('');
  let editingMetaBook = $state<CachedBookEntry | null>(null);
  let bulkImportPath = $state<string>('');
  let bulkImportShelf = $state<string>('');
  let bulkImportStatus = $state<'' | ReadingStatus>('');
  let bulkImporting = $state<boolean>(false);

  $effect(() => {
    const q = libSearch;
    if (libSearchDebounceTimer) clearTimeout(libSearchDebounceTimer);
    if (!q.trim()) {
      debouncedLibSearch = q;
      return;
    }
    libSearchDebounceTimer = setTimeout(() => {
      debouncedLibSearch = q;
    }, 120);
    return () => {
      if (libSearchDebounceTimer) clearTimeout(libSearchDebounceTimer);
    };
  });

  $effect(() => {
    void debouncedLibSearch;
    void libStatusFilter;
    void libShelfFilter;
    void libTagFilter;
    void libFormatFilter;
    void libSort;
    void libGroupBySeries;
    visibleLibraryCount = LIBRARY_PAGE_SIZE;
  });

  const libTaxonomies = $derived(extractLibraryTaxonomies(localBooks, libraryShelves));
  const filteredLibraryBooks = $derived(
    filterAndSortLibraryBooks(localBooks, readingProgressMap, {
      search: debouncedLibSearch,
      status: libStatusFilter,
      shelf: libShelfFilter,
      tag: libTagFilter,
      format: libFormatFilter,
      sort: libSort,
      groupBySeries: libGroupBySeries,
    })
  );
  const visibleLibraryBooks = $derived(filteredLibraryBooks.slice(0, visibleLibraryCount));
  const groupedLibraryBooks = $derived(groupLibraryBooksBySeries(visibleLibraryBooks));
  const metaBySha = $derived(
    new Map(localBooksWithMeta.map((item) => [item.book.file_sha256.toLowerCase(), item]))
  );


  // Local import form
  let importPath = $state<string>('');
  let importTitle = $state<string>('');


  const cachePercent = $derived(
    status && status.cache.budget_bytes > 0
      ? Math.min(100, (status.cache.used_bytes / status.cache.budget_bytes) * 100)
      : 0
  );


  function statusBadgeLabel(st: ReadingStatus | undefined): string {
    switch (st) {
      case 'want_to_read':
        return t('library.status_want');
      case 'reading':
        return t('library.status_reading');
      case 'finished':
        return t('library.status_finished');
      case 'unread':
      default:
        return t('library.status_unread');
    }
  }

  function bookProgress(book: CachedBookEntry) {
    return metaBySha.get(book.file_sha256.toLowerCase())?.progress ?? null;
  }

  function bookProgressPct(book: CachedBookEntry): number {
    return metaBySha.get(book.file_sha256.toLowerCase())?.progressPct ?? 0;
  }

  function bookNoteCount(book: CachedBookEntry): number {
    return metaBySha.get(book.file_sha256.toLowerCase())?.noteCount ?? 0;
  }

  function bookReadingStatus(book: CachedBookEntry): ReadingStatus {
    return book.reading_status ?? 'unread';
  }

  async function handleCreateShelf(ev: SubmitEvent) {
    ev.preventDefault();
    const clean = newShelfInput.trim();
    if (!clean) return;
    try {
      onshelveschange(await createLibraryShelf(clean));
      newShelfInput = '';
      libShelfFilter = clean;
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleRenameActiveShelf(ev: SubmitEvent) {
    ev.preventDefault();
    if (!libShelfFilter || !renameShelfDraft.trim()) return;
    try {
      const next = renameShelfDraft.trim();
      onshelveschange(await renameLibraryShelf(libShelfFilter, next));
      await onrefresh();
      libShelfFilter = next;
      renamingShelfMode = false;
      renameShelfDraft = '';
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleDeleteActiveShelf() {
    if (!libShelfFilter) return;
    try {
      onshelveschange(await deleteLibraryShelf(libShelfFilter));
      await onrefresh();
      libShelfFilter = null;
      renamingShelfMode = false;
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handlePickImportBook() {
    try {
      const picked = await pickBookFile();
      if (picked) importPath = picked;
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handlePickBulkFolder() {
    try {
      const picked = await pickFolderPath(t('library.bulk_pick_title'));
      if (picked) bulkImportPath = picked;
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleBulkImport(ev: SubmitEvent) {
    ev.preventDefault();
    const path = bulkImportPath.trim();
    if (!path) return;
    bulkImporting = true;
    onnotice(null);
    try {
      const report = await bulkImportFolder({
        folder_path: path,
        shelf: bulkImportShelf.trim() || null,
        reading_status: bulkImportStatus || null,
      });
      await onrefresh();
      onnotice({
        kind: report.failed > 0 && report.imported === 0 ? 'error' : 'info',
        text: t('library.bulk_done', {
          source: report.source_kind === 'calibre' ? 'Calibre' : t('library.bulk_source_folder'),
          imported: report.imported,
          skipped: report.skipped_existing,
          failed: report.failed,
        }),
      });
      bulkImportPath = '';
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      bulkImporting = false;
    }
  }


  async function handleImportBook(ev: SubmitEvent) {
    ev.preventDefault();
    const trimmed = importPath.trim();
    if (!trimmed) return;
    const lower = trimmed.toLowerCase();
    if (lower.endsWith('.rpk')) {
      onopenrpk(trimmed);
      importPath = '';
      return;
    }
    if (lower.endsWith('.zdict') || lower.endsWith('.rnlm')) {
      importPath = '';
      importTitle = '';
      await onopenpaths([trimmed]);
      return;
    }
    onnotice(null);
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
      await onrefresh();
      onnotice({
        kind: 'info',
        text: `Imported "${added.title}" (${formatBytes(added.size_bytes)}) and promoted to Hot BT v2 cache.`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

</script>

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
                
                onopenrpk();
              }}
            >
              {t('library.browse_rpk')}
            </button>
            <button
              id="library-publish-shard-btn"
              type="button"
              class="btn btn-primary btn-sm"
              onclick={() => onopenpublish(true)}
            >
              {t('publish.open_from_library')}
            </button>
          </div>
        </div>
        <form class="form-grid" style="margin-top: 12px;" onsubmit={handleImportBook}>
          <div class="field">
            <label for="import-path">{t('library.import_path_label')}</label>
            <div class="path-input-row">
              <input
                id="import-path"
                type="text"
                dir="ltr"
                placeholder="/path/to/book.rbk (.rpk, .epub, .pdf, .fb2, .cbz, .zdict, .rnlm)"
                bind:value={importPath}
              />
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                onclick={() => void handlePickImportBook()}
              >
                {t('settings.browse')}
              </button>
            </div>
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

        <form class="bulk-import-row" onsubmit={handleBulkImport}>
          <div class="field" style="flex: 2; min-width: 220px;">
            <label for="bulk-import-path">{t('library.bulk_title')}</label>
            <div class="path-input-row">
              <input
                id="bulk-import-path"
                type="text"
                dir="ltr"
                placeholder={t('library.bulk_placeholder')}
                bind:value={bulkImportPath}
              />
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                onclick={() => void handlePickBulkFolder()}
              >
                {t('settings.browse')}
              </button>
            </div>
          </div>
          <div class="field" style="min-width: 140px;">
            <label for="bulk-import-shelf">{t('library.bulk_shelf_label')}</label>
            <select id="bulk-import-shelf" bind:value={bulkImportShelf}>
              <option value="">{t('library.bulk_none')}</option>
              {#each libTaxonomies.shelves as sh (sh)}
                <option value={sh}>{sh}</option>
              {/each}
            </select>
          </div>
          <div class="field" style="min-width: 140px;">
            <label for="bulk-import-status">{t('modal.meta.field_status')}</label>
            <select id="bulk-import-status" bind:value={bulkImportStatus}>
              <option value="">{t('library.bulk_none')}</option>
              <option value="unread">{t('library.status_unread')}</option>
              <option value="want_to_read">{t('library.status_want')}</option>
              <option value="reading">{t('library.status_reading')}</option>
              <option value="finished">{t('library.status_finished')}</option>
            </select>
          </div>
          <div class="field" style="justify-content: flex-end;">
            <button
              id="bulk-import-btn"
              type="submit"
              class="btn btn-primary btn-sm"
              disabled={bulkImporting || !bulkImportPath.trim()}
            >
              {bulkImporting ? t('library.bulk_importing') : t('library.bulk_import_btn')}
            </button>
          </div>
        </form>
      </section>

      {#if localBooks.length === 0}
        <div class="empty-state">
          <h2>{t('library.empty_title')}</h2>
          <p>{t('library.empty_body')}</p>
          <button class="btn btn-primary" onclick={onbootstrapsample}>
            {t('library.load_sample_btn')}
          </button>
        </div>
      {:else}
        <section class="panel library-controls-panel">
          <div class="library-shelf-bar" role="tablist" aria-label={t('modal.meta.field_shelves')}>
            <button
              type="button"
              class={`shelf-pill ${libShelfFilter === null ? 'active' : ''}`}
              onclick={() => {
                libShelfFilter = null;
                renamingShelfMode = false;
              }}
            >
              {t('library.shelf_all')} ({localBooks.length})
            </button>
            {#each libTaxonomies.shelves as shelf (shelf)}
              <button
                type="button"
                class={`shelf-pill ${libShelfFilter === shelf ? 'active' : ''}`}
                onclick={() => {
                  libShelfFilter = shelf;
                  renamingShelfMode = false;
                  renameShelfDraft = shelf;
                }}
              >
                {shelf}
              </button>
            {/each}
            <form class="shelf-add-form" onsubmit={handleCreateShelf}>
              <input
                type="text"
                class="shelf-add-input"
                placeholder={t('modal.meta.new_shelf_placeholder')}
                bind:value={newShelfInput}
              />
              <button type="submit" class="btn btn-secondary btn-sm">
                {t('library.shelf_add_btn')}
              </button>
            </form>
            {#if libShelfFilter}
              {#if renamingShelfMode}
                <form class="shelf-add-form" onsubmit={handleRenameActiveShelf}>
                  <input type="text" class="shelf-add-input" bind:value={renameShelfDraft} />
                  <button type="submit" class="btn btn-primary btn-sm">{t('modal.meta.save')}</button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-sm"
                    onclick={() => (renamingShelfMode = false)}>{t('modal.meta.cancel')}</button
                  >
                </form>
              {:else}
                <button
                  type="button"
                  class="btn btn-ghost btn-sm"
                  onclick={() => {
                    renameShelfDraft = libShelfFilter ?? '';
                    renamingShelfMode = true;
                  }}
                >
                  {t('library.shelf_rename')}
                </button>
                <button
                  type="button"
                  class="btn btn-danger btn-sm"
                  onclick={() => void handleDeleteActiveShelf()}
                >
                  {t('library.shelf_delete')}
                </button>
              {/if}
            {/if}
          </div>

          <div class="library-filter-bar">
            <input
              id="library-search-input"
              type="search"
              class="library-search-input"
              placeholder={t('library.filter_placeholder')}
              bind:value={libSearch}
            />
            <select aria-label={t('modal.meta.field_status')} bind:value={libStatusFilter}>
              <option value="all">{t('library.status_all')}</option>
              <option value="unread">{t('library.status_unread')} ({libTaxonomies.statusCounts.unread})</option>
              <option value="want_to_read">{t('library.status_want')} ({libTaxonomies.statusCounts.want_to_read})</option>
              <option value="reading">{t('library.status_reading')} ({libTaxonomies.statusCounts.reading})</option>
              <option value="finished">{t('library.status_finished')} ({libTaxonomies.statusCounts.finished})</option>
            </select>
            {#if libTaxonomies.tags.length > 0}
              <select
                aria-label={t('modal.meta.field_tags')}
                value={libTagFilter ?? ''}
                onchange={(e) => (libTagFilter = (e.currentTarget as HTMLSelectElement).value || null)}
              >
                <option value="">{t('library.tag_all')}</option>
                {#each libTaxonomies.tags as tg (tg)}
                  <option value={tg}>#{tg}</option>
                {/each}
              </select>
            {/if}
            <select
              aria-label={t('discover.format')}
              value={libFormatFilter ?? ''}
              onchange={(e) => (libFormatFilter = (e.currentTarget as HTMLSelectElement).value || null)}
            >
              <option value="">{t('library.format_all')}</option>
              {#each libTaxonomies.formats as fmt (fmt)}
                <option value={fmt}>{fmt.toUpperCase()}</option>
              {/each}
            </select>
            <select aria-label={t('library.sort_label')} bind:value={libSort}>
              <option value="recent">{t('library.sort_recent')}</option>
              <option value="title">{t('library.sort_title')}</option>
              <option value="author">{t('library.sort_author')}</option>
              <option value="year_desc">{t('library.sort_year')}</option>
              <option value="progress">{t('library.sort_progress')}</option>
              <option value="size_desc">{t('library.sort_size')}</option>
            </select>
            <label class="facet-toggle" style="cursor: pointer;">
              <input type="checkbox" bind:checked={libGroupBySeries} />
              {t('library.group_series')}
            </label>
          </div>
        </section>

        {#snippet libraryBookCard(book: CachedBookEntry)}
          <article class="book-row">
            <div class="book-info">
              <h2 class="book-title">
                <button
                  type="button"
                  class="book-title-btn"
                  onclick={() => onopendetail(book)}
                >
                  {book.title}
                </button>
              </h2>
              <p class="book-author">{book.author ?? t('discover.unknown_author')}</p>
              <div class="meta-line">
                <span class={`tag tag-status-${bookReadingStatus(book)}`}>{statusBadgeLabel(bookReadingStatus(book))}</span>
                <span class="tag tag-format">{book.format}</span>
                {#if book.series_name}
                  <span class="tag tag-series">
                    {book.series_name}{book.series_index != null ? ` #${book.series_index}` : ''}
                  </span>
                {/if}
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
                {#if bookNoteCount(book) > 0}
                  <span class="tag tag-note">
                    {t('library.notes_count', { count: bookNoteCount(book) })}
                  </span>
                {/if}
                {#each book.shelves ?? [] as sh, idx (`${idx}:${sh}`)}
                  <span class="tag tag-shelf">{sh}</span>
                {/each}
                {#each book.tags ?? [] as tg, idx (`${idx}:${tg}`)}
                  <span class="tag">#{tg}</span>
                {/each}
              </div>
              {#if bookProgress(book) && (bookProgressPct(book) > 0 || (bookProgress(book)?.chapter_index ?? 0) > 0 || (bookProgress(book)?.pdf_page ?? 1) > 1)}
                <div class="library-progress-wrap">
                  <div class="library-progress-meta">
                    <span class={`library-progress-label ${bookProgressPct(book) >= 98 ? 'is-done' : ''}`}>
                      {bookProgressPct(book) >= 98
                        ? t('library.progress_finished')
                        : t('library.progress_pct', { percent: bookProgressPct(book) })}
                    </span>
                    {#if (bookProgress(book)?.total_chapters ?? 0) > 0}
                      <span class="library-progress-pos">
                        {t('library.progress_chapter', {
                          current: Math.min(
                            (bookProgress(book)?.chapter_index ?? 0) + 1,
                            bookProgress(book)?.total_chapters ?? 1
                          ),
                          total: bookProgress(book)?.total_chapters ?? 1,
                        })}
                      </span>
                    {:else if (bookProgress(book)?.total_pages ?? 0) > 0}
                      <span class="library-progress-pos">
                        {t('library.progress_page', {
                          current: Math.min(
                            bookProgress(book)?.pdf_page ?? 1,
                            bookProgress(book)?.total_pages ?? 1
                          ),
                          total: bookProgress(book)?.total_pages ?? 1,
                        })}
                      </span>
                    {/if}
                  </div>
                  <div
                    class="library-progress-track"
                    role="progressbar"
                    aria-valuenow={bookProgressPct(book)}
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-label={bookProgressPct(book) >= 98
                      ? t('library.progress_finished')
                      : t('library.progress_pct', { percent: bookProgressPct(book) })}
                  >
                    <div
                      class={`library-progress-fill ${bookProgressPct(book) >= 98 ? 'is-done' : ''}`}
                      style={`width: ${Math.max(4, Math.min(100, bookProgressPct(book)))}%;`}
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
                    onopenbook(book);
                  }}
                >
                  {t('library.open_reader')}
                </button>
                <button
                  type="button"
                  class="btn btn-secondary"
                  onclick={() => (oneditmeta(book))}
                >
                  {t('library.edit_details')}
                </button>
                {#if book.format.toLowerCase() === 'rbk' || book.format.toLowerCase() === 'rbook'}
                  <button
                    type="button"
                    class="btn btn-secondary"
                    disabled={exportingBookSha === book.file_sha256}
                    onclick={() => void onexportbook(book, 'epub')}
                  >
                    {t('modal.reader.export_epub')}
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost"
                    disabled={exportingBookSha === book.file_sha256}
                    onclick={() => void onexportbook(book, 'html')}
                  >
                    {t('modal.reader.export_html')}
                  </button>
                {/if}
                {#if isSafeExternalBookFormat(book.format)}
                  <button
                    type="button"
                    class="btn btn-secondary"
                    onclick={() => void onopenexternal(book)}
                  >
                    {t('library.open_system')}
                  </button>
                {/if}
                {#if book.v2_infohash && enabledNostrNip35Count > 0}
                  <button
                    type="button"
                    class="btn btn-secondary"
                    disabled={publishingBookSha === book.file_sha256}
                    onclick={() => void onpublishnostr(book)}
                  >
                    {publishingBookSha === book.file_sha256 ? t('library.sharing') : t('library.share_nip35')}
                  </button>
                {/if}
                <button class="btn btn-secondary" onclick={() => void ontogglepin(book)}>
                  {book.pinned_by_user ? t('library.unpin') : t('library.pin')}
                </button>
                <button class="btn btn-danger" onclick={() => void ondeletebook(book)}>
                  {t('library.remove')}
                </button>
              </div>
            </div>
          </article>
        {/snippet}

        {#if filteredLibraryBooks.length === 0}
          <div class="empty-state">
            <p>{t('library.no_matches')}</p>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => {
                libSearch = '';
                libStatusFilter = 'all';
                libShelfFilter = null;
                libTagFilter = null;
                libFormatFilter = null;
              }}
            >
              {t('library.clear_filters')}
            </button>
          </div>
        {:else if libGroupBySeries}
          {#each groupedLibraryBooks.seriesGroups as group (group.seriesName)}
            <section class="series-group">
              <div class="series-group-header">
                <h3>{group.seriesName}</h3>
                <span class="tag tag-series">{group.books.length}</span>
              </div>
              <div class="book-list">
                {#each group.books as book (book.file_sha256)}
                  {@render libraryBookCard(book)}
                {/each}
              </div>
            </section>
          {/each}
          {#if groupedLibraryBooks.standalone.length > 0}
            <section class="series-group">
              <div class="series-group-header">
                <h3>{t('library.standalone_books')}</h3>
                <span class="tag">{groupedLibraryBooks.standalone.length}</span>
              </div>
              <div class="book-list">
                {#each groupedLibraryBooks.standalone as book (book.file_sha256)}
                  {@render libraryBookCard(book)}
                {/each}
              </div>
            </section>
          {/if}
        {:else}
          <div class="book-list">
            {#each visibleLibraryBooks as book (book.file_sha256)}
              {@render libraryBookCard(book)}
            {/each}
          </div>
        {/if}
        {#if filteredLibraryBooks.length > visibleLibraryBooks.length}
          <div class="action-row" style="justify-content: center; padding: 14px 0;">
            <span class="mono" style="font-size: 0.82rem; opacity: 0.75;">
              {visibleLibraryBooks.length} / {filteredLibraryBooks.length}
            </span>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => (visibleLibraryCount += LIBRARY_PAGE_SIZE)}
            >
              +{Math.min(LIBRARY_PAGE_SIZE, filteredLibraryBooks.length - visibleLibraryBooks.length)}
            </button>
          </div>
        {/if}
      {/if}
