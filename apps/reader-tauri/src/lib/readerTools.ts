/**
 * Pure TypeScript in-book full-text search, diacritic-insensitive matching,
 * context-anchored passage highlight rendering, and reading-progress helpers.
 */
import { decodeHtmlEntities } from './math';
import type {
  BookAnnotation,
  EpubChapter,
  HighlightColor,
  ReadingProgress,
  RpkReaderSource,
} from './types';

export interface InBookSearchHit {
  /** Global sequential index across the book (0-based). */
  globalIndex: number;
  chapterIndex: number;
  chapterTitle: string;
  /** 0-based occurrence index inside `chapterIndex`. */
  occurrenceInChapter: number;
  /** Character offset inside the chapter's extracted plain text. */
  matchStart: number;
  matchLength: number;
  snippetBefore: string;
  snippetMatch: string;
  snippetAfter: string;
}

export interface InBookSearchResult {
  query: string;
  totalHits: number;
  truncated: boolean;
  hits: InBookSearchHit[];
  hitsByChapter: Record<number, number>;
}

/**
 * Normalizes a string for case- and diacritic-insensitive search while returning a character
 * index map (`normToOrig[i]` -> index in `raw`) so snippets and DOM ranges slice exact original text.
 */
export function normalizeForSearchWithMap(raw: string): {
  normalized: string;
  normToOrig: number[];
} {
  let normalized = '';
  const normToOrig: number[] = [];
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i];
    // Handle surrogate pairs intact
    let unit = ch;
    let step = 1;
    if (ch >= '\uD800' && ch <= '\uDBFF' && i + 1 < raw.length) {
      const next = raw[i + 1];
      if (next >= '\uDC00' && next <= '\uDFFF') {
        unit = ch + next;
        step = 2;
      }
    }
    const folded = unit
      .normalize('NFD')
      .replace(/[\u0300-\u036f]/g, '')
      .toLowerCase();
    for (let k = 0; k < folded.length; k++) {
      normalized += folded[k];
      normToOrig.push(i);
    }
    if (step === 2) i++;
  }
  return { normalized, normToOrig };
}

