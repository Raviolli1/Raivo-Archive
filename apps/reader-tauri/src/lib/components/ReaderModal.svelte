<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import * as pdfjsLib from 'pdfjs-dist';
  import pdfWorkerUrl from 'pdfjs-dist/build/pdf.worker.min.mjs?url';
  import {
    getReadingProgress,
    openEpubBook,
    readPdfBase64,
    saveReadingProgress,
  } from '../backend';
  import type { CachedBookEntry, ParsedEpubBook } from '../types';

  pdfjsLib.GlobalWorkerOptions.workerSrc = pdfWorkerUrl;

  interface Props {
    book: CachedBookEntry;
    onclose: () => void;
  }

  let { book, onclose }: Props = $props();

  type ReaderTheme = 'paper' | 'sepia' | 'night';

  let theme = $state<ReaderTheme>('paper');
  let fontSize = $state<number>(18);
  let showToc = $state<boolean>(true);
  let loading = $state<boolean>(true);
  let error = $state<string | null>(null);

  // EPUB state
  let epub = $state<ParsedEpubBook | null>(null);
  let chapterIndex = $state<number>(0);

  // PDF state
  let pdfDoc: pdfjsLib.PDFDocumentProxy | null = null;
  let pdfPage = $state<number>(1);
  let pdfTotalPages = $state<number>(0);
  let pdfScale = $state<number>(1.25);
  let pdfCanvas = $state<HTMLCanvasElement | null>(null);

  const isPdf = $derived(book.format.toLowerCase() === 'pdf');

  async function persistProgress() {
    try {
      await saveReadingProgress({
        file_sha256: book.file_sha256,
        chapter_index: chapterIndex,
        pdf_page: pdfPage,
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

  async function selectChapter(idx: number) {
    if (!epub) return;
    chapterIndex = Math.max(0, Math.min(idx, epub.chapters.length - 1));
    await persistProgress();
  }

  function handleKeydown(ev: KeyboardEvent) {
    if (ev.key === 'Escape') {
      onclose();
    } else if (ev.key === 'ArrowRight') {
      if (isPdf && pdfPage < pdfTotalPages) {
        void renderPdfPage(pdfPage + 1);
      } else if (epub && chapterIndex < epub.chapters.length - 1) {
        void selectChapter(chapterIndex + 1);
      }
    } else if (ev.key === 'ArrowLeft') {
      if (isPdf && pdfPage > 1) {
        void renderPdfPage(pdfPage - 1);
      } else if (epub && chapterIndex > 0) {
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
      if (isPdf) {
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
        // Wait one microtask for canvas binding
        await new Promise((r) => setTimeout(r, 0));
        await renderPdfPage(startPage);
      } else {
        const parsed = await openEpubBook(book.file_sha256);
        epub = parsed;
        chapterIndex =
          saved && saved.chapter_index < parsed.chapters.length ? saved.chapter_index : 0;
        loading = false;
      }
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
      loading = false;
    }
  });

  onDestroy(() => {
    window.removeEventListener('keydown', handleKeydown);
    if (pdfDoc) {
      void pdfDoc.destroy();
      pdfDoc = null;
    }
  });
</script>

<div class={`reader-overlay theme-${theme}`} role="dialog" aria-label={`Reading ${book.title}`}>
  <header class="reader-toolbar">
    <div class="action-row" style="align-items: center;">
      <button id="reader-close-btn" class="btn btn-secondary" onclick={onclose}>← Back</button>
      {#if !isPdf && epub}
        <button class="btn btn-ghost" onclick={() => (showToc = !showToc)}>
          {showToc ? 'Hide Contents' : 'Contents'}
        </button>
      {/if}
      <div style="margin-left: 6px;">
        <strong style="font-family: var(--font-serif);">{book.title}</strong>
        {#if book.author}
          <span style="margin-left: 8px; opacity: 0.72; font-size: 0.88rem;">{book.author}</span>
        {/if}
      </div>
    </div>

    <div class="action-row" style="align-items: center;">
      {#if isPdf}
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
      {:else}
        <button class="btn btn-ghost" onclick={() => (fontSize = Math.max(14, fontSize - 2))}>A−</button>
        <span class="mono">{fontSize}px</span>
        <button class="btn btn-ghost" onclick={() => (fontSize = Math.min(26, fontSize + 2))}>A+</button>
        <button
          class={`btn ${theme === 'paper' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'paper')}>Paper</button
        >
        <button
          class={`btn ${theme === 'sepia' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'sepia')}>Sepia</button
        >
        <button
          class={`btn ${theme === 'night' ? 'btn-primary' : 'btn-ghost'}`}
          onclick={() => (theme = 'night')}>Night</button
        >
      {/if}
    </div>
  </header>

  <div class="reader-body">
    {#if !isPdf && epub && showToc}
      <aside class="reader-toc" aria-label="Table of Contents">
        <p style="margin: 0 0 10px; font-size: 0.78rem; text-transform: uppercase; letter-spacing: 0.06em; opacity: 0.7;">
          Chapters ({epub.chapters.length})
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
    {/if}

    <main class="reader-stage">
      {#if loading}
        <p style="text-align: center; opacity: 0.7;">Opening verified local copy…</p>
      {:else if error}
        <div class="notice notice-error" style="max-width: 600px; margin: 0 auto;">
          <span>Could not render book: {error}</span>
        </div>
      {:else if isPdf}
        <div class="pdf-canvas-wrap">
          <canvas bind:this={pdfCanvas}></canvas>
        </div>
      {:else if epub && epub.chapters[chapterIndex]}
        <article class="epub-prose" style={`font-size: ${fontSize}px;`}>
          {@html epub.chapters[chapterIndex].body_html}
        </article>
      {/if}
    </main>
  </div>

  <footer class="reader-footer">
    {#if isPdf}
      <button
        class="btn btn-secondary"
        disabled={pdfPage <= 1}
        onclick={() => void renderPdfPage(pdfPage - 1)}>← Previous Page</button
      >
      <span class="mono">Page {pdfPage} of {pdfTotalPages}</span>
      <button
        class="btn btn-secondary"
        disabled={pdfPage >= pdfTotalPages}
        onclick={() => void renderPdfPage(pdfPage + 1)}>Next Page →</button
      >
    {:else if epub}
      <button
        class="btn btn-secondary"
        disabled={chapterIndex <= 0}
        onclick={() => void selectChapter(chapterIndex - 1)}>← Previous Chapter</button
      >
      <span>
        {epub.chapters[chapterIndex]?.title ?? ''} · Chapter {chapterIndex + 1} / {epub.chapters.length}
      </span>
      <button
        class="btn btn-secondary"
        disabled={chapterIndex >= epub.chapters.length - 1}
        onclick={() => void selectChapter(chapterIndex + 1)}>Next Chapter →</button
      >
    {/if}
  </footer>
</div>
