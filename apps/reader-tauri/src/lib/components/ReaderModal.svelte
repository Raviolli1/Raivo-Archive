<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import * as pdfjsLib from 'pdfjs-dist';
  import pdfWorkerUrl from 'pdfjs-dist/build/pdf.worker.min.mjs?url';
  import {
    deleteBookAnnotation,
    exportBookAnnotations,
    exportBookEpub3,
    exportBookHtml,
    exportRpkBook,
    fetchTier2Asset,
    fetchTier3FacsimilePage,
    getReadingProgress,
    inspectCbzBook,
    isTauriRuntime,
    listBookAnnotations,
    openBookExternal,
    openReadableBook,
    openRpkBook,
    pickExportSavePath,
    readCbzPageBase64,
    readPdfBase64,
    saveBookAnnotation,
    saveReadingProgress,
  } from '../backend';
  import { formatBytes } from '../format';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import { renderMathInChapterHtml } from '../math';
  import {
    HIGHLIGHT_COLORS,
    applyReaderOverlays,
    extractSelectionWithContext,
    searchBookChapters,
  } from '../readerTools';
  import type {
    BookAnnotation,
    CachedBookEntry,
    FetchedFacsimilePage,
    HighlightColor,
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
  type SidebarTab = 'toc' | 'search' | 'notes';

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
  let sidebarTab = $state<SidebarTab>('toc');
  let loading = $state<boolean>(true);
  let error = $state<string | null>(null);
  let externalFeedback = $state<string | null>(null);
  let launchingExternal = $state<boolean>(false);
  let exportingFormat = $state<'epub' | 'html' | 'md' | 'json' | null>(null);
  let exportFeedback = $state<string | null>(null);
  let mediaNotice = $state<string | null>(null);
  let mediaError = $state<string | null>(null);
  const fetchingAssets = new Set<string>();

  // Reflowable book state (RBK, EPUB, FB2, FB2.ZIP, TXT)
  let epub = $state<ParsedEpubBook | null>(null);
  let chapterIndex = $state<number>(0);
  let readerStageEl = $state<HTMLElement | null>(null);
  let proseEl = $state<HTMLElement | null>(null);
  let scrollRatio = $state<number>(0);
  let scrollSaveTimer: ReturnType<typeof setTimeout> | null = null;
  let restoredInitialScroll = false;

  const renderedChapterHtml = $derived(
    epub && epub.chapters[chapterIndex]
      ? renderMathInChapterHtml(epub.chapters[chapterIndex].body_html, {
          copyLabel: t('modal.reader.math_copy_tex'),
        })
      : ''
  );

  // In-book full-text search state
  let inBookSearchQuery = $state<string>('');
  let searchInputEl = $state<HTMLInputElement | null>(null);
  let activeSearchHitIndex = $state<number>(0);
  let pendingScrollToSearch = $state<boolean>(false);

  const inBookSearchResult = $derived(
    epub ? searchBookChapters(epub.chapters, inBookSearchQuery) : null
  );

  const activeSearchOccurrenceInChapter = $derived.by(() => {
    const res = inBookSearchResult;
    if (!res || res.hits.length === 0) return null;
    const hit = res.hits[activeSearchHitIndex];
    if (!hit || hit.chapterIndex !== chapterIndex) return null;
    return hit.occurrenceInChapter;
  });

  // Highlights & annotations state
  let annotations = $state<BookAnnotation[]>([]);
  let notesChapterOnly = $state<boolean>(false);
  let activeAnnotationId = $state<string | null>(null);
  let pendingScrollToAnnotation = $state<boolean>(false);
  let editingAnnotationId = $state<string | null>(null);
  let editingNoteText = $state<string>('');
  let editingColor = $state<HighlightColor>('yellow');
  let savingAnnotation = $state<boolean>(false);

  interface PendingSelectionPopover {
    quote: string;
    prefixContext: string;
    suffixContext: string;
    top: number;
    left: number;
    showNoteInput: boolean;
    color: HighlightColor;
    note: string;
  }
  let selectionPopover = $state<PendingSelectionPopover | null>(null);

  const chapterAnnotations = $derived(
    annotations.filter((a) => a.chapter_index === chapterIndex)
  );
  const visibleNotes = $derived(notesChapterOnly ? chapterAnnotations : annotations);
  const annotationCountsByChapter = $derived.by(() => {
    const map: Record<number, number> = {};
    for (const a of annotations) {
      map[a.chapter_index] = (map[a.chapter_index] ?? 0) + 1;
    }
    return map;
  });

  // Keep saved highlights & live search match overlays synchronized on the rendered chapter DOM
  $effect(() => {
    const el = proseEl;
    const _html = renderedChapterHtml;
    const curAnns = chapterAnnotations;
    const activeAnn = activeAnnotationId;
    const query = inBookSearchQuery;
    const activeOcc = activeSearchOccurrenceInChapter;
    const wantScrollSearch = pendingScrollToSearch;
    const wantScrollAnn = pendingScrollToAnnotation;
    void _html;

    if (!el || mode !== 'reflowable') return;
    const { activeSearchEl, activeAnnotationEl } = applyReaderOverlays(
      el,
      curAnns,
      activeAnn,
      query,
      activeOcc
    );
    if (wantScrollSearch && activeSearchEl) {
      activeSearchEl.scrollIntoView({ behavior: 'smooth', block: 'center' });
      pendingScrollToSearch = false;
    } else if (wantScrollAnn && activeAnnotationEl) {
      activeAnnotationEl.scrollIntoView({ behavior: 'smooth', block: 'center' });
      pendingScrollToAnnotation = false;
    }
  });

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

  function computeCurrentProgressPercent(curScroll: number): number | null {
    if (mode === 'pdf' && pdfTotalPages > 0) {
      return Math.max(0, Math.min(100, (pdfPage / pdfTotalPages) * 100));
    }
    if (mode === 'cbz' && cbz && cbz.page_count > 0) {
      return Math.max(0, Math.min(100, (cbzPage / cbz.page_count) * 100));
    }
    if (mode === 'reflowable' && epub && epub.chapters.length > 0) {
      const clamped = Math.max(0, Math.min(1, curScroll));
      const fraction =
        epub.chapters.length === 1
          ? Math.max(clamped, 0.05)
          : (chapterIndex + clamped) / epub.chapters.length;
      return Math.max(0, Math.min(100, fraction * 100));
    }
    return null;
  }

  async function persistProgress(explicitScroll?: number) {
    try {
      const curScroll = explicitScroll !== undefined ? explicitScroll : scrollRatio;
      const totalChapters = mode === 'reflowable' && epub ? epub.chapters.length : null;
      const totalPages =
        mode === 'pdf' && pdfTotalPages > 0
          ? pdfTotalPages
          : mode === 'cbz' && cbz && cbz.page_count > 0
            ? cbz.page_count
            : null;
      await saveReadingProgress({
        file_sha256: book.file_sha256,
        chapter_index: chapterIndex,
        pdf_page: mode === 'cbz' ? cbzPage : pdfPage,
        scroll_ratio: curScroll,
        total_chapters: totalChapters,
        total_pages: totalPages,
        progress_percent: computeCurrentProgressPercent(curScroll),
        updated_at: Math.floor(Date.now() / 1000),
      });
    } catch {
      // Non-fatal bookmark error
    }
  }

  function handleStageScroll() {
    if (mode !== 'reflowable' || !readerStageEl || !epub) return;
    const maxScroll = Math.max(0, readerStageEl.scrollHeight - readerStageEl.clientHeight);
    const ratio = maxScroll > 0 ? Math.max(0, Math.min(1, readerStageEl.scrollTop / maxScroll)) : 1;
    scrollRatio = ratio;
    if (scrollSaveTimer) clearTimeout(scrollSaveTimer);
    scrollSaveTimer = setTimeout(() => {
      void persistProgress(ratio);
    }, 350);
  }

  async function handleClose() {
    if (scrollSaveTimer) {
      clearTimeout(scrollSaveTimer);
      scrollSaveTimer = null;
    }
    if (mode === 'reflowable' && epub) {
      await persistProgress();
    }
    onclose();
  }

  function toggleSidebarTab(tab: SidebarTab) {
    if (showToc && sidebarTab === tab) {
      showToc = false;
    } else {
      sidebarTab = tab;
      showToc = true;
      if (tab === 'search') {
        setTimeout(() => searchInputEl?.focus(), 20);
      }
    }
  }

  async function jumpToSearchHit(index: number) {
    const res = inBookSearchResult;
    if (!res || res.hits.length === 0) return;
    const wrapped = ((index % res.hits.length) + res.hits.length) % res.hits.length;
    activeSearchHitIndex = wrapped;
    const hit = res.hits[wrapped];
    pendingScrollToSearch = true;
    if (hit.chapterIndex !== chapterIndex) {
      await selectChapter(hit.chapterIndex, false);
    }
  }

  function handleSearchInputChange() {
    activeSearchHitIndex = 0;
    const res = inBookSearchResult;
    if (res && res.hits.length > 0) {
      const sameChIdx = res.hits.findIndex((h) => h.chapterIndex === chapterIndex);
      activeSearchHitIndex = sameChIdx >= 0 ? sameChIdx : 0;
      pendingScrollToSearch = true;
    }
  }

  function handleProseSelectionEnd() {
    if (mode !== 'reflowable' || !proseEl) return;
    const sel = window.getSelection();
    if (!sel) return;
    const extracted = extractSelectionWithContext(proseEl, sel);
    if (!extracted) {
      if (selectionPopover && !selectionPopover.showNoteInput) {
        selectionPopover = null;
      }
      return;
    }
    const top = Math.max(64, extracted.rect.top - 52);
    const left = Math.max(
      140,
      Math.min(window.innerWidth - 180, extracted.rect.left + extracted.rect.width / 2)
    );
    selectionPopover = {
      quote: extracted.quote,
      prefixContext: extracted.prefixContext,
      suffixContext: extracted.suffixContext,
      top,
      left,
      showNoteInput: false,
      color: 'yellow',
      note: '',
    };
  }

  async function commitSelectionHighlight(color: HighlightColor, noteText: string) {
    if (!selectionPopover || !epub || savingAnnotation) return;
    savingAnnotation = true;
    mediaError = null;
    try {
      const ch = epub.chapters[chapterIndex];
      const saved = await saveBookAnnotation({
        file_sha256: book.file_sha256,
        chapter_index: chapterIndex,
        chapter_title: ch?.title ?? `Chapter ${chapterIndex + 1}`,
        quote: selectionPopover.quote,
        prefix_context: selectionPopover.prefixContext,
        suffix_context: selectionPopover.suffixContext,
        color,
        note: noteText,
      });
      annotations = await listBookAnnotations(book.file_sha256);
      activeAnnotationId = saved.id;
      selectionPopover = null;
      window.getSelection()?.removeAllRanges();
      mediaNotice = t('modal.reader.highlight_saved');
    } catch (err) {
      mediaError = err instanceof Error ? err.message : String(err);
    } finally {
      savingAnnotation = false;
    }
  }

  function startEditAnnotation(ann: BookAnnotation) {
    editingAnnotationId = ann.id;
    editingNoteText = ann.note;
    editingColor = ann.color;
  }

  async function saveEditedAnnotation(ann: BookAnnotation) {
    if (savingAnnotation) return;
    savingAnnotation = true;
    mediaError = null;
    try {
      await saveBookAnnotation({
        id: ann.id,
        file_sha256: book.file_sha256,
        chapter_index: ann.chapter_index,
        chapter_title: ann.chapter_title,
        quote: ann.quote,
        prefix_context: ann.prefix_context,
        suffix_context: ann.suffix_context,
        color: editingColor,
        note: editingNoteText,
      });
      annotations = await listBookAnnotations(book.file_sha256);
      editingAnnotationId = null;
      mediaNotice = t('modal.reader.highlight_saved');
    } catch (err) {
      mediaError = err instanceof Error ? err.message : String(err);
    } finally {
      savingAnnotation = false;
    }
  }

  async function removeAnnotation(annId: string) {
    mediaError = null;
    try {
      await deleteBookAnnotation(book.file_sha256, annId);
      annotations = await listBookAnnotations(book.file_sha256);
      if (activeAnnotationId === annId) activeAnnotationId = null;
      if (editingAnnotationId === annId) editingAnnotationId = null;
      mediaNotice = t('modal.reader.highlight_deleted');
    } catch (err) {
      mediaError = err instanceof Error ? err.message : String(err);
    }
  }

  async function jumpToAnnotation(ann: BookAnnotation) {
    activeAnnotationId = ann.id;
    pendingScrollToAnnotation = true;
    if (ann.chapter_index !== chapterIndex) {
      await selectChapter(ann.chapter_index, false);
    }
  }

  async function handleExportNotes(fmt: 'md' | 'json') {
    exportingFormat = fmt;
    exportFeedback = null;
    mediaError = null;
    try {
      const safeStem =
        book.title
          .replace(/[^a-zA-Z0-9._-]+/g, '_')
          .replace(/^_+|_+$/g, '')
          .slice(0, 64) || 'book';
      let chosenPath: string | null = null;
      if (isTauriRuntime()) {
        chosenPath = await pickExportSavePath(`${safeStem}_notes`, fmt);
        if (chosenPath === null) return;
      }
      const res = await exportBookAnnotations(
        book.file_sha256,
        fmt,
        chosenPath,
        book.title,
        book.author ?? null
      );
      if (!isTauriRuntime() && typeof document !== 'undefined') {
        const mime = fmt === 'json' ? 'application/json;charset=utf-8' : 'text/markdown;charset=utf-8';
        const blob = new Blob([res.content], { type: mime });
        const url = URL.createObjectURL(blob);
        const a = document.createElement('a');
        a.href = url;
        a.download = `${safeStem}_notes.${fmt}`;
        document.body.appendChild(a);
        a.click();
        a.remove();
        URL.revokeObjectURL(url);
      }
      exportFeedback = t('modal.reader.notes_exported', {
        count: res.annotation_count,
        size: formatBytes(res.byte_len),
        path: res.output_path,
      });
    } catch (err) {
      mediaError = err instanceof Error ? err.message : String(err);
    } finally {
      exportingFormat = null;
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

  async function selectChapter(idx: number, resetScroll = true) {
    if (!epub) return;
    chapterIndex = Math.max(0, Math.min(idx, epub.chapters.length - 1));
    selectionPopover = null;
    if (resetScroll) {
      scrollRatio = 0;
      if (readerStageEl) readerStageEl.scrollTop = 0;
    }
    await persistProgress(resetScroll ? 0 : scrollRatio);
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
      const copyBtn = target.closest<HTMLButtonElement>('.rbook-math-copy-btn[data-copy-math]');
      if (copyBtn) {
        const block = copyBtn.closest<HTMLElement>('.rbook-math-block[data-math-source]');
        const rawSource = block?.getAttribute('data-math-source');
        if (rawSource) {
          void navigator.clipboard
            ?.writeText(rawSource)
            .then(() => {
              copyBtn.classList.add('is-copied');
              copyBtn.textContent = '✓';
              mediaError = null;
              mediaNotice = t('modal.reader.math_copied');
              setTimeout(() => {
                copyBtn.classList.remove('is-copied');
                copyBtn.textContent = 'TeX';
              }, 1500);
            })
            .catch(() => {});
          return true;
        }
      }
      const hlMark = target.closest<HTMLElement>('mark.rbook-hl[data-annotation-id]');
      if (hlMark) {
        const sel = window.getSelection();
        if (!sel || sel.isCollapsed) {
          const annId = hlMark.getAttribute('data-annotation-id');
          if (annId) {
            activeAnnotationId = annId;
            sidebarTab = 'notes';
            showToc = true;
            return true;
          }
        }
      }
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
      if (ev.target instanceof HTMLButtonElement) return;
      if (ev.key === 'Enter' || ev.key === ' ') {
        if (activateTarget(ev.target)) {
          ev.preventDefault();
        }
      }
    };

    const onSelectionEnd = () => {
      handleProseSelectionEnd();
    };

    const observer = new MutationObserver(decorate);
    observer.observe(node, { childList: true, subtree: true });
    decorate();
    node.addEventListener('click', onClick);
    node.addEventListener('keydown', onKeyDown);
    node.addEventListener('mouseup', onSelectionEnd);
    node.addEventListener('keyup', onSelectionEnd);

    return () => {
      observer.disconnect();
      node.removeEventListener('click', onClick);
      node.removeEventListener('keydown', onKeyDown);
      node.removeEventListener('mouseup', onSelectionEnd);
      node.removeEventListener('keyup', onSelectionEnd);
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
    if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === 'f' && mode === 'reflowable' && epub) {
      ev.preventDefault();
      sidebarTab = 'search';
      showToc = true;
      setTimeout(() => {
        searchInputEl?.focus();
        searchInputEl?.select();
      }, 20);
      return;
    }

    if (ev.key === 'Escape') {
      if (selectionPopover) {
        selectionPopover = null;
        return;
      }
      if (facsimileOpen) {
        closeFacsimileOverlay();
        return;
      }
      void handleClose();
      return;
    }

    const isTyping =
      ev.target instanceof HTMLInputElement ||
      ev.target instanceof HTMLTextAreaElement ||
      (ev.target instanceof HTMLElement && ev.target.isContentEditable);
    if (isTyping || facsimileOpen) return;

    if (ev.key === 'ArrowRight') {
      if (mode === 'pdf' && pdfPage < pdfTotalPages) {
        void renderPdfPage(pdfPage + 1);
      } else if (mode === 'cbz' && cbz && cbzPage < cbz.page_count) {
        void renderCbzPage(cbzPage + 1);
      } else if (mode === 'reflowable' && epub && chapterIndex < epub.chapters.length - 1) {
        void selectChapter(chapterIndex + 1);
      }
    } else if (ev.key === 'ArrowLeft') {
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
      const [saved, savedAnnotations] = await Promise.all([
        getReadingProgress(book.file_sha256),
        listBookAnnotations(book.file_sha256).catch(() => [] as BookAnnotation[]),
      ]);
      annotations = savedAnnotations;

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
        const initialRatio = saved && Number.isFinite(saved.scroll_ratio)
          ? Math.max(0, Math.min(1, saved.scroll_ratio))
          : 0;
        scrollRatio = initialRatio;
        loading = false;
        // Wait one tick for readerStageEl to mount & restore saved scroll ratio cleanly
        await new Promise((r) => setTimeout(r, 20));
        if (readerStageEl && !restoredInitialScroll && initialRatio > 0) {
          const maxScroll = Math.max(0, readerStageEl.scrollHeight - readerStageEl.clientHeight);
          readerStageEl.scrollTop = Math.round(maxScroll * initialRatio);
          restoredInitialScroll = true;
        }
        await persistProgress(initialRatio);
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
    if (scrollSaveTimer) {
      clearTimeout(scrollSaveTimer);
      scrollSaveTimer = null;
      void persistProgress();
    }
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
      <button id="reader-close-btn" class="btn btn-secondary" onclick={() => void handleClose()}>{t('modal.reader.back')}</button>
      {#if mode === 'reflowable' && epub}
        <button
          id="reader-tab-toc-btn"
          class={`btn btn-sm ${showToc && sidebarTab === 'toc' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => toggleSidebarTab('toc')}
        >
          {t('modal.reader.contents')}
        </button>
        <button
          id="reader-tab-search-btn"
          class={`btn btn-sm ${showToc && sidebarTab === 'search' ? 'btn-primary' : 'btn-ghost'}`}
          title="Ctrl+F"
          onclick={() => toggleSidebarTab('search')}
        >
          {t('modal.reader.search_tab')}{#if inBookSearchResult && inBookSearchResult.totalHits > 0} ({inBookSearchResult.totalHits}){/if}
        </button>
        <button
          id="reader-tab-notes-btn"
          class={`btn btn-sm ${showToc && sidebarTab === 'notes' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => toggleSidebarTab('notes')}
        >
          {t('modal.reader.notes_tab')}{#if annotations.length > 0} ({annotations.length}){/if}
        </button>
      {:else if mode === 'cbz' && cbz}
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
      <aside class="reader-toc reader-sidebar" aria-label={t('modal.reader.contents')}>
        <div class="reader-sidebar-tabs" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={sidebarTab === 'toc'}
            class={`reader-sidebar-tab ${sidebarTab === 'toc' ? 'active' : ''}`}
            onclick={() => (sidebarTab = 'toc')}
          >
            {t('modal.reader.contents')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={sidebarTab === 'search'}
            class={`reader-sidebar-tab ${sidebarTab === 'search' ? 'active' : ''}`}
            onclick={() => {
              sidebarTab = 'search';
              setTimeout(() => searchInputEl?.focus(), 20);
            }}
          >
            {t('modal.reader.search_tab')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={sidebarTab === 'notes'}
            class={`reader-sidebar-tab ${sidebarTab === 'notes' ? 'active' : ''}`}
            onclick={() => (sidebarTab = 'notes')}
          >
            {t('modal.reader.notes_tab')}{#if annotations.length > 0} · {annotations.length}{/if}
          </button>
        </div>

        {#if sidebarTab === 'toc'}
          <p class="reader-sidebar-caption">
            {t('modal.reader.chapters', { count: epub.chapters.length })}
          </p>
          {#each epub.chapters as ch (ch.id)}
            <button
              class={`reader-toc-item ${ch.index === chapterIndex ? 'active' : ''}`}
              onclick={() => void selectChapter(ch.index)}
            >
              <span class="reader-toc-label">{ch.title}</span>
              <span class="reader-toc-badges">
                {#if inBookSearchResult?.hitsByChapter[ch.index]}
                  <span class="reader-mini-badge is-search">{inBookSearchResult.hitsByChapter[ch.index]}</span>
                {/if}
                {#if annotationCountsByChapter[ch.index]}
                  <span class="reader-mini-badge is-note">{annotationCountsByChapter[ch.index]}</span>
                {/if}
              </span>
            </button>
          {/each}
        {:else if sidebarTab === 'search'}
          <div class="reader-search-box">
            <input
              id="reader-inbook-search-input"
              bind:this={searchInputEl}
              class="reader-search-input"
              type="search"
              placeholder={t('modal.reader.search_placeholder')}
              bind:value={inBookSearchQuery}
              oninput={handleSearchInputChange}
              onkeydown={(e) => {
                if (e.key === 'Enter' && inBookSearchResult && inBookSearchResult.hits.length > 0) {
                  e.preventDefault();
                  void jumpToSearchHit(e.shiftKey ? activeSearchHitIndex - 1 : activeSearchHitIndex + 1);
                }
              }}
            />
            {#if inBookSearchQuery.trim().length > 0 && inBookSearchResult}
              <div class="reader-search-controls">
                <span class="mono" style="font-size: 0.78rem; opacity: 0.8;">
                  {#if inBookSearchResult.totalHits > 0}
                    {activeSearchHitIndex + 1} / {inBookSearchResult.hits.length} ({t('modal.reader.search_matches', { count: inBookSearchResult.totalHits })})
                  {:else}
                    {t('modal.reader.search_no_matches')}
                  {/if}
                </span>
                {#if inBookSearchResult.hits.length > 0}
                  <div class="action-row" style="gap: 4px;">
                    <button
                      type="button"
                      class="btn btn-ghost btn-sm"
                      title={t('modal.reader.search_prev')}
                      aria-label={t('modal.reader.search_prev')}
                      onclick={() => void jumpToSearchHit(activeSearchHitIndex - 1)}>▲</button
                    >
                    <button
                      type="button"
                      class="btn btn-ghost btn-sm"
                      title={t('modal.reader.search_next')}
                      aria-label={t('modal.reader.search_next')}
                      onclick={() => void jumpToSearchHit(activeSearchHitIndex + 1)}>▼</button
                    >
                  </div>
                {/if}
              </div>
            {/if}
          </div>

          {#if inBookSearchResult && inBookSearchResult.hits.length > 0}
            <div class="reader-search-results">
              {#each inBookSearchResult.hits as hit (hit.globalIndex)}
                <button
                  type="button"
                  class={`reader-search-hit-card ${hit.globalIndex === activeSearchHitIndex ? 'active' : ''}`}
                  onclick={() => void jumpToSearchHit(hit.globalIndex)}
                >
                  <span class="reader-hit-chapter">{hit.chapterTitle}</span>
                  <span class="reader-hit-snippet">
                    {hit.snippetBefore}<mark class="reader-hit-em">{hit.snippetMatch}</mark>{hit.snippetAfter}
                  </span>
                </button>
              {/each}
            </div>
          {/if}
        {:else if sidebarTab === 'notes'}
          <div class="reader-notes-toolbar">
            <div class="reader-notes-scope">
              <button
                type="button"
                class={`btn btn-sm ${!notesChapterOnly ? 'btn-primary' : 'btn-ghost'}`}
                onclick={() => (notesChapterOnly = false)}
              >
                {t('modal.reader.notes_all_chapters')}
              </button>
              <button
                type="button"
                class={`btn btn-sm ${notesChapterOnly ? 'btn-primary' : 'btn-ghost'}`}
                onclick={() => (notesChapterOnly = true)}
              >
                {t('modal.reader.notes_this_chapter')}
              </button>
            </div>
            {#if annotations.length > 0}
              <div class="reader-notes-export-row">
                <button
                  id="reader-export-notes-md"
                  type="button"
                  class="btn btn-secondary btn-sm"
                  disabled={exportingFormat !== null}
                  onclick={() => void handleExportNotes('md')}
                >
                  {t('modal.reader.notes_export_md')}
                </button>
                <button
                  id="reader-export-notes-json"
                  type="button"
                  class="btn btn-ghost btn-sm"
                  disabled={exportingFormat !== null}
                  onclick={() => void handleExportNotes('json')}
                >
                  {t('modal.reader.notes_export_json')}
                </button>
              </div>
            {/if}
          </div>

          {#if visibleNotes.length === 0}
            <p class="reader-notes-empty">{t('modal.reader.notes_empty')}</p>
          {:else}
            <div class="reader-notes-list">
              {#each visibleNotes as ann (ann.id)}
                <div
                  class={`reader-note-card hl-border-${ann.color} ${ann.id === activeAnnotationId ? 'is-active' : ''}`}
                >
                  <button
                    type="button"
                    class="reader-note-jump"
                    onclick={() => void jumpToAnnotation(ann)}
                  >
                    <span class="reader-note-ch">{ann.chapter_title || `Chapter ${ann.chapter_index + 1}`}</span>
                    <span class="reader-note-quote">“{ann.quote}”</span>
                  </button>

                  {#if editingAnnotationId === ann.id}
                    <div class="reader-note-editor">
                      <div class="hl-swatch-row">
                        {#each HIGHLIGHT_COLORS as col (col)}
                          <button
                            type="button"
                            class={`hl-swatch hl-swatch-${col} ${editingColor === col ? 'is-selected' : ''}`}
                            aria-label={col}
                            onclick={() => (editingColor = col)}
                          ></button>
                        {/each}
                      </div>
                      <textarea
                        class="reader-note-textarea"
                        rows="3"
                        placeholder={t('modal.reader.note_placeholder')}
                        bind:value={editingNoteText}
                      ></textarea>
                      <div class="action-row" style="justify-content: flex-end; gap: 6px;">
                        <button
                          type="button"
                          class="btn btn-ghost btn-sm"
                          onclick={() => (editingAnnotationId = null)}
                        >
                          {t('modal.reader.note_cancel')}
                        </button>
                        <button
                          type="button"
                          class="btn btn-primary btn-sm"
                          disabled={savingAnnotation}
                          onclick={() => void saveEditedAnnotation(ann)}
                        >
                          {t('modal.reader.note_save')}
                        </button>
                      </div>
                    </div>
                  {:else}
                    {#if ann.note.trim()}
                      <p class="reader-note-body">{ann.note}</p>
                    {/if}
                    <div class="reader-note-actions">
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm"
                        onclick={() => startEditAnnotation(ann)}
                      >
                        {t('modal.reader.note_edit')}
                      </button>
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm"
                        onclick={() => void removeAnnotation(ann.id)}
                      >
                        {t('modal.reader.note_delete')}
                      </button>
                    </div>
                  {/if}
                </div>
              {/each}
            </div>
          {/if}
        {/if}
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

    <main
      class="reader-stage"
      bind:this={readerStageEl}
      onscroll={handleStageScroll}
    >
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
          bind:this={proseEl}
          {@attach bindInteractiveMedia}
        >
          {@html renderedChapterHtml}
        </article>
      {/if}
    </main>
  </div>

  {#if selectionPopover}
    <div
      class="reader-hl-popover"
      style={`top: ${selectionPopover.top}px; left: ${selectionPopover.left}px;`}
      role="toolbar"
      aria-label={t('modal.reader.notes_tab')}
    >
      {#if !selectionPopover.showNoteInput}
        <div class="hl-swatch-row">
          {#each HIGHLIGHT_COLORS as col (col)}
            <button
              type="button"
              class={`hl-swatch hl-swatch-${col}`}
              aria-label={col}
              disabled={savingAnnotation}
              onclick={() => void commitSelectionHighlight(col, '')}
            ></button>
          {/each}
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => {
              if (selectionPopover) selectionPopover = { ...selectionPopover, showNoteInput: true };
            }}
          >
            {t('modal.reader.highlight_add_note')}
          </button>
          <button
            type="button"
            class="btn btn-ghost btn-sm"
            aria-label={t('modal.reader.note_cancel')}
            onclick={() => (selectionPopover = null)}
          >✕</button>
        </div>
      {:else}
        <div class="reader-hl-popover-note">
          <div class="hl-swatch-row" style="margin-bottom: 6px;">
            {#each HIGHLIGHT_COLORS as col (col)}
              <button
                type="button"
                class={`hl-swatch hl-swatch-${col} ${selectionPopover.color === col ? 'is-selected' : ''}`}
                aria-label={col}
                onclick={() => {
                  if (selectionPopover) selectionPopover = { ...selectionPopover, color: col };
                }}
              ></button>
            {/each}
          </div>
          <textarea
            class="reader-note-textarea"
            rows="3"
            placeholder={t('modal.reader.note_placeholder')}
            bind:value={selectionPopover.note}
          ></textarea>
          <div class="action-row" style="justify-content: flex-end; gap: 6px; margin-top: 6px;">
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              onclick={() => (selectionPopover = null)}
            >
              {t('modal.reader.note_cancel')}
            </button>
            <button
              type="button"
              class="btn btn-primary btn-sm"
              disabled={savingAnnotation}
              onclick={() => {
                if (selectionPopover) {
                  void commitSelectionHighlight(selectionPopover.color, selectionPopover.note);
                }
              }}
            >
              {t('modal.reader.note_save')}
            </button>
          </div>
        </div>
      {/if}
    </div>
  {/if}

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