export function foldSearchText(raw: string): string {
  return raw
    .normalize('NFD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase();
}

/**
 * Extracts readable plain text from a chapter HTML fragment, skipping `<script>`, `<style>`,
 * `<button>`, and duplicate `.katex-mathml` accessibility trees.
 */
export function extractPlainTextFromChapterHtml(html: string): string {
  if (!html) return '';
  const stripped = html
    .replace(/<(script|style|button)\b[^>]*>[\s\S]*?<\/\1>/gi, ' ')
    .replace(/<span\b[^>]*\bclass\s*=\s*["'][^"']*\bkatex-mathml\b[^"']*["'][^>]*>[\s\S]*?<\/span>/gi, ' ')
    .replace(/<\/?(?:p|div|h[1-6]|li|blockquote|tr|br|hr|section|article|figcaption)\b[^>]*>/gi, ' ')
    .replace(/<[^>]+>/g, '');
  return decodeHtmlEntities(stripped).replace(/\s+/g, ' ').trim();
}

interface PreparedChapterSearch {
  bodyHtml: string;
  plain: string;
  normalized: string;
  normToOrig: number[];
}

const chapterSearchCache = new WeakMap<EpubChapter, PreparedChapterSearch>();

function getPreparedChapterSearch(ch: EpubChapter): PreparedChapterSearch {
  const cached = chapterSearchCache.get(ch);
  if (cached && cached.bodyHtml === ch.body_html) return cached;
  const plain = extractPlainTextFromChapterHtml(ch.body_html);
  const { normalized, normToOrig } = plain
    ? normalizeForSearchWithMap(plain)
    : { normalized: '', normToOrig: [] };
  const prepared: PreparedChapterSearch = {
    bodyHtml: ch.body_html,
    plain,
    normalized,
    normToOrig,
  };
  chapterSearchCache.set(ch, prepared);
  return prepared;
}

/**
 * Searches across every chapter of an open reflowable book (`.rbk`, `.epub`, `.fb2`, `.txt`),
 * returning chapter-ordered context snippets and per-chapter match counts.
 */
export function searchBookChapters(
  chapters: EpubChapter[],
  rawQuery: string,
  options: { maxHits?: number; snippetRadius?: number } = {}
): InBookSearchResult {
  const query = rawQuery.trim();
  const maxHits = options.maxHits ?? 250;
  const radius = options.snippetRadius ?? 48;

  if (!query) {
    return {
      query: '',
      totalHits: 0,
      truncated: false,
      hits: [],
      hitsByChapter: {},
    };
  }

  const needle = foldSearchText(query).replace(/\s+/g, ' ');
  if (!needle) {
    return {
      query,
      totalHits: 0,
      truncated: false,
      hits: [],
      hitsByChapter: {},
    };
  }

  const hits: InBookSearchHit[] = [];
  const hitsByChapter: Record<number, number> = {};
  let totalHits = 0;
  let truncated = false;

  for (let chIdx = 0; chIdx < chapters.length; chIdx++) {
    const ch = chapters[chIdx];
    const { plain, normalized, normToOrig } = getPreparedChapterSearch(ch);
    if (!plain) continue;
    let pos = 0;
    let occInChapter = 0;

    while (pos <= normalized.length - needle.length) {
      const found = normalized.indexOf(needle, pos);
      if (found === -1) break;

      totalHits++;
      hitsByChapter[chIdx] = (hitsByChapter[chIdx] ?? 0) + 1;

      if (hits.length < maxHits) {
        const origStart = normToOrig[found] ?? 0;
        const endNormIdx = found + needle.length - 1;
        const origEnd = (normToOrig[endNormIdx] ?? origStart) + 1;
        const snippetStart = Math.max(0, origStart - radius);
        const snippetEnd = Math.min(plain.length, origEnd + radius);

        let before = plain.slice(snippetStart, origStart);
        let after = plain.slice(origEnd, snippetEnd);
        if (snippetStart > 0) before = '…' + before.replace(/^\S*\s+/, '');
        if (snippetEnd < plain.length) after = after.replace(/\s+\S*$/, '') + '…';

        hits.push({
          globalIndex: hits.length,
          chapterIndex: chIdx,
          chapterTitle: ch.title || `Chapter ${chIdx + 1}`,
          occurrenceInChapter: occInChapter,
          matchStart: origStart,
          matchLength: Math.max(1, origEnd - origStart),
          snippetBefore: before,
          snippetMatch: plain.slice(origStart, origEnd),
          snippetAfter: after,
        });
      } else {
        truncated = true;
      }

      occInChapter++;
      pos = found + Math.max(1, needle.length);
    }
  }

  return {
    query,
    totalHits,
    truncated,
    hits,
    hitsByChapter,
  };
}

/**
 * Locates the best character range `[start, end)` for an annotation inside a chapter's plain
 * text, using `prefix_context` and `suffix_context` to disambiguate duplicate quotes.
 */
export function findBestAnnotationOffset(
  chapterText: string,
  quote: string,
  prefixContext: string,
  suffixContext: string
): { start: number; end: number } | null {
  const cleanQuote = quote.trim();
  if (!chapterText || !cleanQuote) return null;

  // 1. Exact candidate search first (handles exact whitespace matches fastest)
  const candidates: Array<{ start: number; end: number }> = [];
  let idx = 0;
  while (idx <= chapterText.length - cleanQuote.length) {
    const found = chapterText.indexOf(cleanQuote, idx);
    if (found === -1) break;
    candidates.push({ start: found, end: found + cleanQuote.length });
    idx = found + 1;
  }

  // 2. Fallback: whitespace-collapsed & diacritic-folded search when DOM whitespace differs slightly
  if (candidates.length === 0) {
    const collapsedNeedle = foldSearchText(cleanQuote).replace(/\s+/g, ' ').trim();
    if (!collapsedNeedle) return null;

    // Build whitespace-normalized text with map back to `chapterText` offsets
    let flat = '';
    const map: number[] = [];
    let lastWasSpace = true;
    for (let i = 0; i < chapterText.length; i++) {
      const ch = chapterText[i];
      if (/\s/.test(ch)) {
        if (!lastWasSpace) {
          flat += ' ';
          map.push(i);
          lastWasSpace = true;
        }
      } else {
        const folded = ch
          .normalize('NFD')
          .replace(/[\u0300-\u036f]/g, '')
          .toLowerCase();
        for (let k = 0; k < folded.length; k++) {
          flat += folded[k];
          map.push(i);
        }
        lastWasSpace = false;
      }
    }

    let pos = 0;
    while (pos <= flat.length - collapsedNeedle.length) {
      const found = flat.indexOf(collapsedNeedle, pos);
      if (found === -1) break;
      const origStart = map[found] ?? 0;
      const origEnd = (map[found + collapsedNeedle.length - 1] ?? origStart) + 1;
      candidates.push({ start: origStart, end: origEnd });
      pos = found + 1;
    }
  }

  if (candidates.length === 0) return null;
  if (candidates.length === 1) return candidates[0];

  const wantPrefix = prefixContext.replace(/\s+/g, ' ').trim();
  const wantSuffix = suffixContext.replace(/\s+/g, ' ').trim();
  let best = candidates[0];
  let bestScore = -1;

  for (const cand of candidates) {
    let score = 0;
    if (wantPrefix) {
      const actualPre = chapterText
        .slice(Math.max(0, cand.start - wantPrefix.length - 12), cand.start)
        .replace(/\s+/g, ' ')
        .trim();
      if (actualPre.endsWith(wantPrefix)) {
        score += wantPrefix.length * 3;
      } else {
        // Tail suffix overlap count
        let matched = 0;
        const maxLen = Math.min(actualPre.length, wantPrefix.length);
        for (let k = 1; k <= maxLen; k++) {
          if (actualPre[actualPre.length - k] === wantPrefix[wantPrefix.length - k]) matched++;
          else break;
        }
        score += matched;
      }
    }
    if (wantSuffix) {
      const actualSuf = chapterText
        .slice(cand.end, Math.min(chapterText.length, cand.end + wantSuffix.length + 12))
        .replace(/\s+/g, ' ')
        .trim();
      if (actualSuf.startsWith(wantSuffix)) {
        score += wantSuffix.length * 3;
      } else {
        let matched = 0;
        const maxLen = Math.min(actualSuf.length, wantSuffix.length);
        for (let k = 0; k < maxLen; k++) {
          if (actualSuf[k] === wantSuffix[k]) matched++;
          else break;
        }
        score += matched;
      }
    }
    if (score > bestScore) {
      bestScore = score;
      best = cand;
    }
  }

  return best;
}

// ---------------------------------------------------------------------------
// DOM Text-Node Overlay Helpers (for ReaderModal.svelte)
// ---------------------------------------------------------------------------

interface TextRun {
  node: Text;
  start: number;
  end: number;
}

function shouldSkipTextNode(node: Text): boolean {
  const parent = node.parentElement;
  if (!parent) return true;
  if (
    parent.closest(
      'script, style, button, .katex, .rbook-math-copy-btn, .rbook-math-label, .rbook-asset-placeholder, .rbook-facsimile-banner'
    )
  ) {
    return true;
  }
  return false;
}

function collectTextRuns(root: HTMLElement): { text: string; runs: TextRun[] } {
  const doc = root.ownerDocument;
  const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  const runs: TextRun[] = [];
  let text = '';
  let cur: Node | null;
  while ((cur = walker.nextNode())) {
    const t = cur as Text;
    if (!t.nodeValue || shouldSkipTextNode(t)) continue;
    const start = text.length;
    text += t.nodeValue;
    runs.push({ node: t, start, end: text.length });
  }
  return { text, runs };
}

/**
 * Unwraps any previously injected `<mark class="rbook-hl|rbook-search-hit">` nodes cleanly
 * and normalizes adjacent text nodes back to a pristine chapter DOM before re-applying.
 */
export function clearReaderMarks(root: HTMLElement, selector = 'mark.rbook-hl, mark.rbook-search-hit'): void {
  const marks = root.querySelectorAll<HTMLElement>(selector);
  marks.forEach((mark) => {
    const parent = mark.parentNode;
    if (!parent) return;
    while (mark.firstChild) {
      parent.insertBefore(mark.firstChild, mark);
    }
    parent.removeChild(mark);
  });
  root.normalize();
}

function wrapTextRange(
  runs: TextRun[],
  rangeStart: number,
  rangeEnd: number,
  createMark: (doc: Document, isFirstSegment: boolean) => HTMLElement
): HTMLElement | null {
  let firstMark: HTMLElement | null = null;
  // Walk backwards so splitting text nodes never invalidates earlier offsets in `runs`
  for (let i = runs.length - 1; i >= 0; i--) {
    const run = runs[i];
    if (run.end <= rangeStart || run.start >= rangeEnd) continue;
    if (!run.node.parentNode) continue;
    const localStart = Math.max(0, rangeStart - run.start);
    const localEnd = Math.min(run.node.length, rangeEnd - run.start);
    if (localEnd <= localStart) continue;

    let targetNode = run.node;
    if (localEnd < targetNode.length) {
      targetNode.splitText(localEnd);
    }
    if (localStart > 0) {
      targetNode = targetNode.splitText(localStart);
    }
    const isFirst = run.start <= rangeStart && rangeStart < run.end;
    const mark = createMark(targetNode.ownerDocument, isFirst);
    targetNode.parentNode?.insertBefore(mark, targetNode);
    mark.appendChild(targetNode);
    if (isFirst || !firstMark) {
      firstMark = mark;
    }
  }
  return firstMark;
}

/**
 * Applies saved passage highlights and live in-book search match highlights cleanly onto the
 * rendered `.epub-prose` DOM element without disturbing KaTeX equations or interactive buttons.
 */
export function applyReaderOverlays(
  root: HTMLElement,
  annotations: BookAnnotation[],
  activeAnnotationId: string | null,
  searchQuery: string,
  activeSearchOccurrence: number | null
): {
  activeSearchEl: HTMLElement | null;
  activeAnnotationEl: HTMLElement | null;
  searchMatchCount: number;
} {
  clearReaderMarks(root);

  let activeAnnotationEl: HTMLElement | null = null;

  // 1. Apply persisted chapter highlights (disambiguated by prefix/suffix context)
  if (annotations.length > 0) {
    // Re-collect runs per annotation so overlapping/adjacent highlights stay safe
    for (const ann of annotations) {
      const { text, runs } = collectTextRuns(root);
      const loc = findBestAnnotationOffset(text, ann.quote, ann.prefix_context, ann.suffix_context);
      if (!loc) continue;
      const isActive = ann.id === activeAnnotationId;
      const hasNote = ann.note.trim().length > 0;
      const mark = wrapTextRange(runs, loc.start, loc.end, (doc, isFirst) => {
        const el = doc.createElement('mark');
        el.className = `rbook-hl rbook-hl-${ann.color}${hasNote ? ' has-note' : ''}${isActive ? ' is-active' : ''}`;
        el.setAttribute('data-annotation-id', ann.id);
        el.setAttribute('role', 'button');
        el.setAttribute('tabindex', '0');
        if (hasNote && isFirst) {
          el.setAttribute('title', ann.note.trim());
        }
        return el;
      });
      if (isActive && mark) {
        activeAnnotationEl = mark;
      }
    }
  }

  // 2. Apply live in-book search highlights (diacritic- and case-insensitive)
  let activeSearchEl: HTMLElement | null = null;
  let searchMatchCount = 0;
  const cleanNeedle = foldSearchText(searchQuery.trim()).replace(/\s+/g, ' ');
  if (cleanNeedle) {
    const { text, runs } = collectTextRuns(root);
    const { normalized, normToOrig } = normalizeForSearchWithMap(text);
    const matches: Array<{ start: number; end: number; occ: number }> = [];
    let pos = 0;
    let occ = 0;
    while (pos <= normalized.length - cleanNeedle.length && matches.length < 300) {
      const found = normalized.indexOf(cleanNeedle, pos);
      if (found === -1) break;
      const origStart = normToOrig[found] ?? 0;
      const origEnd = (normToOrig[found + cleanNeedle.length - 1] ?? origStart) + 1;
      matches.push({ start: origStart, end: origEnd, occ });
      occ++;
      pos = found + Math.max(1, cleanNeedle.length);
    }
    searchMatchCount = matches.length;

    // Apply from end to start so text-node splits keep earlier character offsets valid
    for (let i = matches.length - 1; i >= 0; i--) {
      const m = matches[i];
      const isFocused = activeSearchOccurrence !== null && m.occ === activeSearchOccurrence;
      const mark = wrapTextRange(runs, m.start, m.end, (doc) => {
        const el = doc.createElement('mark');
        el.className = `rbook-search-hit${isFocused ? ' is-active' : ''}`;
        el.setAttribute('data-search-occ', String(m.occ));
        return el;
      });
      if (isFocused && mark) {
        activeSearchEl = mark;
      }
    }
  }

  return { activeSearchEl, activeAnnotationEl, searchMatchCount };
}

/**
 * Extracts selected passage text plus surrounding prefix/suffix context from a live `Selection`
 * inside `root` for creating a robustly anchored `BookAnnotation`.
 */
export function extractSelectionWithContext(
  root: HTMLElement,
  selection: Selection
): {
  quote: string;
  prefixContext: string;
  suffixContext: string;
  rect: DOMRect;
} | null {
  if (selection.rangeCount === 0 || selection.isCollapsed) return null;
  const range = selection.getRangeAt(0);
  if (!root.contains(range.commonAncestorContainer)) return null;

  const quote = selection.toString().replace(/\s+/g, ' ').trim();
  if (quote.length < 2) return null;

  const rect = range.getBoundingClientRect();
  if (rect.width === 0 && rect.height === 0) return null;

  let prefixContext = '';
  let suffixContext = '';
  try {
    const preRange = root.ownerDocument.createRange();
    preRange.selectNodeContents(root);
    preRange.setEnd(range.startContainer, range.startOffset);
    prefixContext = preRange.toString().replace(/\s+/g, ' ').slice(-48);

    const sufRange = root.ownerDocument.createRange();
    sufRange.selectNodeContents(root);
    sufRange.setStart(range.endContainer, range.endOffset);
    suffixContext = sufRange.toString().replace(/\s+/g, ' ').slice(0, 48);
  } catch {
    // Non-fatal: prefix/suffix context remains optional
  }

  return { quote, prefixContext, suffixContext, rect };
}

/** Computes a clean 0..100 integer completion percentage from a `ReadingProgress` record. */
export function computeReadingPercent(progress: ReadingProgress | null | undefined): number {
  if (!progress) return 0;
  if (typeof progress.progress_percent === 'number' && Number.isFinite(progress.progress_percent)) {
    return Math.round(Math.max(0, Math.min(100, progress.progress_percent)));
  }
  if (progress.total_pages && progress.total_pages > 0) {
    return Math.round(
      Math.max(0, Math.min(100, (Math.min(progress.pdf_page, progress.total_pages) / progress.total_pages) * 100))
    );
  }
  if (progress.total_chapters && progress.total_chapters > 0) {
    const scroll = Number.isFinite(progress.scroll_ratio)
      ? Math.max(0, Math.min(1, progress.scroll_ratio))
      : 0;
    const ch = Math.min(progress.chapter_index, Math.max(0, progress.total_chapters - 1));
    return Math.round(Math.max(0, Math.min(100, ((ch + scroll) / progress.total_chapters) * 100)));
  }
  return progress.chapter_index > 0 || progress.pdf_page > 1 ? 5 : 0;
}

export const HIGHLIGHT_COLORS: HighlightColor[] = ['yellow', 'green', 'blue', 'pink'];

/**
 * Returns a stable Svelte `{#key ...}` identity for `<ReaderModal>` so switching
 * directly between books or `.rpk` editions always tears down and remounts cleanly.
 */
export function readerModalInstanceKey(
  book: { file_sha256: string },
  rpkSource?: RpkReaderSource | null
): string {
  const sha = book.file_sha256.trim().toLowerCase();
  return rpkSource
    ? `${sha}::rpk::${rpkSource.rpkPath}#${rpkSource.editionId}`
    : `${sha}::local`;
}
