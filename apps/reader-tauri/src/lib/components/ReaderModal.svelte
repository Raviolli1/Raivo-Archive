<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import type { PDFDocumentProxy } from 'pdfjs-dist';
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
  import { formatBytes, triggerBlobDownload } from '../format';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import { renderMathInChapterHtml } from '../math';
  import {
    detectReaderMode,
    isSafeExternalBookFormat,
    loadReaderPrefs,
    saveReaderPrefs,
    type ColumnWidth,
    type FontPreset,
    type PersistedReaderPrefs,
    type ReaderMode,
    type ReaderTheme,
  } from '../readerPrefs';
  import {
    extractPdfPagePlainText,
    normalizeSelectionRects,
    searchPdfPages,
    type PdfPageText,
  } from '../pdfTools';
  import {
    HIGHLIGHT_COLORS,
    applyReaderOverlays,
    extractPlainTextFromChapterHtml,
    extractSelectionWithContext,
    searchBookChapters,
  } from '../readerTools';
  import {
    ReaderTtsController,
    splitTextIntoSentences,
    type SpeechVoiceLike,
    type TtsStateSnapshot,
  } from '../tts';
  import type {
    BookAnnotation,
    CachedBookEntry,
    FetchedFacsimilePage,
    HighlightColor,
    ParsedComicBook,
    ParsedEpubBook,
    PdfHighlightRect,
    RpkReaderSource,
  } from '../types';

  type PdfJsModule = typeof import('pdfjs-dist');
  let pdfjsModulePromise: Promise<PdfJsModule> | null = null;

  async function getPdfJs(): Promise<PdfJsModule> {
    if (!pdfjsModulePromise) {
      pdfjsModulePromise = import('pdfjs-dist')
        .then((mod) => {
          mod.GlobalWorkerOptions.workerSrc = pdfWorkerUrl;
          return mod;
        })
        .catch((err) => {
          pdfjsModulePromise = null;
          throw err;
        });
    }
    return pdfjsModulePromise;
  }

  interface Props {
    book: CachedBookEntry;
    rpkSource?: RpkReaderSource | null;
    locale?: UiLocaleCode;
    onclose: () => void;
    onopenwifi?: () => void;
  }

  let { book, rpkSource = null, locale = 'en', onclose, onopenwifi }: Props = $props();

  const t = $derived(createTranslator(locale));

  type SidebarTab = 'toc' | 'search' | 'notes';

  const initialPrefs = loadReaderPrefs();
  const mode = $derived<ReaderMode>(rpkSource ? 'reflowable' : detectReaderMode(book.format));
  const canOpenExternal = $derived<boolean>(!rpkSource && isSafeExternalBookFormat(book.format));

  let theme = $state<ReaderTheme>(initialPrefs.theme);
  let fontSize = $state<number>(initialPrefs.fontSize);
  let fontPreset = $state<FontPreset>(initialPrefs.fontPreset);
  let lineHeight = $state<number>(initialPrefs.lineHeight);
  let columnWidth = $state<ColumnWidth>(initialPrefs.columnWidth);
  let spreadMode = $state<boolean>(initialPrefs.spreadMode);
  let showPrefsPopover = $state<boolean>(false);
  let showShortcutsModal = $state<boolean>(false);

  $effect(() => {
    const payload: PersistedReaderPrefs = {
      theme,
      fontSize,
      fontPreset,
      lineHeight,
      columnWidth,
      spreadMode,
    };
    saveReaderPrefs(payload);
  });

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
  let mounted = true;
  let loadedBookSha: string | null = null;

  const renderedChapterHtml = $derived(
    epub && epub.chapters[chapterIndex]
      ? renderMathInChapterHtml(epub.chapters[chapterIndex].body_html, {
          copyLabel: t('modal.reader.math_copy_tex'),
        })
      : ''
  );

  // In-book full-text search state (reflowable & PDF)
  let inBookSearchQuery = $state<string>('');
  let debouncedInBookQuery = $state<string>('');
  let inBookSearchDebounceTimer: ReturnType<typeof setTimeout> | null = null;
  let searchInputEl = $state<HTMLInputElement | null>(null);
  let activeSearchHitIndex = $state<number>(0);
  let pendingScrollToSearch = $state<boolean>(false);

  $effect(() => {
    const q = inBookSearchQuery;
    if (inBookSearchDebounceTimer) {
      clearTimeout(inBookSearchDebounceTimer);
      inBookSearchDebounceTimer = null;
    }
    if (!q.trim()) {
      debouncedInBookQuery = q;
      return;
    }
    inBookSearchDebounceTimer = setTimeout(() => {
      inBookSearchDebounceTimer = null;
      debouncedInBookQuery = q;
    }, 160);
    return () => {
      if (inBookSearchDebounceTimer) {
        clearTimeout(inBookSearchDebounceTimer);
        inBookSearchDebounceTimer = null;
      }
    };
  });

  const inBookSearchResult = $derived(
    mode === 'reflowable' && epub ? searchBookChapters(epub.chapters, debouncedInBookQuery) : null
  );

  // PDF text indexing & search
  let pdfIndexedPages = $state<PdfPageText[]>([]);
  let pdfIndexedCount = $state<number>(0);
  let pdfIndexing = $state<boolean>(false);
  let pdfIndexCancelled = false;
  let pdfIndexStarted = false;

  const pdfSearchResult = $derived(
    mode === 'pdf' && debouncedInBookQuery.trim().length > 0
      ? searchPdfPages(pdfIndexedPages, debouncedInBookQuery)
      : null
  );

  const activeSearchOccurrenceInChapter = $derived.by(() => {
    const res = inBookSearchResult;
    if (!res || res.hits.length === 0) return null;
    const hit = res.hits[activeSearchHitIndex];
    if (!hit || hit.chapterIndex !== chapterIndex) return null;
    return hit.occurrenceInChapter;
  });

  // Highlights & annotations state (shared across reflowable + PDF)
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
    pageNumber?: number | null;
    pdfRects?: PdfHighlightRect[];
  }
  let selectionPopover = $state<PendingSelectionPopover | null>(null);

  const chapterAnnotations = $derived(
    mode === 'pdf'
      ? annotations.filter(
          (a) =>
            a.page_number === pdfPage ||
            (spreadMode && a.page_number === pdfPage + 1)
        )
      : annotations.filter((a) => a.chapter_index === chapterIndex)
  );
  const visibleNotes = $derived(notesChapterOnly ? chapterAnnotations : annotations);
  const annotationCountsByChapter = $derived.by(() => {
    const map: Record<number, number> = {};
    for (const a of annotations) {
      map[a.chapter_index] = (map[a.chapter_index] ?? 0) + 1;
    }
    return map;
  });
  const annotationCountsByPdfPage = $derived.by(() => {
    const map: Record<number, number> = {};
    for (const a of annotations) {
      if (a.page_number && a.page_number >= 1) {
        map[a.page_number] = (map[a.page_number] ?? 0) + 1;
      }
    }
    return map;
  });

  function pdfAnnotationsForPage(pageNum: number): BookAnnotation[] {
    return annotations.filter(
      (a) => a.page_number === pageNum && Array.isArray(a.pdf_rects) && a.pdf_rects.length > 0
    );
  }

  // Keep saved highlights & live search match overlays synchronized on rendered chapter DOM
  $effect(() => {
    const el = proseEl;
    const _html = renderedChapterHtml;
    const curAnns = chapterAnnotations;
    const activeAnn = activeAnnotationId;
    const query = debouncedInBookQuery;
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

  // Offline Read-Aloud TTS state
  let showTtsBar = $state<boolean>(false);
  let ttsVoices = $state<SpeechVoiceLike[]>([]);
  let ttsState = $state<TtsStateSnapshot>({
    supported: false,
    status: 'idle',
    sentenceIndex: 0,
    totalSentences: 0,
    currentSentence: '',
    rate: 1.0,
    voiceURI: null,
  });
  let ttsController: ReaderTtsController | null = null;

  function refreshTtsVoices() {
    if (!ttsController) return;
    ttsVoices = ttsController.getVoices();
  }

  async function extractCurrentReadableTextForTts(): Promise<string> {
    if (mode === 'reflowable' && epub && epub.chapters[chapterIndex]) {
      return extractPlainTextFromChapterHtml(epub.chapters[chapterIndex].body_html);
    }
    if (mode === 'pdf' && pdfDoc) {
      const cached = pdfIndexedPages.find((p) => p.pageNumber === pdfPage);
      if (cached && cached.text.trim()) return cached.text;
      try {
        const page = await pdfDoc.getPage(pdfPage);
        const content = await page.getTextContent();
        return extractPdfPagePlainText(
          content.items as ReadonlyArray<{ str?: string; hasEOL?: boolean }>
        );
      } catch {
        return '';
      }
    }
    return '';
  }

  async function toggleTtsPlay() {
    if (!ttsController || !ttsController.supported) return;
    if (ttsState.status === 'playing') {
      ttsController.pause();
      return;
    }
    if (ttsState.status === 'paused') {
      ttsController.resume();
      return;
    }
    const text = await extractCurrentReadableTextForTts();
    if (!mounted || !ttsController) return;
    const sentences = splitTextIntoSentences(text);
    if (sentences.length === 0) {
      mediaNotice = t('modal.reader.tts_empty');
      return;
    }
    refreshTtsVoices();
    ttsController.play(sentences, 0, book.language ?? locale);
  }

  // Tier 3 original scan facsimile overlay state
  let facsimileOpen = $state<boolean>(false);
  let facsimilePageNum = $state<number>(1);
  let facsimileLoading = $state<boolean>(false);
  let facsimileError = $state<string | null>(null);
  let facsimileData = $state<FetchedFacsimilePage | null>(null);
  let facsimileZoom = $state<number>(100);
  let facsimileLoadingTask: { destroy?: () => Promise<void> | void } | null = null;
  let facsimileRenderTask: { cancel?: () => void; promise?: Promise<unknown> } | null = null;
  let facsimilePdfDoc: PDFDocumentProxy | null = null;
  let facsimilePdfCanvas = $state<HTMLCanvasElement | null>(null);
  let facsimileReqSeq = 0;
  let facsimileRenderGen = 0;

  // PDF state (supports single and 2-page spread with pdfjs-dist v4 TextLayer)
  let pdfLoadingTask: { destroy?: () => Promise<void> | void } | null = null;
  let pdfDoc: PDFDocumentProxy | null = null;
  let pdfRenderGen = 0;
  let pdfPage = $state<number>(1);
  let pdfTotalPages = $state<number>(0);
  let pdfScale = $state<number>(1.25);
  let pdfCanvas1 = $state<HTMLCanvasElement | null>(null);
  let pdfCanvas2 = $state<HTMLCanvasElement | null>(null);
  let pdfTextLayer1 = $state<HTMLDivElement | null>(null);
  let pdfTextLayer2 = $state<HTMLDivElement | null>(null);
  let pdfStack1 = $state<HTMLDivElement | null>(null);
  let pdfStack2 = $state<HTMLDivElement | null>(null);
  let pdfRenderTasks: Array<{ cancel?: () => void; promise?: Promise<unknown> } | null> = [null, null];
  let pdfTextLayerInstances: Array<{ cancel?: () => void } | null> = [null, null];

  // CBZ comic/manga archive state (single and 2-page spread)
  let cbz = $state<ParsedComicBook | null>(null);
  let cbzPage = $state<number>(1);
  let cbzDataUrl = $state<string | null>(null);
  let cbzDataUrl2 = $state<string | null>(null);
  let cbzZoom = $state<number>(100);
  let cbzPageLoading = $state<boolean>(false);
  let cbzRenderSeq = 0;
  const cbzPageCache = new Map<number, string>();

  function computeCurrentProgressPercent(curScroll: number): number | null {
    if (mode === 'pdf' && pdfTotalPages > 0) {
      const furthest = spreadMode ? Math.min(pdfTotalPages, pdfPage + 1) : pdfPage;
      return Math.max(0, Math.min(100, (furthest / pdfTotalPages) * 100));
    }
    if (mode === 'cbz' && cbz && cbz.page_count > 0) {
      const furthest = spreadMode ? Math.min(cbz.page_count, cbzPage + 1) : cbzPage;
      return Math.max(0, Math.min(100, (furthest / cbz.page_count) * 100));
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

  async function persistProgress(explicitScroll?: number, targetShaOverride?: string) {
    const targetSha = targetShaOverride ?? loadedBookSha;
    if (!targetSha || loading || error) return;
    if (!mounted && targetShaOverride === undefined) return;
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
        file_sha256: targetSha,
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
    pdfIndexCancelled = true;
    ttsController?.stop();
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
        if (mode === 'pdf' && !pdfIndexStarted) {
          void indexAllPdfPages();
        }
        setTimeout(() => searchInputEl?.focus(), 20);
      }
    }
  }

  async function jumpToSearchHit(index: number) {
    if (mode === 'pdf') {
      const res = pdfSearchResult;
      if (!res || res.hits.length === 0) return;
      const wrapped = ((index % res.hits.length) + res.hits.length) % res.hits.length;
      activeSearchHitIndex = wrapped;
      const hit = res.hits[wrapped];
      if (hit && hit.pageNumber !== pdfPage) {
        await renderPdfPage(hit.pageNumber);
      }
      return;
    }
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
    if (mode === 'pdf') {
      if (!pdfIndexStarted) void indexAllPdfPages();
      const res = pdfSearchResult;
      if (res && res.hits.length > 0) {
        const samePageIdx = res.hits.findIndex((h) => h.pageNumber === pdfPage);
        activeSearchHitIndex = samePageIdx >= 0 ? samePageIdx : 0;
      }
      return;
    }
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
      pageNumber: null,
      pdfRects: [],
    };
  }

  function fontPresetLabel(preset: FontPreset): string {
    switch (preset) {
      case 'sans':
        return t('modal.reader.font_sans');
      case 'dyslexic':
        return t('modal.reader.font_dyslexic');
      case 'cjk':
        return t('modal.reader.font_cjk');
      case 'mono':
        return t('modal.reader.font_mono');
      case 'serif':
      default:
        return t('modal.reader.font_serif');
    }
  }

  function columnWidthLabel(cw: ColumnWidth): string {
    switch (cw) {
      case 'narrow':
        return t('modal.reader.width_narrow');
      case 'wide':
        return t('modal.reader.width_wide');
      case 'medium':
      default:
        return t('modal.reader.width_medium');
    }
  }

  function handlePdfSelectionEnd(pageNum: number, stackEl: HTMLElement | null, ev?: MouseEvent) {
    if (mode !== 'pdf' || !stackEl) return;
    const sel = window.getSelection();
    if (!sel || sel.isCollapsed || sel.rangeCount === 0) {
      if (selectionPopover && !selectionPopover.showNoteInput) {
        selectionPopover = null;
      }
      if (ev) {
        const rect = stackEl.getBoundingClientRect();
        if (rect.width > 0 && rect.height > 0) {
          const nx = (ev.clientX - rect.left) / rect.width;
          const ny = (ev.clientY - rect.top) / rect.height;
          const hit = pdfAnnotationsForPage(pageNum).find((ann) =>
            (ann.pdf_rects ?? []).some(
              (r) => nx >= r.x && nx <= r.x + r.width && ny >= r.y && ny <= r.y + r.height
            )
          );
          if (hit) {
            activeAnnotationId = hit.id;
            sidebarTab = 'notes';
            showToc = true;
          }
        }
      }
      return;
    }
    const range = sel.getRangeAt(0);
    if (!stackEl.contains(range.commonAncestorContainer)) return;
    const quote = sel.toString().replace(/\s+/g, ' ').trim();
    if (quote.length < 2) return;

    const stackRect = stackEl.getBoundingClientRect();
    const clientRects = [...range.getClientRects()];
    const pdfRects = normalizeSelectionRects(clientRects, stackRect);
    if (pdfRects.length === 0) return;

    const anchorRect = range.getBoundingClientRect();
    const top = Math.max(64, anchorRect.top - 52);
    const left = Math.max(
      140,
      Math.min(window.innerWidth - 180, anchorRect.left + anchorRect.width / 2)
    );
    selectionPopover = {
      quote,
      prefixContext: '',
      suffixContext: '',
      top,
      left,
      showNoteInput: false,
      color: 'yellow',
      note: '',
      pageNumber: pageNum,
      pdfRects,
    };
  }

  async function commitSelectionHighlight(color: HighlightColor, noteText: string) {
    const targetSha = loadedBookSha;
    if (!mounted || !targetSha || !selectionPopover || savingAnnotation) return;
    const isPdfSel = mode === 'pdf' && selectionPopover.pageNumber != null;
    if (!isPdfSel && !epub) return;
    savingAnnotation = true;
    mediaError = null;
    try {
      const saved = isPdfSel
        ? await saveBookAnnotation({
            file_sha256: targetSha,
            chapter_index: 0,
            chapter_title: t('modal.reader.page_label', {
              page: selectionPopover.pageNumber ?? pdfPage,
            }),
            quote: selectionPopover.quote,
            prefix_context: '',
            suffix_context: '',
            color,
            note: noteText,
            page_number: selectionPopover.pageNumber ?? pdfPage,
            pdf_rects: selectionPopover.pdfRects ?? [],
          })
        : await saveBookAnnotation({
            file_sha256: targetSha,
            chapter_index: chapterIndex,
            chapter_title: epub?.chapters[chapterIndex]?.title ?? `Chapter ${chapterIndex + 1}`,
            quote: selectionPopover.quote,
            prefix_context: selectionPopover.prefixContext,
            suffix_context: selectionPopover.suffixContext,
            color,
            note: noteText,
            page_number: null,
            pdf_rects: [],
          });
      const updated = await listBookAnnotations(targetSha);
      if (!mounted) return;
      annotations = updated;
      activeAnnotationId = saved.id;
      selectionPopover = null;
      window.getSelection()?.removeAllRanges();
      mediaNotice = t('modal.reader.highlight_saved');
    } catch (err) {
      if (!mounted) return;
      mediaError = err instanceof Error ? err.message : String(err);
    } finally {
      if (mounted) savingAnnotation = false;
    }
  }

  function startEditAnnotation(ann: BookAnnotation) {
    editingAnnotationId = ann.id;
    editingNoteText = ann.note;
    editingColor = ann.color;
  }

  async function saveEditedAnnotation(ann: BookAnnotation) {
    const targetSha = loadedBookSha;
    if (!mounted || !targetSha || savingAnnotation) return;
    savingAnnotation = true;
    mediaError = null;
    try {
      await saveBookAnnotation({
        id: ann.id,
        file_sha256: targetSha,
        chapter_index: ann.chapter_index,
        chapter_title: ann.chapter_title,
        quote: ann.quote,
        prefix_context: ann.prefix_context,
        suffix_context: ann.suffix_context,
        color: editingColor,
        note: editingNoteText,
        page_number: ann.page_number ?? null,
        pdf_rects: ann.pdf_rects ?? [],
      });
      const updated = await listBookAnnotations(targetSha);
      if (!mounted) return;
      annotations = updated;
      editingAnnotationId = null;
      mediaNotice = t('modal.reader.highlight_saved');
    } catch (err) {
      if (!mounted) return;
      mediaError = err instanceof Error ? err.message : String(err);
    } finally {
      if (mounted) savingAnnotation = false;
    }
  }

  async function removeAnnotation(annId: string) {
    const targetSha = loadedBookSha;
    if (!mounted || !targetSha) return;
    mediaError = null;
    try {
      await deleteBookAnnotation(targetSha, annId);
      const updated = await listBookAnnotations(targetSha);
      if (!mounted) return;
      annotations = updated;
      if (activeAnnotationId === annId) activeAnnotationId = null;
      if (editingAnnotationId === annId) editingAnnotationId = null;
      mediaNotice = t('modal.reader.highlight_deleted');
    } catch (err) {
      if (!mounted) return;
      mediaError = err instanceof Error ? err.message : String(err);
    }
  }

  async function jumpToAnnotation(ann: BookAnnotation) {
    activeAnnotationId = ann.id;
    if (mode === 'pdf') {
      if (ann.page_number && ann.page_number !== pdfPage) {
        await renderPdfPage(ann.page_number);
      }
      return;
    }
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
        const mime =
          fmt === 'json' ? 'application/json;charset=utf-8' : 'text/markdown;charset=utf-8';
        const blob = new Blob([res.content], { type: mime });
        triggerBlobDownload(blob, `${safeStem}_notes.${fmt}`);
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

  async function indexAllPdfPages() {
    const doc = pdfDoc;
    if (!doc || pdfIndexStarted) return;
    pdfIndexStarted = true;
    pdfIndexing = true;
    const total = doc.numPages;
    const acc: PdfPageText[] = [];
    for (let p = 1; p <= total; p++) {
      if (pdfIndexCancelled || !mounted || pdfDoc !== doc) break;
      let page: { getTextContent: () => Promise<{ items: unknown[] }>; cleanup?: () => void } | null = null;
      try {
        page = await doc.getPage(p);
        const content = await page.getTextContent();
        if (pdfIndexCancelled || !mounted || pdfDoc !== doc) break;
        const text = extractPdfPagePlainText(
          content.items as ReadonlyArray<{ str?: string; hasEOL?: boolean }>
        );
        acc.push({ pageNumber: p, text });
        pdfIndexedCount = p;
        // Publish incremental updates every 4 pages or on completion so search feels snappy.
        if (p % 4 === 0 || p === total) {
          pdfIndexedPages = [...acc];
        }
      } catch {
        // Skip unreadable page stream
      } finally {
        try {
          page?.cleanup?.();
        } catch {
          // ignore
        }
      }
    }
    if (mounted) {
      pdfIndexing = false;
    }
  }

  async function cancelAndAwaitRenderTask(slotIndex: 0 | 1) {
    const prev = pdfRenderTasks[slotIndex];
    pdfRenderTasks[slotIndex] = null;
    if (prev) {
      try {
        prev.cancel?.();
      } catch {
        // ignore
      }
      if (prev.promise) {
        try {
          await prev.promise;
        } catch {
          // Swallow RenderingCancelledException / teardown rejection before reusing canvas
        }
      }
    }
    const prevTl = pdfTextLayerInstances[slotIndex];
    pdfTextLayerInstances[slotIndex] = null;
    if (prevTl) {
      try {
        prevTl.cancel?.();
      } catch {
        // ignore
      }
    }
  }

  async function renderPdfSlot(
    pageNum: number,
    canvas: HTMLCanvasElement | null,
    textLayerEl: HTMLDivElement | null,
    stackEl: HTMLDivElement | null,
    slotIndex: 0 | 1,
    gen: number
  ) {
    await cancelAndAwaitRenderTask(slotIndex);
    if (!mounted || gen !== pdfRenderGen || !pdfDoc || !canvas) return;
    const doc = pdfDoc;
    const page = await doc.getPage(pageNum);
    if (!mounted || gen !== pdfRenderGen || pdfDoc !== doc) return;
    const viewport = page.getViewport({ scale: pdfScale });
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    canvas.width = Math.ceil(viewport.width);
    canvas.height = Math.ceil(viewport.height);
    if (stackEl) {
      stackEl.style.width = `${Math.ceil(viewport.width)}px`;
      stackEl.style.height = `${Math.ceil(viewport.height)}px`;
      stackEl.style.setProperty('--scale-factor', String(viewport.scale));
    }

    const renderTask = page.render({ canvasContext: ctx, viewport });
    pdfRenderTasks[slotIndex] = renderTask;
    try {
      await renderTask.promise;
    } catch (err) {
      const name = err instanceof Error ? err.name : '';
      if (name === 'RenderingCancelledException' || !mounted || gen !== pdfRenderGen) return;
      throw err;
    } finally {
      if (pdfRenderTasks[slotIndex] === renderTask) {
        pdfRenderTasks[slotIndex] = null;
      }
    }

    if (!mounted || gen !== pdfRenderGen || pdfDoc !== doc) return;

    if (textLayerEl) {
      const pdfjsLib = await getPdfJs();
      if (!mounted || gen !== pdfRenderGen || pdfDoc !== doc) return;
      textLayerEl.innerHTML = '';
      pdfjsLib.setLayerDimensions(textLayerEl, viewport);
      const textLayer = new pdfjsLib.TextLayer({
        textContentSource: page.streamTextContent(),
        container: textLayerEl,
        viewport,
      });
      pdfTextLayerInstances[slotIndex] = textLayer;
      try {
        await textLayer.render();
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        if (!msg.toLowerCase().includes('cancel')) {
          // Non-fatal text layer warning; canvas remains readable
        }
      } finally {
        if (pdfTextLayerInstances[slotIndex] === textLayer) {
          pdfTextLayerInstances[slotIndex] = null;
        }
      }
    }
  }

  async function renderPdfPage(pageNum: number) {
    if (!pdfDoc) return;
    const gen = ++pdfRenderGen;
    ttsController?.stop();
    selectionPopover = null;
    const clamped = Math.max(1, Math.min(pageNum, pdfTotalPages));
    pdfPage = clamped;
    // Wait one tick so conditional 2nd spread canvas binds cleanly when spreadMode toggles.
    await new Promise((r) => setTimeout(r, 0));
    if (!mounted || gen !== pdfRenderGen || !pdfDoc) return;
    await renderPdfSlot(clamped, pdfCanvas1, pdfTextLayer1, pdfStack1, 0, gen);
    if (!mounted || gen !== pdfRenderGen || !pdfDoc) return;
    if (spreadMode && clamped + 1 <= pdfTotalPages) {
      await renderPdfSlot(clamped + 1, pdfCanvas2, pdfTextLayer2, pdfStack2, 1, gen);
    } else {
      await cancelAndAwaitRenderTask(1);
    }
    if (!mounted || gen !== pdfRenderGen) return;
    await persistProgress();
  }

  async function loadCbzPageUrl(zeroIdx: number): Promise<string> {
    const cached = cbzPageCache.get(zeroIdx);
    if (cached) return cached;
    const payload = await readCbzPageBase64(book.file_sha256, zeroIdx);
    const url = `data:${payload.mime_type};base64,${payload.data_base64}`;
    if (!mounted) return url;
    if (cbzPageCache.size >= 14) {
      const oldestKey = cbzPageCache.keys().next().value;
      if (oldestKey !== undefined) cbzPageCache.delete(oldestKey);
    }
    cbzPageCache.set(zeroIdx, url);
    return url;
  }

  async function renderCbzPage(pageNum: number) {
    if (!cbz || cbz.page_count === 0) return;
    const seq = ++cbzRenderSeq;
    const clamped = Math.max(1, Math.min(pageNum, cbz.page_count));
    cbzPage = clamped;
    const zeroIdx = clamped - 1;
    cbzPageLoading = !cbzPageCache.has(zeroIdx);
    try {
      const url1 = await loadCbzPageUrl(zeroIdx);
      if (!mounted || seq !== cbzRenderSeq) return;
      cbzDataUrl = url1;
      if (spreadMode && clamped + 1 <= cbz.page_count) {
        const url2 = await loadCbzPageUrl(clamped);
        if (!mounted || seq !== cbzRenderSeq) return;
        cbzDataUrl2 = spreadMode ? url2 : null;
      } else {
        cbzDataUrl2 = null;
      }
      await persistProgress();
      if (!mounted || seq !== cbzRenderSeq) return;
      const prefetchIdx = spreadMode ? zeroIdx + 2 : zeroIdx + 1;
      if (prefetchIdx < cbz.page_count && !cbzPageCache.has(prefetchIdx)) {
        void loadCbzPageUrl(prefetchIdx).catch(() => {});
      }
    } catch (err) {
      if (!mounted || seq !== cbzRenderSeq) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      if (mounted && seq === cbzRenderSeq) {
        cbzPageLoading = false;
      }
    }
  }

  async function selectChapter(idx: number, resetScroll = true) {
    if (!epub) return;
    ttsController?.stop();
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
      if (!mounted) return;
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
      if (!mounted) return;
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

  function destroyFacsimilePdf() {
    facsimileRenderGen++;
    if (facsimileRenderTask) {
      try {
        facsimileRenderTask.cancel?.();
      } catch {
        // ignore
      }
      facsimileRenderTask = null;
    }
    if (facsimilePdfDoc) {
      const oldDoc = facsimilePdfDoc;
      facsimilePdfDoc = null;
      void oldDoc.destroy().catch(() => {});
    }
    if (facsimileLoadingTask) {
      const oldTask = facsimileLoadingTask;
      facsimileLoadingTask = null;
      try {
        const maybe = oldTask.destroy?.();
        if (maybe && typeof (maybe as Promise<void>).catch === 'function') {
          void (maybe as Promise<void>).catch(() => {});
        }
      } catch {
        // ignore
      }
    }
  }

  function closeFacsimileOverlay() {
    facsimileReqSeq++;
    facsimileOpen = false;
    facsimileLoading = false;
    facsimileError = null;
    facsimileData = null;
    destroyFacsimilePdf();
  }

  async function renderFacsimilePdfPage(pageNum: number) {
    const doc = facsimilePdfDoc;
    const canvas = facsimilePdfCanvas;
    if (!doc || !canvas) return;
    const gen = ++facsimileRenderGen;
    const prevTask = facsimileRenderTask;
    facsimileRenderTask = null;
    if (prevTask) {
      try {
        prevTask.cancel?.();
      } catch {
        // ignore
      }
      if (prevTask.promise) {
        try {
          await prevTask.promise;
        } catch {
          // Swallow cancelled render rejection before reusing canvas
        }
      }
    }
    if (!mounted || gen !== facsimileRenderGen || !facsimileOpen || facsimilePdfDoc !== doc) return;
    const clamped = Math.max(1, Math.min(pageNum, doc.numPages));
    const page = await doc.getPage(clamped);
    if (!mounted || gen !== facsimileRenderGen || !facsimileOpen || facsimilePdfDoc !== doc) return;
    const viewport = page.getViewport({ scale: (facsimileZoom / 100) * 1.35 });
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    canvas.width = Math.ceil(viewport.width);
    canvas.height = Math.ceil(viewport.height);
    const task = page.render({ canvasContext: ctx, viewport });
    facsimileRenderTask = task;
    try {
      await task.promise;
    } catch (err) {
      const name = err instanceof Error ? err.name : '';
      if (name === 'RenderingCancelledException' || !mounted || gen !== facsimileRenderGen) return;
      throw err;
    } finally {
      if (facsimileRenderTask === task) {
        facsimileRenderTask = null;
      }
    }
  }

  async function openTier3Facsimile(pageNum: number) {
    const seq = ++facsimileReqSeq;
    destroyFacsimilePdf();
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
      if (!mounted || seq !== facsimileReqSeq || !facsimileOpen) return;
      if (res.kind === 'pdf') {
        const binary = atob(res.data_base64);
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i++) {
          bytes[i] = binary.charCodeAt(i);
        }
        const pdfjsLib = await getPdfJs();
        if (!mounted || seq !== facsimileReqSeq || !facsimileOpen) return;
        const task = pdfjsLib.getDocument({ data: bytes, isEvalSupported: false });
        facsimileLoadingTask = task;
        const loaded = await task.promise;
        if (!mounted || seq !== facsimileReqSeq || !facsimileOpen) {
          void loaded.destroy().catch(() => {});
          try {
            const maybe = task.destroy?.();
            if (maybe && typeof (maybe as Promise<void>).catch === 'function') {
              void (maybe as Promise<void>).catch(() => {});
            }
          } catch {
            // ignore
          }
          if (facsimileLoadingTask === task) facsimileLoadingTask = null;
          return;
        }
        facsimilePdfDoc = loaded;
        facsimileData = res;
        facsimileLoading = false;
        await new Promise((r) => setTimeout(r, 0));
        if (!mounted || seq !== facsimileReqSeq || !facsimileOpen) return;
        await renderFacsimilePdfPage(res.page_number);
      } else {
        facsimileData = res;
        facsimileLoading = false;
      }
    } catch (err) {
      if (!mounted || seq !== facsimileReqSeq) return;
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
      if (ev.target instanceof Element) {
        const anchor = ev.target.closest<HTMLAnchorElement>('a[href]');
        if (anchor && node.contains(anchor)) {
          const rawHref = (anchor.getAttribute('href') ?? '').trim();
          ev.preventDefault();
          if (rawHref.startsWith('#') && rawHref.length > 1) {
            const targetId = rawHref.slice(1);
            const escaped =
              typeof CSS !== 'undefined' && typeof CSS.escape === 'function'
                ? CSS.escape(targetId)
                : targetId.replace(/[^a-zA-Z0-9_-]/g, '');
            const dest =
              (escaped ? node.querySelector<HTMLElement>(`#${escaped}`) : null) ??
              document.getElementById(targetId);
            if (dest) {
              dest.scrollIntoView({ behavior: 'smooth', block: 'center' });
            }
          }
          return;
        }
      }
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
    if (!canOpenExternal) {
      error = t('modal.reader.unsupported_body', {
        format: (book.format || 'BIN').toUpperCase(),
      });
      return;
    }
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
      const safeStem =
        book.title
          .replace(/[^a-zA-Z0-9._-]+/g, '_')
          .replace(/^_+|_+$/g, '')
          .slice(0, 64) || 'book';
      let chosenPath: string | null = null;
      if (isTauriRuntime()) {
        chosenPath = await pickExportSavePath(safeStem, fmt);
        if (chosenPath === null) return;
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

  function stepPageForward() {
    const step = spreadMode ? 2 : 1;
    if (mode === 'pdf' && pdfPage < pdfTotalPages) {
      void renderPdfPage(Math.min(pdfTotalPages, pdfPage + step));
    } else if (mode === 'cbz' && cbz && cbzPage < cbz.page_count) {
      void renderCbzPage(Math.min(cbz.page_count, cbzPage + step));
    } else if (mode === 'reflowable' && epub && chapterIndex < epub.chapters.length - 1) {
      void selectChapter(chapterIndex + 1);
    }
  }

  function stepPageBackward() {
    const step = spreadMode ? 2 : 1;
    if (mode === 'pdf' && pdfPage > 1) {
      void renderPdfPage(Math.max(1, pdfPage - step));
    } else if (mode === 'cbz' && cbz && cbzPage > 1) {
      void renderCbzPage(Math.max(1, cbzPage - step));
    } else if (mode === 'reflowable' && epub && chapterIndex > 0) {
      void selectChapter(chapterIndex - 1);
    }
  }

  function toggleSpreadMode() {
    spreadMode = !spreadMode;
    if (mode === 'pdf' && pdfDoc) void renderPdfPage(pdfPage);
    if (mode === 'cbz' && cbz) void renderCbzPage(cbzPage);
  }

  function handleKeydown(ev: KeyboardEvent) {
    if (
      (ev.ctrlKey || ev.metaKey) &&
      ev.key.toLowerCase() === 'f' &&
      (mode === 'reflowable' || mode === 'pdf')
    ) {
      ev.preventDefault();
      sidebarTab = 'search';
      showToc = true;
      if (mode === 'pdf' && !pdfIndexStarted) void indexAllPdfPages();
      setTimeout(() => {
        searchInputEl?.focus();
        searchInputEl?.select();
      }, 20);
      return;
    }

    if (ev.key === 'Escape') {
      if (showShortcutsModal) {
        showShortcutsModal = false;
        return;
      }
      if (showPrefsPopover) {
        showPrefsPopover = false;
        return;
      }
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
      ev.target instanceof HTMLSelectElement ||
      (ev.target instanceof HTMLElement && ev.target.isContentEditable);
    if (isTyping || facsimileOpen || showShortcutsModal) return;

    if (ev.key === '?') {
      ev.preventDefault();
      showShortcutsModal = !showShortcutsModal;
      return;
    }
    if (ev.key === 'ArrowRight' || ev.key === 'j' || (ev.key === ' ' && !ev.shiftKey)) {
      if (ev.key === ' ') ev.preventDefault();
      stepPageForward();
    } else if (ev.key === 'ArrowLeft' || ev.key === 'k' || (ev.key === ' ' && ev.shiftKey)) {
      if (ev.key === ' ') ev.preventDefault();
      stepPageBackward();
    } else if (ev.key === '+' || ev.key === '=') {
      if (mode === 'reflowable') fontSize = Math.min(28, fontSize + 2);
      else if (mode === 'pdf') {
        pdfScale = Math.min(2.2, +(pdfScale + 0.15).toFixed(2));
        void renderPdfPage(pdfPage);
      } else if (mode === 'cbz') {
        cbzZoom = cbzZoom === 0 ? 115 : Math.min(200, cbzZoom + 15);
      }
    } else if (ev.key === '-') {
      if (mode === 'reflowable') fontSize = Math.max(14, fontSize - 2);
      else if (mode === 'pdf') {
        pdfScale = Math.max(0.75, +(pdfScale - 0.15).toFixed(2));
        void renderPdfPage(pdfPage);
      } else if (mode === 'cbz') {
        cbzZoom = cbzZoom === 0 ? 85 : Math.max(50, cbzZoom - 15);
      }
    } else if (ev.key.toLowerCase() === 't') {
      theme = theme === 'paper' ? 'sepia' : theme === 'sepia' ? 'night' : 'paper';
    } else if (ev.key.toLowerCase() === 'd') {
      toggleSpreadMode();
    } else if (ev.key.toLowerCase() === 'r' && (mode === 'reflowable' || mode === 'pdf')) {
      showTtsBar = !showTtsBar;
      if (showTtsBar) refreshTtsVoices();
    }
  }

  onMount(async () => {
    const targetSha = book.file_sha256;
    const targetMode = mode;
    const targetRpk = rpkSource;

    window.addEventListener('keydown', handleKeydown);
    ttsController = new ReaderTtsController({
      onState: (snap) => {
        ttsState = snap;
      },
    });
    ttsState = ttsController.snapshot();
    refreshTtsVoices();
    if (typeof window !== 'undefined' && 'speechSynthesis' in window) {
      window.speechSynthesis.onvoiceschanged = refreshTtsVoices;
    }

    loading = true;
    error = null;
    try {
      const [saved, savedAnnotations] = await Promise.all([
        getReadingProgress(targetSha),
        listBookAnnotations(targetSha).catch(() => [] as BookAnnotation[]),
      ]);
      if (!mounted) return;
      annotations = savedAnnotations;

      if (targetMode === 'pdf') {
        const b64 = await readPdfBase64(targetSha);
        if (!mounted) return;
        const binary = atob(b64);
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i++) {
          bytes[i] = binary.charCodeAt(i);
        }
        const pdfjsLib = await getPdfJs();
        if (!mounted) return;
        const task = pdfjsLib.getDocument({ data: bytes, isEvalSupported: false });
        pdfLoadingTask = task;
        const loadedDoc = await task.promise;
        if (!mounted) {
          void loadedDoc.destroy().catch(() => {});
          try {
            const maybe = task.destroy?.();
            if (maybe && typeof (maybe as Promise<void>).catch === 'function') {
              void (maybe as Promise<void>).catch(() => {});
            }
          } catch {
            // ignore
          }
          if (pdfLoadingTask === task) pdfLoadingTask = null;
          return;
        }
        pdfDoc = loadedDoc;
        pdfTotalPages = pdfDoc.numPages;
        const startPage =
          saved && saved.pdf_page >= 1 && saved.pdf_page <= pdfTotalPages ? saved.pdf_page : 1;
        loadedBookSha = targetSha;
        loading = false;
        await new Promise((r) => setTimeout(r, 0));
        if (!mounted) return;
        await renderPdfPage(startPage);
        if (!mounted) return;
        // Kick off lightweight background text indexing for instant PDF Ctrl+F search.
        void indexAllPdfPages();
      } else if (targetMode === 'cbz') {
        showToc = false;
        const parsed = await inspectCbzBook(targetSha);
        if (!mounted) return;
        cbz = parsed;
        const startPage =
          saved && saved.pdf_page >= 1 && saved.pdf_page <= parsed.page_count ? saved.pdf_page : 1;
        loadedBookSha = targetSha;
        loading = false;
        await renderCbzPage(startPage);
      } else if (targetMode === 'reflowable') {
        const parsed = targetRpk
          ? await openRpkBook(targetRpk.rpkPath, targetRpk.editionId)
          : await openReadableBook(targetSha);
        if (!mounted) return;
        epub = parsed;
        chapterIndex =
          saved && saved.chapter_index < parsed.chapters.length ? saved.chapter_index : 0;
        const initialRatio =
          saved && Number.isFinite(saved.scroll_ratio)
            ? Math.max(0, Math.min(1, saved.scroll_ratio))
            : 0;
        scrollRatio = initialRatio;
        loadedBookSha = targetSha;
        loading = false;
        await new Promise((r) => setTimeout(r, 20));
        if (!mounted) return;
        if (readerStageEl && !restoredInitialScroll && initialRatio > 0) {
          const maxScroll = Math.max(0, readerStageEl.scrollHeight - readerStageEl.clientHeight);
          readerStageEl.scrollTop = Math.round(maxScroll * initialRatio);
          restoredInitialScroll = true;
        }
        await persistProgress(initialRatio, targetSha);
      } else {
        loadedBookSha = targetSha;
        loading = false;
      }
    } catch (err) {
      if (!mounted) return;
      error = err instanceof Error ? err.message : String(err);
      loading = false;
    }
  });

  onDestroy(() => {
    mounted = false;
    pdfRenderGen++;
    cbzRenderSeq++;
    facsimileReqSeq++;
    window.removeEventListener('keydown', handleKeydown);
    pdfIndexCancelled = true;
    if (inBookSearchDebounceTimer) {
      clearTimeout(inBookSearchDebounceTimer);
      inBookSearchDebounceTimer = null;
    }
    ttsController?.stop();
    if (typeof window !== 'undefined' && 'speechSynthesis' in window) {
      window.speechSynthesis.onvoiceschanged = null;
    }
    for (const task of pdfRenderTasks) {
      try {
        task?.cancel?.();
      } catch {
        // ignore
      }
    }
    pdfRenderTasks = [null, null];
    for (const tl of pdfTextLayerInstances) {
      try {
        tl?.cancel?.();
      } catch {
        // ignore
      }
    }
    pdfTextLayerInstances = [null, null];
    if (scrollSaveTimer) {
      clearTimeout(scrollSaveTimer);
      scrollSaveTimer = null;
      if (loadedBookSha && !loading && !error) {
        void persistProgress(undefined, loadedBookSha);
      }
    }
    cbzPageCache.clear();
    if (pdfDoc) {
      const oldDoc = pdfDoc;
      pdfDoc = null;
      void oldDoc.destroy().catch(() => {});
    }
    if (pdfLoadingTask) {
      const oldTask = pdfLoadingTask;
      pdfLoadingTask = null;
      try {
        const maybe = oldTask.destroy?.();
        if (maybe && typeof (maybe as Promise<void>).catch === 'function') {
          void (maybe as Promise<void>).catch(() => {});
        }
      } catch {
        // ignore
      }
    }
    destroyFacsimilePdf();
  });

  const activeSearchTotal = $derived(
    mode === 'pdf' ? (pdfSearchResult?.totalHits ?? 0) : (inBookSearchResult?.totalHits ?? 0)
  );
  const activeSearchHitsLen = $derived(
    mode === 'pdf' ? (pdfSearchResult?.hits.length ?? 0) : (inBookSearchResult?.hits.length ?? 0)
  );

  const PDF_SIDEBAR_WINDOW = 200;
  let pdfSidebarPageOffset = $state<number>(0);

  $effect(() => {
    if (pdfTotalPages <= PDF_SIDEBAR_WINDOW) {
      pdfSidebarPageOffset = 0;
      return;
    }
    const curStart = pdfSidebarPageOffset;
    const curEnd = curStart + PDF_SIDEBAR_WINDOW;
    if (pdfPage - 1 < curStart || pdfPage > curEnd) {
      pdfSidebarPageOffset = Math.max(
        0,
        Math.min(pdfTotalPages - PDF_SIDEBAR_WINDOW, Math.floor((pdfPage - 1) / PDF_SIDEBAR_WINDOW) * PDF_SIDEBAR_WINDOW)
      );
    }
  });

  const pdfSidebarPages = $derived.by(() => {
    if (pdfTotalPages <= 0) return [];
    const start = Math.max(0, Math.min(pdfSidebarPageOffset, Math.max(0, pdfTotalPages - PDF_SIDEBAR_WINDOW)));
    const len = Math.min(PDF_SIDEBAR_WINDOW, pdfTotalPages - start);
    return Array.from({ length: len }, (_, i) => start + i + 1);
  });
</script>

<div class={`reader-overlay theme-${theme}`} role="dialog" aria-label={book.title}>
  <header class="reader-toolbar">
    <div class="action-row" style="align-items: center; flex-wrap: wrap;">
      <button id="reader-close-btn" class="btn btn-secondary" onclick={() => void handleClose()}>
        {t('modal.reader.back')}
      </button>
      {#if (mode === 'reflowable' && epub) || (mode === 'pdf' && pdfTotalPages > 0)}
        <button
          id="reader-tab-toc-btn"
          class={`btn btn-sm ${showToc && sidebarTab === 'toc' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => toggleSidebarTab('toc')}
        >
          {mode === 'pdf' ? t('modal.reader.pages_tab') : t('modal.reader.contents')}
        </button>
        <button
          id="reader-tab-search-btn"
          class={`btn btn-sm ${showToc && sidebarTab === 'search' ? 'btn-primary' : 'btn-ghost'}`}
          title="Ctrl+F"
          onclick={() => toggleSidebarTab('search')}
        >
          {t('modal.reader.search_tab')}{#if activeSearchTotal > 0} ({activeSearchTotal}){/if}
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
        <span class="tag tag-format" style="margin-inline-start: 6px;">
          {rpkSource ? 'rpk → rbk' : book.format}
        </span>
        {#if book.author}
          <span style="margin-inline-start: 8px; opacity: 0.72; font-size: 0.88rem;">
            {book.author}
          </span>
        {/if}
      </div>
    </div>

    <div class="action-row" style="align-items: center; flex-wrap: wrap; position: relative;">
      {#if mode === 'pdf'}
        <button
          class="btn btn-ghost btn-sm"
          onclick={() => {
            pdfScale = Math.max(0.75, +(pdfScale - 0.15).toFixed(2));
            void renderPdfPage(pdfPage);
          }}>A−</button
        >
        <span class="mono" style="font-size: 0.82rem;">{Math.round(pdfScale * 100)}%</span>
        <button
          class="btn btn-ghost btn-sm"
          onclick={() => {
            pdfScale = Math.min(2.2, +(pdfScale + 0.15).toFixed(2));
            void renderPdfPage(pdfPage);
          }}>A+</button
        >
        <button
          class={`btn btn-sm ${spreadMode ? 'btn-primary' : 'btn-ghost'}`}
          title={t('modal.reader.spread_toggle')}
          onclick={toggleSpreadMode}
        >
          {t('modal.reader.spread_short')}
        </button>
      {:else if mode === 'cbz'}
        <button
          class="btn btn-ghost btn-sm"
          onclick={() => (cbzZoom = cbzZoom === 0 ? 85 : Math.max(50, cbzZoom - 15))}>−</button
        >
        <button class="btn btn-ghost btn-sm mono" onclick={() => (cbzZoom = cbzZoom === 0 ? 100 : 0)}>
          {cbzZoom === 0 ? t('modal.reader.zoom_fit') : `${cbzZoom}%`}
        </button>
        <button
          class="btn btn-ghost btn-sm"
          onclick={() => (cbzZoom = cbzZoom === 0 ? 115 : Math.min(200, cbzZoom + 15))}>+</button
        >
        <button
          class={`btn btn-sm ${spreadMode ? 'btn-primary' : 'btn-ghost'}`}
          title={t('modal.reader.spread_toggle')}
          onclick={toggleSpreadMode}
        >
          {t('modal.reader.spread_short')}
        </button>
        <button
          class={`btn btn-sm ${theme === 'paper' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'paper')}>{t('modal.reader.paper')}</button
        >
        <button
          class={`btn btn-sm ${theme === 'night' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'night')}>{t('modal.reader.night')}</button
        >
      {:else if mode === 'reflowable'}
        <button class="btn btn-ghost btn-sm" onclick={() => (fontSize = Math.max(14, fontSize - 2))}>A−</button>
        <span class="mono" style="font-size: 0.82rem;">{fontSize}px</span>
        <button class="btn btn-ghost btn-sm" onclick={() => (fontSize = Math.min(28, fontSize + 2))}>A+</button>
        <button
          id="reader-prefs-btn"
          type="button"
          class={`btn btn-sm ${showPrefsPopover ? 'btn-primary' : 'btn-ghost'}`}
          title={t('modal.reader.prefs_title')}
          onclick={() => (showPrefsPopover = !showPrefsPopover)}
        >
          Aa
        </button>
        <button
          class={`btn btn-sm ${theme === 'paper' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'paper')}>{t('modal.reader.paper')}</button
        >
        <button
          class={`btn btn-sm ${theme === 'sepia' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'sepia')}>{t('modal.reader.sepia')}</button
        >
        <button
          class={`btn btn-sm ${theme === 'night' ? 'btn-primary' : 'btn-ghost'}`}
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

      {#if mode === 'reflowable' || mode === 'pdf'}
        <button
          id="reader-tts-toggle-btn"
          type="button"
          class={`btn btn-sm ${showTtsBar || ttsState.status !== 'idle' ? 'btn-primary' : 'btn-ghost'}`}
          title={t('modal.reader.tts_toggle')}
          onclick={() => {
            showTtsBar = !showTtsBar;
            if (showTtsBar) refreshTtsVoices();
          }}
        >
          {t('modal.reader.tts_btn')}
        </button>
      {/if}

      <button
        id="reader-shortcuts-btn"
        type="button"
        class="btn btn-ghost btn-sm mono"
        title={t('modal.reader.shortcuts_title')}
        onclick={() => (showShortcutsModal = !showShortcutsModal)}
      >
        ?
      </button>

      {#if canOpenExternal}
        <button
          class="btn btn-ghost btn-sm"
          disabled={launchingExternal}
          onclick={() => void handleOpenExternal()}
        >
          {t('modal.reader.open_system')}
        </button>
      {/if}

      {#if showPrefsPopover && mode === 'reflowable'}
        <div class="reader-prefs-popover" role="dialog" aria-label={t('modal.reader.prefs_title')}>
          <div class="prefs-row">
            <span class="prefs-label">{t('modal.reader.font_label')}</span>
            <div class="prefs-btn-group">
              {#each (['serif', 'sans', 'dyslexic', 'cjk', 'mono'] as FontPreset[]) as preset (preset)}
                <button
                  type="button"
                  class={`btn btn-sm ${fontPreset === preset ? 'btn-primary' : 'btn-ghost'}`}
                  onclick={() => (fontPreset = preset)}
                >
                  {fontPresetLabel(preset)}
                </button>
              {/each}
            </div>
          </div>
          <div class="prefs-row">
            <span class="prefs-label">{t('modal.reader.line_height')}</span>
            <div class="prefs-btn-group">
              {#each [1.45, 1.75, 2.05] as lh (lh)}
                <button
                  type="button"
                  class={`btn btn-sm ${lineHeight === lh ? 'btn-primary' : 'btn-ghost'}`}
                  onclick={() => (lineHeight = lh)}
                >
                  {lh}×
                </button>
              {/each}
            </div>
          </div>
          <div class="prefs-row">
            <span class="prefs-label">{t('modal.reader.column_width')}</span>
            <div class="prefs-btn-group">
              {#each (['narrow', 'medium', 'wide'] as ColumnWidth[]) as cw (cw)}
                <button
                  type="button"
                  class={`btn btn-sm ${columnWidth === cw ? 'btn-primary' : 'btn-ghost'}`}
                  onclick={() => (columnWidth = cw)}
                >
                  {columnWidthLabel(cw)}
                </button>
              {/each}
            </div>
          </div>
          <div class="prefs-row">
            <span class="prefs-label">{t('modal.reader.spread_toggle')}</span>
            <button
              type="button"
              class={`btn btn-sm ${spreadMode ? 'btn-primary' : 'btn-secondary'}`}
              onclick={toggleSpreadMode}
            >
              {spreadMode ? t('modal.reader.spread_on') : t('modal.reader.spread_off')}
            </button>
          </div>
        </div>
      {/if}
    </div>
  </header>

  {#if showTtsBar && (mode === 'reflowable' || mode === 'pdf')}
    <div class="reader-tts-bar" role="region" aria-label={t('modal.reader.tts_toggle')}>
      {#if !ttsState.supported}
        <span style="font-size: 0.84rem; opacity: 0.8;">{t('modal.reader.tts_unsupported')}</span>
      {:else}
        <button type="button" class="btn btn-primary btn-sm" onclick={() => void toggleTtsPlay()}>
          {ttsState.status === 'playing' ? t('modal.reader.tts_pause') : t('modal.reader.tts_play')}
        </button>
        <button
          type="button"
          class="btn btn-ghost btn-sm"
          disabled={ttsState.totalSentences === 0 || ttsState.sentenceIndex <= 0}
          onclick={() => ttsController?.prev()}>⏮</button
        >
        <button
          type="button"
          class="btn btn-ghost btn-sm"
          disabled={ttsState.totalSentences === 0 || ttsState.sentenceIndex >= ttsState.totalSentences - 1}
          onclick={() => ttsController?.next()}>⏭</button
        >
        <button
          type="button"
          class="btn btn-ghost btn-sm"
          disabled={ttsState.status === 'idle'}
          onclick={() => ttsController?.stop()}>{t('modal.reader.tts_stop')}</button
        >
        <select
          class="tts-select"
          aria-label={t('modal.reader.tts_rate')}
          value={ttsState.rate}
          onchange={(e) => ttsController?.setRate(Number((e.currentTarget as HTMLSelectElement).value))}
        >
          {#each [0.75, 1, 1.25, 1.5, 1.75, 2] as r (r)}
            <option value={r}>{r}×</option>
          {/each}
        </select>
        {#if ttsVoices.length > 0}
          <select
            class="tts-select tts-voice-select"
            aria-label={t('modal.reader.tts_voice')}
            value={ttsState.voiceURI ?? ''}
            onchange={(e) =>
              ttsController?.setVoice((e.currentTarget as HTMLSelectElement).value || null)}
          >
            <option value="">{t('modal.reader.tts_voice_auto')}</option>
            {#each ttsVoices as v, idx (`${v.voiceURI}:${idx}`)}
              <option value={v.voiceURI}>{v.name} ({v.lang})</option>
            {/each}
          </select>
        {/if}
        {#if ttsState.totalSentences > 0}
          <span class="mono tts-pos">{ttsState.sentenceIndex + 1} / {ttsState.totalSentences}</span>
        {/if}
      {/if}
      <button
        type="button"
        class="btn btn-ghost btn-sm"
        style="margin-inline-start: auto;"
        onclick={() => {
          ttsController?.stop();
          showTtsBar = false;
        }}>✕</button
      >
    </div>
  {/if}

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
    {#if ((mode === 'reflowable' && epub) || (mode === 'pdf' && pdfTotalPages > 0)) && showToc}
      <aside class="reader-toc reader-sidebar" aria-label={t('modal.reader.contents')}>
        <div class="reader-sidebar-tabs" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={sidebarTab === 'toc'}
            class={`reader-sidebar-tab ${sidebarTab === 'toc' ? 'active' : ''}`}
            onclick={() => (sidebarTab = 'toc')}
          >
            {mode === 'pdf' ? t('modal.reader.pages_tab') : t('modal.reader.contents')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={sidebarTab === 'search'}
            class={`reader-sidebar-tab ${sidebarTab === 'search' ? 'active' : ''}`}
            onclick={() => {
              sidebarTab = 'search';
              if (mode === 'pdf' && !pdfIndexStarted) void indexAllPdfPages();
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
          {#if mode === 'pdf'}
            <p class="reader-sidebar-caption">
              {t('modal.reader.pages_list', { count: pdfTotalPages })}
            </p>
            {#if pdfTotalPages > PDF_SIDEBAR_WINDOW && pdfSidebarPages.length > 0}
              <div class="action-row" style="justify-content: space-between; padding: 0 8px 6px; gap: 4px;">
                <button
                  type="button"
                  class="btn btn-ghost btn-sm"
                  disabled={pdfSidebarPages[0] <= 1}
                  onclick={() => (pdfSidebarPageOffset = Math.max(0, pdfSidebarPageOffset - PDF_SIDEBAR_WINDOW))}
                >
                  ‹
                </button>
                <span class="mono" style="font-size: 0.74rem; opacity: 0.75;">
                  {pdfSidebarPages[0]}–{pdfSidebarPages[pdfSidebarPages.length - 1]} / {pdfTotalPages}
                </span>
                <button
                  type="button"
                  class="btn btn-ghost btn-sm"
                  disabled={pdfSidebarPages[pdfSidebarPages.length - 1] >= pdfTotalPages}
                  onclick={() =>
                    (pdfSidebarPageOffset = Math.min(
                      Math.max(0, pdfTotalPages - PDF_SIDEBAR_WINDOW),
                      pdfSidebarPageOffset + PDF_SIDEBAR_WINDOW
                    ))}
                >
                  ›
                </button>
              </div>
            {/if}
            {#each pdfSidebarPages as pNum (pNum)}
              <button
                class={`reader-toc-item ${pNum === pdfPage || (spreadMode && pNum === pdfPage + 1) ? 'active' : ''}`}
                onclick={() => void renderPdfPage(pNum)}
              >
                <span class="reader-toc-label">{t('modal.reader.page_label', { page: pNum })}</span>
                <span class="reader-toc-badges">
                  {#if pdfSearchResult?.hitsByPage[pNum]}
                    <span class="reader-mini-badge is-search">{pdfSearchResult.hitsByPage[pNum]}</span>
                  {/if}
                  {#if annotationCountsByPdfPage[pNum]}
                    <span class="reader-mini-badge is-note">{annotationCountsByPdfPage[pNum]}</span>
                  {/if}
                </span>
              </button>
            {/each}
          {:else if epub}
            <p class="reader-sidebar-caption">
              {t('modal.reader.chapters', { count: epub.chapters.length })}
            </p>
            {#each epub.chapters as ch (`${ch.index}:${ch.id}`)}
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
          {/if}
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
                if (e.key === 'Enter') {
                  if (inBookSearchDebounceTimer) {
                    clearTimeout(inBookSearchDebounceTimer);
                    inBookSearchDebounceTimer = null;
                  }
                  if (debouncedInBookQuery !== inBookSearchQuery) {
                    debouncedInBookQuery = inBookSearchQuery;
                    handleSearchInputChange();
                    return;
                  }
                  if (activeSearchHitsLen > 0) {
                    e.preventDefault();
                    void jumpToSearchHit(
                      e.shiftKey ? activeSearchHitIndex - 1 : activeSearchHitIndex + 1
                    );
                  }
                }
              }}
            />
            {#if mode === 'pdf' && pdfIndexing}
              <p class="mono" style="margin: 6px 0 0; font-size: 0.74rem; opacity: 0.75;">
                {t('modal.reader.pdf_indexing', { done: pdfIndexedCount, total: pdfTotalPages })}
              </p>
            {/if}
            {#if inBookSearchQuery.trim().length > 0}
              <div class="reader-search-controls">
                <span class="mono" style="font-size: 0.78rem; opacity: 0.8;">
                  {#if activeSearchTotal > 0}
                    {activeSearchHitIndex + 1} / {activeSearchHitsLen} ({t('modal.reader.search_matches', { count: activeSearchTotal })})
                  {:else}
                    {t('modal.reader.search_no_matches')}
                  {/if}
                </span>
                {#if activeSearchHitsLen > 0}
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

          {#if mode === 'pdf' && pdfSearchResult && pdfSearchResult.hits.length > 0}
            <div class="reader-search-results">
              {#each pdfSearchResult.hits as hit (hit.globalIndex)}
                <button
                  type="button"
                  class={`reader-search-hit-card ${hit.globalIndex === activeSearchHitIndex ? 'active' : ''}`}
                  onclick={() => void jumpToSearchHit(hit.globalIndex)}
                >
                  <span class="reader-hit-chapter">
                    {t('modal.reader.page_label', { page: hit.pageNumber })}
                  </span>
                  <span class="reader-hit-snippet">
                    {hit.snippetBefore}<mark class="reader-hit-em">{hit.snippetMatch}</mark>{hit.snippetAfter}
                  </span>
                </button>
              {/each}
            </div>
          {:else if inBookSearchResult && inBookSearchResult.hits.length > 0}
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
                {mode === 'pdf' ? t('modal.reader.notes_all_pages') : t('modal.reader.notes_all_chapters')}
              </button>
              <button
                type="button"
                class={`btn btn-sm ${notesChapterOnly ? 'btn-primary' : 'btn-ghost'}`}
                onclick={() => (notesChapterOnly = true)}
              >
                {mode === 'pdf' ? t('modal.reader.notes_this_page') : t('modal.reader.notes_this_chapter')}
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
                    <span class="reader-note-ch">
                      {ann.page_number
                        ? t('modal.reader.page_label', { page: ann.page_number })
                        : ann.chapter_title || `Chapter ${ann.chapter_index + 1}`}
                    </span>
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
            class={p.index + 1 === cbzPage || (spreadMode && p.index + 1 === cbzPage + 1) ? 'active' : ''}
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
        {#if canOpenExternal}
          <div style="text-align: center;">
            <button class="btn btn-primary" disabled={launchingExternal} onclick={() => void handleOpenExternal()}>
              {t('modal.reader.open_system')}
            </button>
          </div>
        {/if}
      {:else if mode === 'unsupported'}
        <div class="external-format-card">
          <span class="tag tag-format" style="font-size: 0.9rem; margin-bottom: 10px;">
            {(book.format || 'BIN').toUpperCase()}
          </span>
          <h2>{t('modal.reader.unsupported_title', { format: (book.format || 'BIN').toUpperCase() })}</h2>
          <p>{t('modal.reader.unsupported_body', { format: (book.format || 'BIN').toUpperCase() })}</p>
          <p class="mono" style="opacity: 0.75; margin-bottom: 18px;">
            {formatBytes(book.size_bytes)} · sha256:{book.file_sha256.slice(0, 12)}…
          </p>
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
        <div class={`pdf-canvas-wrap ${spreadMode && pdfPage + 1 <= pdfTotalPages ? 'is-spread' : ''}`}>
          <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
          <div
            class="pdf-page-stack"
            bind:this={pdfStack1}
            role="document"
            onmouseup={(e) => handlePdfSelectionEnd(pdfPage, pdfStack1, e)}
          >
            <canvas bind:this={pdfCanvas1}></canvas>
            <div class="pdf-highlight-layer" aria-hidden="true">
              {#each pdfAnnotationsForPage(pdfPage) as ann (ann.id)}
                {#each ann.pdf_rects ?? [] as rect, rIdx (`${ann.id}-${rIdx}`)}
                  <div
                    class={`pdf-hl-rect hl-fill-${ann.color} ${ann.id === activeAnnotationId ? 'is-active' : ''}`}
                    style={`left: ${rect.x * 100}%; top: ${rect.y * 100}%; width: ${rect.width * 100}%; height: ${rect.height * 100}%;`}
                  ></div>
                {/each}
              {/each}
            </div>
            <div class="textLayer" bind:this={pdfTextLayer1}></div>
          </div>

          {#if spreadMode && pdfPage + 1 <= pdfTotalPages}
            <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
            <div
              class="pdf-page-stack"
              bind:this={pdfStack2}
              role="document"
              onmouseup={(e) => handlePdfSelectionEnd(pdfPage + 1, pdfStack2, e)}
            >
              <canvas bind:this={pdfCanvas2}></canvas>
              <div class="pdf-highlight-layer" aria-hidden="true">
                {#each pdfAnnotationsForPage(pdfPage + 1) as ann (ann.id)}
                  {#each ann.pdf_rects ?? [] as rect, rIdx (`${ann.id}-${rIdx}`)}
                    <div
                      class={`pdf-hl-rect hl-fill-${ann.color} ${ann.id === activeAnnotationId ? 'is-active' : ''}`}
                      style={`left: ${rect.x * 100}%; top: ${rect.y * 100}%; width: ${rect.width * 100}%; height: ${rect.height * 100}%;`}
                    ></div>
                  {/each}
                {/each}
              </div>
              <div class="textLayer" bind:this={pdfTextLayer2}></div>
            </div>
          {/if}
        </div>
      {:else if mode === 'cbz'}
        <div class={`cbz-stage ${spreadMode && cbzDataUrl2 ? 'is-spread' : ''}`}>
          {#if cbzPageLoading && !cbzDataUrl}
            <p style="opacity: 0.7;">{t('modal.reader.opening')}</p>
          {:else if cbzDataUrl}
            <img
              class={`cbz-page-img ${cbzZoom === 0 ? 'fit' : ''}`}
              style={cbzZoom === 0 ? '' : `width: ${spreadMode && cbzDataUrl2 ? cbzZoom / 2 : cbzZoom}%;`}
              src={cbzDataUrl}
              alt={`${book.title} — ${cbzPage}`}
            />
            {#if spreadMode && cbzDataUrl2}
              <img
                class={`cbz-page-img ${cbzZoom === 0 ? 'fit' : ''}`}
                style={cbzZoom === 0 ? '' : `width: ${cbzZoom / 2}%;`}
                src={cbzDataUrl2}
                alt={`${book.title} — ${cbzPage + 1}`}
              />
            {/if}
          {/if}
        </div>
      {:else if epub && epub.chapters[chapterIndex]}
        <article
          class={`epub-prose font-preset-${fontPreset} width-${columnWidth} ${spreadMode ? 'reader-spread-two' : ''}`}
          style={`font-size: ${fontSize}px; line-height: ${lineHeight};`}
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

  {#if showShortcutsModal}
    <div
      class="facsimile-backdrop"
      role="presentation"
      onclick={(e) => {
        if (e.target === e.currentTarget) showShortcutsModal = false;
      }}
    >
      <div class="modal-card shortcuts-modal" role="dialog" aria-modal="true" aria-label={t('modal.reader.shortcuts_title')}>
        <div class="meter-header" style="margin-bottom: 10px;">
          <h2 style="margin: 0;">{t('modal.reader.shortcuts_title')}</h2>
          <button type="button" class="btn btn-ghost btn-sm" onclick={() => (showShortcutsModal = false)}>✕</button>
        </div>
        <div class="shortcuts-grid">
          <div class="shortcut-row"><kbd>← / k / Shift+Space</kbd><span>{t('modal.reader.sc_prev')}</span></div>
          <div class="shortcut-row"><kbd>→ / j / Space</kbd><span>{t('modal.reader.sc_next')}</span></div>
          <div class="shortcut-row"><kbd>Ctrl / Cmd + F</kbd><span>{t('modal.reader.sc_search')}</span></div>
          <div class="shortcut-row"><kbd>+ / −</kbd><span>{t('modal.reader.sc_zoom')}</span></div>
          <div class="shortcut-row"><kbd>t</kbd><span>{t('modal.reader.sc_theme')}</span></div>
          <div class="shortcut-row"><kbd>d</kbd><span>{t('modal.reader.sc_spread')}</span></div>
          <div class="shortcut-row"><kbd>r</kbd><span>{t('modal.reader.sc_tts')}</span></div>
          <div class="shortcut-row"><kbd>?</kbd><span>{t('modal.reader.sc_help')}</span></div>
          <div class="shortcut-row"><kbd>Esc</kbd><span>{t('modal.reader.sc_close')}</span></div>
        </div>
      </div>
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
        onclick={stepPageBackward}>{t('modal.reader.prev_page')}</button
      >
      <span class="mono">
        {t('modal.reader.page_of', {
          page: spreadMode && pdfPage + 1 <= pdfTotalPages ? `${pdfPage}–${pdfPage + 1}` : pdfPage,
          total: pdfTotalPages,
        })}
      </span>
      <button
        class="btn btn-secondary"
        disabled={pdfPage >= pdfTotalPages}
        onclick={stepPageForward}>{t('modal.reader.next_page')}</button
      >
    {:else if mode === 'cbz' && cbz}
      <button
        class="btn btn-secondary"
        disabled={cbzPage <= 1}
        onclick={stepPageBackward}>{t('modal.reader.prev_page')}</button
      >
      <span class="mono">
        {t('modal.reader.page_of', {
          page: spreadMode && cbzPage + 1 <= cbz.page_count ? `${cbzPage}–${cbzPage + 1}` : cbzPage,
          total: cbz.page_count,
        })}
      </span>
      <button
        class="btn btn-secondary"
        disabled={cbzPage >= cbz.page_count}
        onclick={stepPageForward}>{t('modal.reader.next_page')}</button
      >
    {:else if mode === 'reflowable' && epub}
      <button
        class="btn btn-secondary"
        disabled={chapterIndex <= 0}
        onclick={stepPageBackward}>{t('modal.reader.prev_chapter')}</button
      >
      <span>
        {epub.chapters[chapterIndex]?.title ?? ''} · {t('modal.reader.chapter_of', { current: chapterIndex + 1, total: epub.chapters.length })}
      </span>
      <button
        class="btn btn-secondary"
        disabled={chapterIndex >= epub.chapters.length - 1}
        onclick={stepPageForward}>{t('modal.reader.next_chapter')}</button
      >
    {:else}
      <span>{book.title}</span>
      <span class="mono">{book.format.toUpperCase()}</span>
    {/if}
  </footer>
</div>
