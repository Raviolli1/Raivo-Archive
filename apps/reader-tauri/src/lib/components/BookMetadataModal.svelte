<script lang="ts">
  import { updateBookMetadata } from '../backend';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import type { CachedBookEntry, ReadingStatus } from '../types';

  interface Props {
    book: CachedBookEntry;
    availableShelves: string[];
    locale?: UiLocaleCode;
    onclose: () => void;
    onsaved: (updated: CachedBookEntry) => void;
  }

  let { book, availableShelves, locale = 'en', onclose, onsaved }: Props = $props();
  const t = $derived(createTranslator(locale));

  let title = $state('');
  let author = $state('');
  let language = $state('');
  let yearStr = $state('');
  let readingStatus = $state<ReadingStatus>('unread');
  let selectedShelves = $state<string[]>([]);
  let newShelfName = $state('');
  let tagsText = $state('');
  let seriesName = $state('');
  let seriesIndexStr = $state('');
  let isbn13 = $state('');
  let doi = $state('');
  let saving = $state(false);
  let error = $state<string | null>(null);

  $effect(() => {
    title = book.title;
    author = book.author ?? '';
    language = book.language ?? '';
    yearStr = book.year != null ? String(book.year) : '';
    readingStatus = book.reading_status ?? 'unread';
    selectedShelves = [...(book.shelves ?? [])];
    tagsText = (book.tags ?? []).join(', ');
    seriesName = book.series_name ?? '';
    seriesIndexStr = book.series_index != null ? String(book.series_index) : '';
    isbn13 = book.isbn13 ?? '';
    doi = book.doi ?? '';
  });

  const allShelfChoices = $derived.by(() => {
    const seen = new Set<string>();
    const out: string[] = [];
    for (const s of [...availableShelves, ...selectedShelves]) {
      const clean = s.trim();
      if (!clean) continue;
      const key = clean.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      out.push(clean);
    }
    out.sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));
    return out;
  });

  function isShelfSelected(name: string): boolean {
    return selectedShelves.some((s) => s.toLowerCase() === name.toLowerCase());
  }

  function toggleShelf(name: string) {
    if (isShelfSelected(name)) {
      selectedShelves = selectedShelves.filter((s) => s.toLowerCase() !== name.toLowerCase());
    } else {
      selectedShelves = [...selectedShelves, name];
    }
  }

  function handleAddInlineShelf() {
    const clean = newShelfName.trim();
    if (!clean) return;
    if (!isShelfSelected(clean)) {
      selectedShelves = [...selectedShelves, clean];
    }
    newShelfName = '';
  }

  async function handleSubmit(ev: SubmitEvent) {
    ev.preventDefault();
    if (!title.trim()) {
      error = t('modal.meta.title_required');
      return;
    }
    saving = true;
    error = null;
    try {
      const parsedYear = yearStr.trim() ? Number.parseInt(yearStr.trim(), 10) : null;
      const validYear = parsedYear !== null && Number.isFinite(parsedYear) ? parsedYear : null;
      const parsedSeriesIdx = seriesIndexStr.trim()
        ? Number.parseFloat(seriesIndexStr.trim())
        : null;
      const validSeriesIdx =
        parsedSeriesIdx !== null && Number.isFinite(parsedSeriesIdx) ? parsedSeriesIdx : null;
      const parsedTags = tagsText
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean);

      const updated = await updateBookMetadata({
        file_sha256: book.file_sha256,
        title: title.trim(),
        author: author.trim(),
        language: language.trim(),
        year: validYear,
        clear_year: yearStr.trim() === '',
        reading_status: readingStatus,
        shelves: selectedShelves,
        tags: parsedTags,
        series_name: seriesName.trim(),
        series_index: seriesName.trim() ? validSeriesIdx : null,
        clear_series_index: !seriesName.trim() || seriesIndexStr.trim() === '',
        isbn13: isbn13.trim(),
        doi: doi.trim(),
      });
      onsaved(updated);
      onclose();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      saving = false;
    }
  }
</script>

<div
  class="modal-backdrop"
  role="presentation"
  onclick={(e) => {
    if (e.target === e.currentTarget) onclose();
  }}
