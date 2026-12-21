<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import * as pdfjsLib from 'pdfjs-dist';
  import pdfWorkerUrl from 'pdfjs-dist/build/pdf.worker.min.mjs?url';
  import {
    exportBookEpub3,
    exportBookHtml,
    exportRpkBook,
    fetchTier2Asset,
    fetchTier3FacsimilePage,
    getReadingProgress,
    inspectCbzBook,
    isTauriRuntime,
    openBookExternal,
    openReadableBook,
    openRpkBook,
    pickExportSavePath,
    readCbzPageBase64,
    readPdfBase64,
    saveReadingProgress,
  } from '../backend';
  import { formatBytes } from '../format';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import type {
    CachedBookEntry,
    FetchedFacsimilePage,
    ParsedComicBook,
    ParsedEpubBook,
    RpkReaderSource,
  } from '../types';

  pdfjsLib.GlobalWorkerOptions.workerSrc = pdfWorkerUrl;

  interface Props {
    book: CachedBookEntry;
    rpkSource?: RpkReaderSource | null;
    locale?: UiLocaleCode;
    onclose: () => void;
    onopenwifi?: () => void;
  }

  let { book, rpkSource = null, locale = 'en', onclose, onopenwifi }: Props = $props();

  const t = $derived(createTranslator(locale));

  type ReaderTheme = 'paper' | 'sepia' | 'night';
  type ReaderMode = 'reflowable' | 'pdf' | 'cbz' | 'external';

  function detectMode(fmtRaw: string): ReaderMode {
    const fmt = fmtRaw.trim().toLowerCase();
    if (fmt === 'pdf') return 'pdf';
    if (fmt === 'cbz') return 'cbz';
    if (
      fmt === 'rbk' ||
      fmt === 'rbook' ||
      fmt === 'epub' ||
      fmt === 'fb2' ||
      fmt === 'fb2.zip' ||
      fmt === 'txt' ||
      fmt === 'md'
    ) {
      return 'reflowable';
    }
    return 'external';
  }

  const mode = $derived<ReaderMode>(rpkSource ? 'reflowable' : detectMode(book.format));

  let theme = $state<ReaderTheme>('paper');
  let fontSize = $state<number>(18);
  let showToc = $state<boolean>(true);
  let loading = $state<boolean>(true);
  let error = $state<string | null>(null);
  let externalFeedback = $state<string | null>(null);
  let launchingExternal = $state<boolean>(false);
  let exportingFormat = $state<'epub' | 'html' | null>(null);
  let exportFeedback = $state<string | null>(null);
  let mediaNotice = $state<string | null>(null);
  let mediaError = $state<string | null>(null);
  const fetchingAssets = new Set<string>();

  // Reflowable book state (RBK, EPUB, FB2, FB2.ZIP, TXT)
  let epub = $state<ParsedEpubBook | null>(null);
  let chapterIndex = $state<number>(0);

  // Tier 3 original scan facsimile overlay state
  let facsimileOpen = $state<boolean>(false);
  let facsimilePageNum = $state<number>(1);
  let facsimileLoading = $state<boolean>(false);
  let facsimileError = $state<string | null>(null);
  let facsimileData = $state<FetchedFacsimilePage | null>(null);
  let facsimileZoom = $state<number>(100);
  let facsimilePdfDoc: pdfjsLib.PDFDocumentProxy | null = null;
  let facsimilePdfCanvas = $state<HTMLCanvasElement | null>(null);

  // PDF state
  let pdfDoc: pdfjsLib.PDFDocumentProxy | null = null;
  let pdfPage = $state<number>(1);
  let pdfTotalPages = $state<number>(0);
  let pdfScale = $state<number>(1.25);
  let pdfCanvas = $state<HTMLCanvasElement | null>(null);

  // CBZ comic/manga archive state
  let cbz = $state<ParsedComicBook | null>(null);
  let cbzPage = $state<number>(1); // 1-indexed for saved pdf_page parity
  let cbzDataUrl = $state<string | null>(null);
  let cbzZoom = $state<number>(100); // percent width scale (0 = fit viewport)
  let cbzPageLoading = $state<boolean>(false);
  const cbzPageCache = new Map<number, string>();

  async function persistProgress() {
    try {
      await saveReadingProgress({
        file_sha256: book.file_sha256,
        chapter_index: chapterIndex,
        pdf_page: mode === 'cbz' ? cbzPage : pdfPage,
        scroll_ratio: 0,
        updated_at: Math.floor(Date.now() / 1000),
      });
    } catch {
      // Non-fatal bookmark error
    }
  }

  async function renderPdfPage(pageNum: number) {
    if (!pdfDoc || !pdfCanvas) return;
    const clamped = Math.max(1, Math.min(pageNum, pdfTotalPages));
    pdfPage = clamped;
    const page = await pdfDoc.getPage(clamped);
    const viewport = page.getViewport({ scale: pdfScale });
    const ctx = pdfCanvas.getContext('2d');
    if (!ctx) return;
    pdfCanvas.width = viewport.width;
    pdfCanvas.height = viewport.height;
    await page.render({ canvasContext: ctx, viewport }).promise;
    await persistProgress();
  }

  async function loadCbzPageUrl(zeroIdx: number): Promise<string> {
    const cached = cbzPageCache.get(zeroIdx);
    if (cached) return cached;
    const payload = await readCbzPageBase64(book.file_sha256, zeroIdx);
    const url = `data:${payload.mime_type};base64,${payload.data_base64}`;
    // Keep cache bounded to ~12 pages so large manga volumes stay lightweight in RAM
    if (cbzPageCache.size >= 12) {
      const oldestKey = cbzPageCache.keys().next().value;
      if (oldestKey !== undefined) cbzPageCache.delete(oldestKey);
    }
    cbzPageCache.set(zeroIdx, url);
    return url;
  }

  async function renderCbzPage(pageNum: number) {
    if (!cbz || cbz.page_count === 0) return;
    const clamped = Math.max(1, Math.min(pageNum, cbz.page_count));
    cbzPage = clamped;
    const zeroIdx = clamped - 1;
    cbzPageLoading = !cbzPageCache.has(zeroIdx);
    try {
      cbzDataUrl = await loadCbzPageUrl(zeroIdx);
      await persistProgress();
      // Background prefetch next page for instant page turns
      if (zeroIdx + 1 < cbz.page_count && !cbzPageCache.has(zeroIdx + 1)) {
        void loadCbzPageUrl(zeroIdx + 1).catch(() => {});
      }
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      cbzPageLoading = false;
    }
  }

  async function selectChapter(idx: number) {
    if (!epub) return;
    chapterIndex = Math.max(0, Math.min(idx, epub.chapters.length - 1));
    await persistProgress();
  }

  function inlineFetchedAssetIntoHtml(
    html: string,
    sha: string,
    mimeType: string,
    dataBase64: string
  ): string {
    const targetSha = sha.toLowerCase();
    if (!html.toLowerCase().includes(targetSha)) return html;
    const container = document.createElement('div');
    container.innerHTML = html;
    let changed = false;
    const dataUri = `data:${mimeType};base64,${dataBase64}`;

    container.querySelectorAll<HTMLElement>('.rbook-figure-lazy[data-asset-sha256]').forEach((fig) => {
      if ((fig.getAttribute('data-asset-sha256') ?? '').toLowerCase() !== targetSha) return;
      const placeholder = fig.querySelector<HTMLElement>('.rbook-asset-placeholder');
      const alt =
        placeholder?.getAttribute('data-orig-label') ??
        placeholder?.textContent?.trim() ??
        'Tier 2 Figure';
      const img = document.createElement('img');
      img.src = dataUri;
      img.alt = alt;
      fig.classList.remove('rbook-figure-lazy', 'is-fetching');
      fig.removeAttribute('role');
      fig.removeAttribute('tabindex');
      if (placeholder) {
        placeholder.replaceWith(img);
      } else {
        fig.prepend(img);
      }
      changed = true;
    });

    container
      .querySelectorAll<HTMLElement>('.rbook-inline-img-lazy[data-asset-sha256]')
      .forEach((span) => {
        if ((span.getAttribute('data-asset-sha256') ?? '').toLowerCase() !== targetSha) return;
        const alt = (span.getAttribute('data-orig-label') ?? span.textContent ?? '')
          .replace(/^\[|\]$/g, '')
          .trim();
        const img = document.createElement('img');
        img.className = 'rbook-inline-img';
        img.setAttribute('data-asset-sha256', sha);
        img.src = dataUri;
        img.alt = alt || 'image';
        span.replaceWith(img);
        changed = true;
      });

    return changed ? container.innerHTML : html;
  }

  async function handleFetchTier2Asset(sha: string, clickedEl: HTMLElement) {
    const norm = sha.trim().toLowerCase();
    if (!norm || fetchingAssets.has(norm)) return;
    fetchingAssets.add(norm);
    mediaError = null;
    mediaNotice = null;
    clickedEl.classList.add('is-fetching');

    const placeholder = clickedEl.classList.contains('rbook-figure-lazy')
      ? clickedEl.querySelector<HTMLElement>('.rbook-asset-placeholder')
      : clickedEl;
    if (placeholder) {
      if (!placeholder.getAttribute('data-orig-label')) {
        placeholder.setAttribute('data-orig-label', placeholder.textContent ?? '');
      }
      placeholder.textContent = t('modal.reader.fetching_asset');
    }

    try {
      const res = await fetchTier2Asset(
        norm,
        rpkSource ? null : book.file_sha256,
        rpkSource?.rpkPath ?? null,
        rpkSource?.editionId ?? null
      );
      if (epub) {
        epub = {
          ...epub,
          chapters: epub.chapters.map((ch) => ({
            ...ch,
            body_html: inlineFetchedAssetIntoHtml(
              ch.body_html,
              res.sha256,
              res.mime_type,
              res.data_base64
            ),
          })),
        };
      }
      mediaNotice = t('modal.reader.asset_fetched', {
        size: formatBytes(res.byte_len),
        source: res.source_tier,
      });
    } catch (err) {
      if (placeholder) {
        const orig = placeholder.getAttribute('data-orig-label');
        if (orig !== null) placeholder.textContent = orig;
      }
      clickedEl.classList.remove('is-fetching');
      const msg = err instanceof Error ? err.message : String(err);
      mediaError = t('modal.reader.asset_fetch_error', { error: msg });
    } finally {
      fetchingAssets.delete(norm);
    }
  }

  function closeFacsimileOverlay() {
    facsimileOpen = false;
    facsimileLoading = false;
    facsimileError = null;
    facsimileData = null;
    if (facsimilePdfDoc) {
      void facsimilePdfDoc.destroy();
      facsimilePdfDoc = null;
    }
  }

  async function renderFacsimilePdfPage(pageNum: number) {
    if (!facsimilePdfDoc || !facsimilePdfCanvas) return;
    const clamped = Math.max(1, Math.min(pageNum, facsimilePdfDoc.numPages));
    const page = await facsimilePdfDoc.getPage(clamped);
    const viewport = page.getViewport({ scale: (facsimileZoom / 100) * 1.35 });
    const ctx = facsimilePdfCanvas.getContext('2d');
    if (!ctx) return;
    facsimilePdfCanvas.width = viewport.width;
    facsimilePdfCanvas.height = viewport.height;
    await page.render({ canvasContext: ctx, viewport }).promise;
  }

  async function openTier3Facsimile(pageNum: number) {
    if (facsimilePdfDoc) {
      void facsimilePdfDoc.destroy();
      facsimilePdfDoc = null;
    }
    facsimileOpen = true;
    facsimilePageNum = Math.max(1, pageNum);
    facsimileLoading = true;
    facsimileError = null;
    facsimileData = null;
    facsimileZoom = 100;

    try {
      const res = await fetchTier3FacsimilePage(
        rpkSource ? null : book.file_sha256,
        rpkSource?.rpkPath ?? null,
        rpkSource?.editionId ?? null,
        facsimilePageNum
      );
      if (res.kind === 'pdf') {
        const binary = atob(res.data_base64);
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i++) {
          bytes[i] = binary.charCodeAt(i);
        }
        facsimilePdfDoc = await pdfjsLib.getDocument({ data: bytes }).promise;
        facsimileData = res;
        facsimileLoading = false;
        await new Promise((r) => setTimeout(r, 0));
        await renderFacsimilePdfPage(res.page_number);
      } else {
        facsimileData = res;
        facsimileLoading = false;
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      facsimileError = t('modal.reader.facsimile_error', { error: msg });
      facsimileLoading = false;
    }
  }

  function bindInteractiveMedia(node: HTMLElement) {
    const decorate = () => {
      node
        .querySelectorAll<HTMLElement>(
          '.rbook-figure-lazy[data-asset-sha256], .rbook-inline-img-lazy[data-asset-sha256], .rbook-facsimile-banner[data-facsimile-page], .rbook-page-anchor[data-facsimile-page]'
        )
        .forEach((el) => {
          if (!el.hasAttribute('tabindex')) el.setAttribute('tabindex', '0');
          if (!el.hasAttribute('role')) el.setAttribute('role', 'button');
        });
    };

    const activateTarget = (target: EventTarget | null) => {
      if (!(target instanceof HTMLElement)) return false;
      const lazyAsset = target.closest<HTMLElement>(
        '.rbook-figure-lazy[data-asset-sha256], .rbook-inline-img-lazy[data-asset-sha256]'
      );
      if (lazyAsset) {
        const sha = lazyAsset.getAttribute('data-asset-sha256');
        if (sha) {
          void handleFetchTier2Asset(sha, lazyAsset);
          return true;
        }
      }
      const facsimileEl = target.closest<HTMLElement>(
        '.rbook-facsimile-banner[data-facsimile-page], .rbook-page-anchor[data-facsimile-page]'
      );
      if (facsimileEl) {
        const rawPage = facsimileEl.getAttribute('data-facsimile-page');
        const pageNum = Number.parseInt(rawPage ?? '', 10);
        if (Number.isFinite(pageNum) && pageNum >= 1) {
          void openTier3Facsimile(pageNum);
          return true;
        }
      }
      return false;
    };

    const onClick = (ev: MouseEvent) => {
      activateTarget(ev.target);
    };
    const onKeyDown = (ev: KeyboardEvent) => {
      if (ev.key === 'Enter' || ev.key === ' ') {
        if (activateTarget(ev.target)) {
          ev.preventDefault();
        }
      }
    };

    const observer = new MutationObserver(decorate);
    observer.observe(node, { childList: true, subtree: true });
    decorate();
    node.addEventListener('click', onClick);
    node.addEventListener('keydown', onKeyDown);

    return () => {
      observer.disconnect();
      node.removeEventListener('click', onClick);
      node.removeEventListener('keydown', onKeyDown);
    };
  }

  async function handleOpenExternal() {
    launchingExternal = true;
    externalFeedback = null;
    error = null;
    try {
      await openBookExternal(book.file_sha256);
      externalFeedback = t('modal.reader.external_launched');
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      launchingExternal = false;
    }
  }

  async function handleExport(fmt: 'epub' | 'html') {
    exportingFormat = fmt;
    exportFeedback = null;
    error = null;
    try {
      const safeStem = book.title
        .replace(/[^a-zA-Z0-9._-]+/g, '_')
        .replace(/^_+|_+$/g, '')
        .slice(0, 64) || 'book';
      let chosenPath: string | null = null;
      if (isTauriRuntime()) {
        chosenPath = await pickExportSavePath(safeStem, fmt);
        if (chosenPath === null) {
          return;
        }
      }
      const res = rpkSource
        ? await exportRpkBook(rpkSource.rpkPath, rpkSource.editionId, fmt, chosenPath)
        : fmt === 'epub'
          ? await exportBookEpub3(book.file_sha256, chosenPath)
          : await exportBookHtml(book.file_sha256, chosenPath);
      exportFeedback = t('modal.reader.exported_to', {
        format: res.format.toUpperCase(),
        size: formatBytes(res.byte_len),
        path: res.output_path,
      });
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      exportingFormat = null;
    }
  }

  function handleKeydown(ev: KeyboardEvent) {
    if (ev.key === 'Escape') {
      if (facsimileOpen) {
        closeFacsimileOverlay();
        return;
      }
      onclose();
    } else if (ev.key === 'ArrowRight' && !facsimileOpen) {
      if (mode === 'pdf' && pdfPage < pdfTotalPages) {
        void renderPdfPage(pdfPage + 1);
      } else if (mode === 'cbz' && cbz && cbzPage < cbz.page_count) {
        void renderCbzPage(cbzPage + 1);
      } else if (mode === 'reflowable' && epub && chapterIndex < epub.chapters.length - 1) {
        void selectChapter(chapterIndex + 1);
      }
    } else if (ev.key === 'ArrowLeft' && !facsimileOpen) {
      if (mode === 'pdf' && pdfPage > 1) {
        void renderPdfPage(pdfPage - 1);
      } else if (mode === 'cbz' && cbz && cbzPage > 1) {
        void renderCbzPage(cbzPage - 1);
      } else if (mode === 'reflowable' && epub && chapterIndex > 0) {
        void selectChapter(chapterIndex - 1);
      }
    }
  }

  onMount(async () => {
    window.addEventListener('keydown', handleKeydown);
    loading = true;
    error = null;
    try {
      const saved = await getReadingProgress(book.file_sha256);
      if (mode === 'pdf') {
        const b64 = await readPdfBase64(book.file_sha256);
        const binary = atob(b64);
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i++) {
          bytes[i] = binary.charCodeAt(i);
        }
        pdfDoc = await pdfjsLib.getDocument({ data: bytes }).promise;
        pdfTotalPages = pdfDoc.numPages;
        const startPage = saved && saved.pdf_page >= 1 ? saved.pdf_page : 1;
        loading = false;
        // Wait one tick for canvas binding
        await new Promise((r) => setTimeout(r, 0));
        await renderPdfPage(startPage);
      } else if (mode === 'cbz') {
        showToc = false;
        const parsed = await inspectCbzBook(book.file_sha256);
        cbz = parsed;
        const startPage =
          saved && saved.pdf_page >= 1 && saved.pdf_page <= parsed.page_count ? saved.pdf_page : 1;
        loading = false;
        await renderCbzPage(startPage);
      } else if (mode === 'reflowable') {
        const parsed = rpkSource
          ? await openRpkBook(rpkSource.rpkPath, rpkSource.editionId)
          : await openReadableBook(book.file_sha256);
        epub = parsed;
        chapterIndex =
          saved && saved.chapter_index < parsed.chapters.length ? saved.chapter_index : 0;
        loading = false;
      } else {
        loading = false;
      }
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
      loading = false;
    }
  });

  onDestroy(() => {
    window.removeEventListener('keydown', handleKeydown);
    cbzPageCache.clear();
    if (pdfDoc) {
      void pdfDoc.destroy();
      pdfDoc = null;
    }
    if (facsimilePdfDoc) {
      void facsimilePdfDoc.destroy();
      facsimilePdfDoc = null;
    }
  });
