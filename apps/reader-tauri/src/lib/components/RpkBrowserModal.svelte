<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import {
    ensurePinnedCodec,
    exportRpkBook,
    importRpkBook,
    inspectRpkPack,
    installCodecArtifact,
    isTauriRuntime,
    pickCodecFile,
    pickExportSavePath,
    pickRpkFile,
  } from '../backend';
  import { formatBytes, shortHash } from '../format';
  import { createTranslator, shortCatalogLanguageName, type UiLocaleCode } from '../i18n';
  import type { CachedBookEntry, RpkBookSummary, RpkPackOverview } from '../types';

  interface Props {
    initialPath?: string;
    refreshNonce?: number;
    locale?: UiLocaleCode;
    onclose: () => void;
    onopenbook: (rpkPath: string, entry: RpkBookSummary) => void;
    onimported: (book: CachedBookEntry) => void;
  }

  let {
    initialPath = '',
    refreshNonce = 0,
    locale = 'en',
    onclose,
    onopenbook,
    onimported,
  }: Props = $props();
  const t = $derived(createTranslator(locale));

  let rpkPath = $state<string>('');
  let overview = $state<RpkPackOverview | null>(null);
  let filterText = $state<string>('');
  let debouncedFilterText = $state<string>('');
  let filterDebounceTimer: ReturnType<typeof setTimeout> | null = null;
  const RPK_PAGE_SIZE = 100;
  let visibleBookCount = $state<number>(RPK_PAGE_SIZE);
  let loading = $state<boolean>(false);
  let busyKey = $state<string | null>(null);
  let installingCodec = $state<boolean>(false);
  let fetchingPinnedCodec = $state<boolean>(false);
  let error = $state<string | null>(null);
  let feedback = $state<string | null>(null);
  let inspectSeq = 0;
  let mounted = true;

  $effect(() => {
    const q = filterText;
    if (filterDebounceTimer) clearTimeout(filterDebounceTimer);
    if (!q.trim()) {
      debouncedFilterText = q;
      return;
    }
    filterDebounceTimer = setTimeout(() => {
      debouncedFilterText = q;
    }, 120);
    return () => {
      if (filterDebounceTimer) clearTimeout(filterDebounceTimer);
    };
  });

  $effect(() => {
    void debouncedFilterText;
    void overview;
    visibleBookCount = RPK_PAGE_SIZE;
  });

  const filteredBooks = $derived.by(() => {
    if (!overview) return [];
    const q = debouncedFilterText.trim().toLowerCase();
    if (!q) return overview.books;
    return overview.books.filter(
      (b) =>
        b.title.toLowerCase().includes(q) ||
        (b.author ?? '').toLowerCase().includes(q) ||
        (b.language ?? '').toLowerCase().includes(q) ||
        b.edition_id.toLowerCase().includes(q)
    );
  });
  const visibleBooks = $derived(filteredBooks.slice(0, visibleBookCount));

  function stageLabel(stage: string): string {
    switch (stage) {
      case 'neural_ans':
        return 'Stage B · NeuralAns (Int8 RWKV)';
      case 'zstd_dict_external':
        return 'Stage A · Pinned ZstdDict';
      case 'zstd_dict_inline':
        return 'Stage A · Inline ZstdDict';
      case 'zstd_solid':
        return 'Solid Zstd';
      default:
        return stage;
    }
  }

  async function runInspect(pathOverride?: string) {
    const target = (pathOverride ?? rpkPath).trim();
    if (!target) return;
    const seq = ++inspectSeq;
    rpkPath = target;
    loading = true;
    error = null;
    feedback = null;
    try {
      const next = await inspectRpkPack(target);
      if (!mounted || seq !== inspectSeq) return;
      overview = next;
    } catch (err) {
      if (!mounted || seq !== inspectSeq) return;
      overview = null;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      if (mounted && seq === inspectSeq) {
        loading = false;
      }
    }
  }

  async function handlePickRpk() {
    try {
      const picked = await pickRpkFile();
      if (!mounted) return;
      if (picked) {
        await runInspect(picked);
      }
    } catch (err) {
      if (!mounted) return;
      error = err instanceof Error ? err.message : String(err);
    }
  }

  async function handleFetchPinnedCodec() {
    const sha = overview?.dict_sha256;
    if (!sha) return;
    const seq = ++inspectSeq;
    fetchingPinnedCodec = true;
    error = null;
    feedback = null;
    try {
      const installed = await ensurePinnedCodec(sha);
      if (!mounted || seq !== inspectSeq) return;
      feedback = `Fetched & verified ${installed.codec_id} (${installed.codec}, ${formatBytes(installed.byte_len)}).`;
      const target = rpkPath.trim();
      if (target) {
        const next = await inspectRpkPack(target);
        if (!mounted || seq !== inspectSeq) return;
        overview = next;
      }
    } catch (err) {
      if (!mounted || seq !== inspectSeq) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      if (mounted) fetchingPinnedCodec = false;
    }
  }

  async function handleInstallCodec() {
    const seq = ++inspectSeq;
    installingCodec = true;
    error = null;
    feedback = null;
    try {
      const picked = await pickCodecFile();
      if (!mounted || !picked || seq !== inspectSeq) return;
      const installed = await installCodecArtifact(picked, overview?.dict_sha256 ?? null);
      if (!mounted || seq !== inspectSeq) return;
      feedback = `Installed ${installed.codec_id} (${installed.codec}, ${formatBytes(installed.byte_len)}).`;
      const target = rpkPath.trim();
      if (target) {
        const next = await inspectRpkPack(target);
        if (!mounted || seq !== inspectSeq) return;
        overview = next;
      }
    } catch (err) {
      if (!mounted || seq !== inspectSeq) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      if (mounted) installingCodec = false;
    }
  }

  async function handleImportToShelf(entry: RpkBookSummary) {
    if (!overview) return;
    const packPath = overview.path;
    const seq = inspectSeq;
    busyKey = `import:${entry.edition_id}`;
    error = null;
    feedback = null;
    try {
      const cached = await importRpkBook(packPath, entry.edition_id);
      if (!mounted) return;
      if (seq === inspectSeq) {
        feedback = `Saved "${cached.title}" (${formatBytes(cached.size_bytes)}) to your library & Wi-Fi Sync shelf.`;
      }
      onimported(cached);
    } catch (err) {
      if (!mounted || seq !== inspectSeq) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      if (mounted && seq === inspectSeq) busyKey = null;
    }
  }

  async function handleExportBook(entry: RpkBookSummary, format: 'epub' | 'html') {
    if (!overview) return;
    const packPath = overview.path;
    const seq = inspectSeq;
    busyKey = `${format}:${entry.edition_id}`;
    error = null;
    feedback = null;
    try {
      const safeStem =
        entry.title
          .replace(/[^a-zA-Z0-9._-]+/g, '_')
          .replace(/^_+|_+$/g, '')
          .slice(0, 64) || 'book';
      let chosenPath: string | null = null;
      if (isTauriRuntime()) {
        chosenPath = await pickExportSavePath(safeStem, format);
        if (!mounted || chosenPath === null || seq !== inspectSeq) return;
      }
      const res = await exportRpkBook(packPath, entry.edition_id, format, chosenPath);
      if (!mounted || seq !== inspectSeq) return;
      feedback = t('modal.reader.exported_to', {
        format: res.format.toUpperCase(),
        size: formatBytes(res.byte_len),
        path: res.output_path,
      });
    } catch (err) {
      if (!mounted || seq !== inspectSeq) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      if (mounted && seq === inspectSeq) busyKey = null;
    }
  }

  function handleKeydown(ev: KeyboardEvent) {
    if (ev.key === 'Escape') {
      onclose();
    }
  }

  let lastInspectedKey = '';

  $effect(() => {
    const target = initialPath.trim();
    const nonce = refreshNonce;
    const effective = target || rpkPath.trim();
    if (!effective) return;
    const key = `${effective}::${nonce}`;
    if (key === lastInspectedKey) return;
    lastInspectedKey = key;
    void runInspect(effective);
  });

  onMount(() => {
    window.addEventListener('keydown', handleKeydown);
  });

  onDestroy(() => {
    mounted = false;
    inspectSeq++;
    if (filterDebounceTimer) clearTimeout(filterDebounceTimer);
    window.removeEventListener('keydown', handleKeydown);
  });