>
  <div class="modal-card meta-modal-card" role="dialog" aria-modal="true" aria-label={t('modal.meta.title')}>
    <div class="meter-header" style="margin-bottom: 10px;">
      <div>
        <h2 style="margin: 0;">{t('modal.meta.title')}</h2>
        <p class="panel-sub" style="margin: 4px 0 0;">{book.title}</p>
      </div>
      <button type="button" class="btn btn-ghost btn-sm" onclick={onclose}>✕</button>
    </div>

    {#if error}
      <div class="notice notice-error" style="margin-bottom: 12px;">
        <span>{error}</span>
      </div>
    {/if}

    <form class="meta-form" onsubmit={handleSubmit}>
      <div class="form-grid" style="margin-bottom: 10px;">
        <div class="field">
          <label for="meta-title">{t('modal.meta.field_title')}</label>
          <input id="meta-title" type="text" bind:value={title} required />
        </div>
        <div class="field">
          <label for="meta-author">{t('modal.meta.field_author')}</label>
          <input id="meta-author" type="text" bind:value={author} />
        </div>
      </div>

      <div class="form-grid" style="margin-bottom: 10px;">
        <div class="field">
          <label for="meta-status">{t('modal.meta.field_status')}</label>
          <select id="meta-status" bind:value={readingStatus}>
            <option value="unread">{t('library.status_unread')}</option>
            <option value="want_to_read">{t('library.status_want')}</option>
            <option value="reading">{t('library.status_reading')}</option>
            <option value="finished">{t('library.status_finished')}</option>
          </select>
        </div>
        <div class="field">
          <label for="meta-lang">{t('modal.meta.field_language')}</label>
          <input id="meta-lang" type="text" dir="ltr" placeholder="en, es, zh…" bind:value={language} />
        </div>
        <div class="field">
          <label for="meta-year">{t('modal.meta.field_year')}</label>
          <input id="meta-year" type="number" min="1" max="2200" bind:value={yearStr} />
        </div>
      </div>

      <div class="form-grid" style="margin-bottom: 10px;">
        <div class="field">
          <label for="meta-series">{t('modal.meta.field_series')}</label>
          <input id="meta-series" type="text" bind:value={seriesName} />
        </div>
        <div class="field">
          <label for="meta-series-idx">{t('modal.meta.field_series_index')}</label>
          <input id="meta-series-idx" type="number" step="0.5" min="0" bind:value={seriesIndexStr} />
        </div>
      </div>

      <div class="form-grid" style="margin-bottom: 10px;">
        <div class="field">
          <label for="meta-isbn">{t('modal.meta.field_isbn')}</label>
          <input id="meta-isbn" type="text" dir="ltr" bind:value={isbn13} />
        </div>
        <div class="field">
          <label for="meta-doi">{t('modal.meta.field_doi')}</label>
          <input id="meta-doi" type="text" dir="ltr" bind:value={doi} />
        </div>
      </div>

      <div class="field" style="margin-bottom: 12px;">
        <label for="meta-tags">{t('modal.meta.field_tags')}</label>
        <input
          id="meta-tags"
          type="text"
          placeholder={t('modal.meta.tags_placeholder')}
          bind:value={tagsText}
        />
      </div>

      <div class="field" style="margin-bottom: 16px;">
        <span class="field-label-text">{t('modal.meta.field_shelves')}</span>
        {#if allShelfChoices.length > 0}
          <div class="meta-shelf-chips">
            {#each allShelfChoices as shelf (shelf)}
              <label class={`shelf-chip-check ${isShelfSelected(shelf) ? 'is-active' : ''}`}>
                <input
                  type="checkbox"
                  checked={isShelfSelected(shelf)}
                  onchange={() => toggleShelf(shelf)}
                />
                <span>{shelf}</span>
              </label>
            {/each}
          </div>
        {/if}
        <div class="path-input-row" style="margin-top: 8px;">
          <input
            type="text"
            placeholder={t('modal.meta.new_shelf_placeholder')}
            bind:value={newShelfName}
            onkeydown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                handleAddInlineShelf();
              }
            }}
          />
          <button type="button" class="btn btn-secondary btn-sm" onclick={handleAddInlineShelf}>
            {t('library.shelf_add_btn')}
          </button>
        </div>
      </div>

      <div class="action-row" style="justify-content: flex-end; gap: 8px;">
        <button type="button" class="btn btn-ghost" onclick={onclose}>
          {t('modal.meta.cancel')}
        </button>
        <button id="meta-save-btn" type="submit" class="btn btn-primary" disabled={saving}>
          {saving ? t('modal.meta.saving') : t('modal.meta.save')}
        </button>
      </div>
    </form>
  </div>
</div>