</script>

<div class={`reader-overlay theme-${theme}`} role="dialog" aria-label={book.title}>
  <header class="reader-toolbar">
    <div class="action-row" style="align-items: center;">
      <button id="reader-close-btn" class="btn btn-secondary" onclick={onclose}>{t('modal.reader.back')}</button>
      {#if (mode === 'reflowable' && epub) || (mode === 'cbz' && cbz)}
        <button class="btn btn-ghost" onclick={() => (showToc = !showToc)}>
          {showToc ? t('modal.reader.hide_contents') : t('modal.reader.contents')}
        </button>
      {/if}
      <div style="margin-inline-start: 6px;">
        <strong style="font-family: var(--font-serif);">{book.title}</strong>
        <span class="tag tag-format" style="margin-inline-start: 6px;">{rpkSource ? 'rpk → rbk' : book.format}</span>
        {#if book.author}
          <span style="margin-inline-start: 8px; opacity: 0.72; font-size: 0.88rem;">{book.author}</span>
        {/if}
      </div>
    </div>

    <div class="action-row" style="align-items: center;">
      {#if mode === 'pdf'}
        <button
          class="btn btn-ghost"
          onclick={() => {
            pdfScale = Math.max(0.75, +(pdfScale - 0.15).toFixed(2));
            void renderPdfPage(pdfPage);
          }}>A−</button
        >
        <span class="mono">{Math.round(pdfScale * 100)}%</span>
        <button
          class="btn btn-ghost"
          onclick={() => {
            pdfScale = Math.min(2.2, +(pdfScale + 0.15).toFixed(2));
            void renderPdfPage(pdfPage);
          }}>A+</button
        >
      {:else if mode === 'cbz'}
        <button
          class="btn btn-ghost"
          onclick={() => (cbzZoom = cbzZoom === 0 ? 85 : Math.max(50, cbzZoom - 15))}>−</button
        >
        <button class="btn btn-ghost mono" onclick={() => (cbzZoom = cbzZoom === 0 ? 100 : 0)}>
          {cbzZoom === 0 ? t('modal.reader.zoom_fit') : `${cbzZoom}%`}
        </button>
        <button
          class="btn btn-ghost"
          onclick={() => (cbzZoom = cbzZoom === 0 ? 115 : Math.min(200, cbzZoom + 15))}>+</button
        >
        <button
          class={`btn ${theme === 'paper' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'paper')}>{t('modal.reader.paper')}</button
        >
        <button
          class={`btn ${theme === 'night' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'night')}>{t('modal.reader.night')}</button
        >
      {:else if mode === 'reflowable'}
        <button class="btn btn-ghost" onclick={() => (fontSize = Math.max(14, fontSize - 2))}>A−</button>
        <span class="mono">{fontSize}px</span>
        <button class="btn btn-ghost" onclick={() => (fontSize = Math.min(26, fontSize + 2))}>A+</button>
        <button
          class={`btn ${theme === 'paper' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'paper')}>{t('modal.reader.paper')}</button
        >
        <button
          class={`btn ${theme === 'sepia' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'sepia')}>{t('modal.reader.sepia')}</button
        >
        <button
          class={`btn ${theme === 'night' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'night')}>{t('modal.reader.night')}</button
        >
        <button
          id="reader-export-epub-btn"
          class="btn btn-secondary btn-sm"
          disabled={exportingFormat !== null}
          onclick={() => void handleExport('epub')}
        >
          {exportingFormat === 'epub' ? t('modal.reader.exporting') : t('modal.reader.export_epub')}
        </button>
        <button
          id="reader-export-html-btn"
          class="btn btn-ghost btn-sm"
          disabled={exportingFormat !== null}
          onclick={() => void handleExport('html')}
        >
          {exportingFormat === 'html' ? t('modal.reader.exporting') : t('modal.reader.export_html')}
        </button>
      {/if}

      {#if !rpkSource}
        <button
          class="btn btn-ghost"
          disabled={launchingExternal}
          onclick={() => void handleOpenExternal()}
        >
          {t('modal.reader.open_system')}
        </button>
      {/if}
    </div>
  </header>

  {#if exportFeedback}
    <div class="notice notice-info" style="margin: 8px 18px 0; justify-content: space-between;">
      <span class="mono" style="font-size: 0.82rem;">{exportFeedback}</span>
      <button class="btn btn-ghost btn-sm" onclick={() => (exportFeedback = null)}>✕</button>
    </div>
  {/if}

  {#if mediaNotice}
    <div class="notice notice-info" style="margin: 8px 18px 0; justify-content: space-between;">
      <span style="font-size: 0.84rem;">{mediaNotice}</span>
      <button class="btn btn-ghost btn-sm" onclick={() => (mediaNotice = null)}>✕</button>
    </div>
  {/if}

  {#if mediaError}
    <div class="notice notice-error" style="margin: 8px 18px 0; justify-content: space-between;">
      <span style="font-size: 0.84rem;">{mediaError}</span>
      <button class="btn btn-ghost btn-sm" onclick={() => (mediaError = null)}>✕</button>
    </div>
  {/if}

  <div class="reader-body">
    {#if mode === 'reflowable' && epub && showToc}
      <aside class="reader-toc" aria-label={t('modal.reader.contents')}>
        <p style="margin: 0 0 10px; font-size: 0.78rem; text-transform: uppercase; letter-spacing: 0.06em; opacity: 0.7;">
          {t('modal.reader.chapters', { count: epub.chapters.length })}
        </p>
        {#each epub.chapters as ch (ch.id)}
          <button
            class={ch.index === chapterIndex ? 'active' : ''}
            onclick={() => void selectChapter(ch.index)}
          >
            {ch.title}
          </button>
        {/each}
      </aside>
    {:else if mode === 'cbz' && cbz && showToc}
      <aside class="reader-toc" aria-label={t('modal.reader.contents')}>
        <p style="margin: 0 0 10px; font-size: 0.78rem; text-transform: uppercase; letter-spacing: 0.06em; opacity: 0.7;">
          {t('modal.reader.pages_list', { count: cbz.page_count })}
        </p>
        {#each cbz.pages as p (p.index)}
          <button
            class={p.index + 1 === cbzPage ? 'active' : ''}
            onclick={() => void renderCbzPage(p.index + 1)}
          >
            {p.index + 1}. {p.name.split('/').pop() ?? p.name}
          </button>
        {/each}
      </aside>
    {/if}

    <main class="reader-stage">
      {#if loading}
        <p style="text-align: center; opacity: 0.7;">{t('modal.reader.opening')}</p>
      {:else if error}
        <div class="notice notice-error" style="max-width: 600px; margin: 0 auto 16px;">
          <span>{t('modal.reader.render_error', { error })}</span>
        </div>
        <div style="text-align: center;">
          <button class="btn btn-primary" disabled={launchingExternal} onclick={() => void handleOpenExternal()}>
            {t('modal.reader.open_system')}
          </button>
        </div>
      {:else if mode === 'external'}
        <div class="external-format-card">
          <span class="tag tag-format" style="font-size: 0.9rem; margin-bottom: 10px;">
            {book.format.toUpperCase()}
          </span>
          <h2>{t('modal.reader.external_title', { format: book.format.toUpperCase() })}</h2>
          <p>{t('modal.reader.external_body', { format: book.format.toUpperCase() })}</p>
          <p class="mono" style="opacity: 0.75; margin-bottom: 18px;">
            {formatBytes(book.size_bytes)} · sha256:{book.file_sha256.slice(0, 12)}…
          </p>
          {#if externalFeedback}
            <div class="notice notice-info" style="margin-bottom: 14px; justify-content: center;">
              <span>{externalFeedback}</span>
            </div>
          {/if}
          <div class="action-row" style="justify-content: center;">
            <button
              id="reader-open-system-btn"
              class="btn btn-primary"
              disabled={launchingExternal}
              onclick={() => void handleOpenExternal()}
            >
              {t('modal.reader.open_system')}
            </button>
            {#if onopenwifi}
              <button
                class="btn btn-secondary"
                onclick={() => {
                  onclose();
                  onopenwifi?.();
                }}
              >
                {t('modal.reader.send_ereader')}
              </button>
            {/if}
          </div>
        </div>
      {:else if mode === 'pdf'}
        <div class="pdf-canvas-wrap">
          <canvas bind:this={pdfCanvas}></canvas>
        </div>
      {:else if mode === 'cbz'}
        <div class="cbz-stage">
          {#if cbzPageLoading && !cbzDataUrl}
            <p style="opacity: 0.7;">{t('modal.reader.opening')}</p>
          {:else if cbzDataUrl}
            <img
              class={`cbz-page-img ${cbzZoom === 0 ? 'fit' : ''}`}
              style={cbzZoom === 0 ? '' : `width: ${cbzZoom}%;`}
              src={cbzDataUrl}
              alt={`${book.title} — ${cbzPage}`}
            />
          {/if}
        </div>
      {:else if epub && epub.chapters[chapterIndex]}
        <article
          class="epub-prose"
          style={`font-size: ${fontSize}px;`}
          {@attach bindInteractiveMedia}
        >
          {@html epub.chapters[chapterIndex].body_html}
        </article>
      {/if}
    </main>
  </div>

  {#if facsimileOpen}
    <div
      class="facsimile-backdrop"
      role="presentation"
      onclick={(e) => {
        if (e.target === e.currentTarget) closeFacsimileOverlay();
      }}
    >
      <div
        class="facsimile-card"
        role="dialog"
        aria-modal="true"
        aria-label={t('modal.reader.facsimile_title', { page: facsimilePageNum })}
      >
        <div class="facsimile-header">
          <div>
            <strong>
              {t('modal.reader.facsimile_title', {
                page: facsimileData?.print_label ?? facsimilePageNum,
              })}
            </strong>
            {#if facsimileData}
              <div class="meta-line" style="margin-top: 4px;">
                {#if facsimileData.confidence !== null}
                  <span class="tag tag-amber">
                    {t('modal.reader.facsimile_confidence', { confidence: facsimileData.confidence })}
                  </span>
                {/if}
                <span class="tag">{facsimileData.source_tier}</span>
                <span class="mono" style="font-size: 0.78rem;">{formatBytes(facsimileData.byte_len)}</span>
              </div>
            {/if}
          </div>
          <div class="action-row" style="align-items: center;">
            {#if facsimileData}
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onclick={() => {
                  facsimileZoom = Math.max(50, facsimileZoom - 20);
                  if (facsimileData?.kind === 'pdf') {
                    void renderFacsimilePdfPage(facsimileData.page_number);
                  }
                }}>−</button
              >
              <span class="mono" style="font-size: 0.82rem;">{facsimileZoom}%</span>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onclick={() => {
                  facsimileZoom = Math.min(220, facsimileZoom + 20);
                  if (facsimileData?.kind === 'pdf') {
                    void renderFacsimilePdfPage(facsimileData.page_number);
                  }
                }}>+</button
              >
            {/if}
            <button type="button" class="btn btn-secondary btn-sm" onclick={closeFacsimileOverlay}>
              {t('modal.reader.facsimile_close')}
            </button>
          </div>
        </div>

        <div class="facsimile-stage">
          {#if facsimileLoading}
            <p style="opacity: 0.75;">
              {t('modal.reader.fetching_facsimile', { page: facsimilePageNum })}
            </p>
          {:else if facsimileError}
            <div class="notice notice-error" style="max-width: 560px;">
              <span>{facsimileError}</span>
            </div>
          {:else if facsimileData}
            {#if facsimileData.kind === 'pdf'}
              <canvas bind:this={facsimilePdfCanvas}></canvas>
            {:else}
              <img
                style={`width: ${facsimileZoom}%;`}
                src={`data:${facsimileData.mime_type};base64,${facsimileData.data_base64}`}
                alt={t('modal.reader.facsimile_title', {
                  page: facsimileData.print_label ?? facsimileData.page_number,
                })}
              />
            {/if}
          {/if}
        </div>
      </div>
    </div>
  {/if}

  <footer class="reader-footer">
    {#if mode === 'pdf'}
      <button
        class="btn btn-secondary"
        disabled={pdfPage <= 1}
        onclick={() => void renderPdfPage(pdfPage - 1)}>{t('modal.reader.prev_page')}</button
      >
      <span class="mono">{t('modal.reader.page_of', { page: pdfPage, total: pdfTotalPages })}</span>
      <button
        class="btn btn-secondary"
        disabled={pdfPage >= pdfTotalPages}
        onclick={() => void renderPdfPage(pdfPage + 1)}>{t('modal.reader.next_page')}</button
      >
    {:else if mode === 'cbz' && cbz}
      <button
        class="btn btn-secondary"
        disabled={cbzPage <= 1}
        onclick={() => void renderCbzPage(cbzPage - 1)}>{t('modal.reader.prev_page')}</button
      >
      <span class="mono">{t('modal.reader.page_of', { page: cbzPage, total: cbz.page_count })}</span>
      <button
        class="btn btn-secondary"
        disabled={cbzPage >= cbz.page_count}
        onclick={() => void renderCbzPage(cbzPage + 1)}>{t('modal.reader.next_page')}</button
      >
    {:else if mode === 'reflowable' && epub}
      <button
        class="btn btn-secondary"
        disabled={chapterIndex <= 0}
        onclick={() => void selectChapter(chapterIndex - 1)}>{t('modal.reader.prev_chapter')}</button
      >
      <span>
        {epub.chapters[chapterIndex]?.title ?? ''} · {t('modal.reader.chapter_of', { current: chapterIndex + 1, total: epub.chapters.length })}
      </span>
      <button
        class="btn btn-secondary"
        disabled={chapterIndex >= epub.chapters.length - 1}
        onclick={() => void selectChapter(chapterIndex + 1)}>{t('modal.reader.next_chapter')}</button
      >
    {:else}
      <span>{book.title}</span>
      <span class="mono">{book.format.toUpperCase()}</span>
    {/if}
  </footer>
</div>