</script>

<div
  class="modal-backdrop"
  role="presentation"
  onclick={(e) => {
    if (e.target === e.currentTarget) onclose();
  }}
>
  <div class="modal-card rpk-modal" role="dialog" aria-modal="true" aria-label={t('rpk.modal_title')}>
    <div class="meter-header" style="margin-bottom: 6px;">
      <div>
        <h2 style="margin: 0 0 4px;">{t('rpk.modal_title')}</h2>
        <p class="panel-sub" style="margin: 0;">{t('rpk.modal_sub')}</p>
      </div>
      <button type="button" class="btn btn-ghost" onclick={onclose}>✕</button>
    </div>

    <form
      class="form-grid"
      style="margin-top: 14px;"
      onsubmit={(e) => {
        e.preventDefault();
        void runInspect();
      }}
    >
      <div class="field" style="grid-column: 1 / -1;">
        <label for="rpk-path-input">{t('rpk.path_label')}</label>
        <div class="action-row">
          <input
            id="rpk-path-input"
            type="text"
            dir="ltr"
            style="flex: 1;"
            placeholder="/path/to/shard.rpk"
            bind:value={rpkPath}
          />
          {#if isTauriRuntime()}
            <button type="button" class="btn btn-secondary" onclick={() => void handlePickRpk()}>
              {t('publish.browse')}
            </button>
          {/if}
          <button type="submit" class="btn btn-primary" disabled={loading || !rpkPath.trim()}>
            {loading ? t('rpk.inspecting') : t('rpk.inspect_btn')}
          </button>
        </div>
      </div>
    </form>

    {#if error}
      <div class="notice notice-error" style="margin-top: 12px;">
        <span>{error}</span>
      </div>
    {/if}

    {#if feedback}
      <div class="notice notice-info" style="margin-top: 12px;">
        <span class="mono" style="font-size: 0.82rem;">{feedback}</span>
      </div>
    {/if}

    {#if overview}
      <div class="publish-section" style="margin-top: 14px;">
        <div class="meter-header" style="margin-bottom: 8px; flex-wrap: wrap; gap: 8px;">
          <div>
            <strong>{overview.shard_name}</strong>
            <div class="meta-line" style="margin-top: 4px;">
              <span class="tag tag-format">{stageLabel(overview.compression_stage)}</span>
              <span class="tag">
                {t('rpk.stats_books', {
                  count: overview.book_count,
                  deltas: overview.delta_book_count,
                })}
              </span>
              <span class="tag">{t('rpk.stats_frames', { count: overview.frame_count })}</span>
              <span class="mono">
                {formatBytes(overview.total_raw_rbk_bytes)} → {formatBytes(overview.final_rpk_bytes)}
              </span>
            </div>
          </div>

          <div class="action-row" style="align-items: center; flex-wrap: wrap;">
            {#if overview.external_codec_installed}
              <span class="tag tag-sage">✓ {t('rpk.codec_ready')}</span>
            {:else}
              <span class="tag tag-amber">⚠ {t('rpk.codec_missing')}</span>
              {#if overview.dict_sha256}
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  disabled={fetchingPinnedCodec || installingCodec}
                  onclick={() => void handleFetchPinnedCodec()}
                >
                  {fetchingPinnedCodec ? t('rpk.fetching_codec') : t('rpk.fetch_pinned_codec')}
                </button>
              {/if}
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                disabled={installingCodec || fetchingPinnedCodec}
                onclick={() => void handleInstallCodec()}
              >
                {t('rpk.install_codec')}
              </button>
            {/if}
          </div>
        </div>

        {#if overview.codec_id || overview.dict_sha256}
          <div class="meta-line" style="font-size: 0.8rem; opacity: 0.8;">
            {#if overview.codec_id}
              <span class="mono">codec: {overview.codec_id}</span>
            {/if}
            {#if overview.dict_sha256}
              <span class="mono">sha256: {shortHash(overview.dict_sha256)}</span>
            {/if}
          </div>
        {/if}
      </div>

      <div class="field" style="margin-top: 12px;">
        <input
          type="text"
          placeholder={t('rpk.filter_placeholder')}
          bind:value={filterText}
        />
      </div>

      <div class="rpk-book-list" style="margin-top: 10px;">
        {#if filteredBooks.length === 0}
          <p class="panel-sub" style="text-align: center; padding: 18px 0;">{t('rpk.empty_filter')}</p>
        {:else}
          {#each visibleBooks as entry (`${entry.index}:${entry.edition_id}`)}
            <article class="book-row">
              <div class="book-info">
                <h3 class="book-title" style="font-size: 0.98rem;">{entry.title}</h3>
                <p class="book-author">{entry.author ?? t('discover.unknown_author')}</p>
                <div class="meta-line">
                  <span class={`tag ${entry.is_delta ? 'tag-amber' : 'tag-sage'}`}>
                    {entry.is_delta ? t('rpk.delta_badge') : t('rpk.base_badge')}
                  </span>
                  {#if entry.language}
                    <span class="tag">{shortCatalogLanguageName(entry.language, locale)}</span>
                  {/if}
                  <span class="mono">
                    {formatBytes(entry.rbk_byte_len)} .rbk
                  </span>
                  <span class="mono" style="opacity: 0.72;">frame #{entry.frame_index}</span>
                </div>
              </div>
              <div class="book-actions">
                <div class="action-row" style="flex-wrap: wrap;">
                  <button
                    type="button"
                    class="btn btn-primary btn-sm"
                    disabled={!overview.external_codec_installed}
                    onclick={() => onopenbook(overview!.path, entry)}
                  >
                    {t('rpk.read_now')}
                  </button>
                  <button
                    type="button"
                    class="btn btn-secondary btn-sm"
                    disabled={!overview.external_codec_installed || busyKey !== null}
                    onclick={() => void handleImportToShelf(entry)}
                  >
                    {t('rpk.save_shelf')}
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-sm"
                    disabled={!overview.external_codec_installed || busyKey !== null}
                    onclick={() => void handleExportBook(entry, 'epub')}
                  >
                    {t('modal.reader.export_epub')}
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-sm"
                    disabled={!overview.external_codec_installed || busyKey !== null}
                    onclick={() => void handleExportBook(entry, 'html')}
                  >
                    {t('modal.reader.export_html')}
                  </button>
                </div>
              </div>
            </article>
          {/each}
          {#if filteredBooks.length > visibleBooks.length}
            <div class="action-row" style="justify-content: center; padding: 12px 0;">
              <span class="mono" style="font-size: 0.82rem; opacity: 0.75;">
                {visibleBooks.length} / {filteredBooks.length}
              </span>
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                onclick={() => (visibleBookCount += RPK_PAGE_SIZE)}
              >
                +{Math.min(RPK_PAGE_SIZE, filteredBooks.length - visibleBooks.length)}
              </button>
            </div>
          {/if}
        {/if}
      </div>
    {/if}
  </div>
</div>
