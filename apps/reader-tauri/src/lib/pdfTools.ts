/**
 * Pure TypeScript PDF text extraction, diacritic-insensitive multi-page search,
 * and zoom-invariant [0..1] highlight rectangle normalization helpers.
 */
import { foldSearchText, normalizeForSearchWithMap } from './readerTools';
import type { PdfHighlightRect } from './types';

export interface PdfPageText {
  pageNumber: number;
  text: string;
}

export interface PdfSearchHit {
  globalIndex: number;
  pageNumber: number;
  occurrenceOnPage: number;
  matchStart: number;
  matchLength: number;
  snippetBefore: string;
  snippetMatch: string;
  snippetAfter: string;
}

export interface PdfSearchResult {
  query: string;
  totalHits: number;
  truncated: boolean;
  hits: PdfSearchHit[];
  hitsByPage: Record<number, number>;
}

/**
 * Joins `pdfjs-dist` text content items into readable plain text while respecting `hasEOL`.
 */
export function extractPdfPagePlainText(
  items: ReadonlyArray<{ str?: string; hasEOL?: boolean }>
): string {
  let out = '';
  for (const item of items) {
    const piece = typeof item.str === 'string' ? item.str : '';
    if (piece) {
      if (out && !out.endsWith('\n') && !out.endsWith(' ') && !piece.startsWith(' ')) {
        out += ' ';
      }
      out += piece;
    }
    if (item.hasEOL && out && !out.endsWith('\n')) {
      out += '\n';
    }
  }
  return out
    .replace(/[ \t]+/g, ' ')
    .replace(/ *\n */g, '\n')
    .trim();
}

interface PreparedPdfPageSearch {
  text: string;
  plain: string;
  normalized: string;
  normToOrig: number[];
}

const pdfPageSearchCache = new WeakMap<PdfPageText, PreparedPdfPageSearch>();

function getPreparedPdfPageSearch(page: PdfPageText): PreparedPdfPageSearch {
  const cached = pdfPageSearchCache.get(page);
  if (cached && cached.text === page.text) return cached;
  const plain = page.text.replace(/\s+/g, ' ').trim();
  const { normalized, normToOrig } = plain
    ? normalizeForSearchWithMap(plain)
    : { normalized: '', normToOrig: [] };
  const prepared: PreparedPdfPageSearch = {
    text: page.text,
    plain,
    normalized,
    normToOrig,
  };
  pdfPageSearchCache.set(page, prepared);
  return prepared;
}

/**
 * Searches across indexed PDF pages using case- and diacritic-insensitive matching.
 */
export function searchPdfPages(
  pages: ReadonlyArray<PdfPageText>,
  rawQuery: string,
  options: { maxHits?: number; snippetRadius?: number } = {}
): PdfSearchResult {
  const query = rawQuery.trim();
  const maxHits = options.maxHits ?? 250;
  const radius = options.snippetRadius ?? 48;
  if (!query) {
    return { query: '', totalHits: 0, truncated: false, hits: [], hitsByPage: {} };
  }
  const needle = foldSearchText(query).replace(/\s+/g, ' ');
  if (!needle) {
    return { query, totalHits: 0, truncated: false, hits: [], hitsByPage: {} };
  }

  const hits: PdfSearchHit[] = [];
  const hitsByPage: Record<number, number> = {};
  let totalHits = 0;
  let truncated = false;

  for (const page of pages) {
    const { plain, normalized, normToOrig } = getPreparedPdfPageSearch(page);
    if (!plain) continue;
    let pos = 0;
    let occ = 0;
    while (pos <= normalized.length - needle.length) {
      const found = normalized.indexOf(needle, pos);
      if (found === -1) break;
      totalHits++;
      hitsByPage[page.pageNumber] = (hitsByPage[page.pageNumber] ?? 0) + 1;
      if (hits.length < maxHits) {
        const origStart = normToOrig[found] ?? 0;
        const origEnd = (normToOrig[found + needle.length - 1] ?? origStart) + 1;
        const snipStart = Math.max(0, origStart - radius);
        const snipEnd = Math.min(plain.length, origEnd + radius);
        let before = plain.slice(snipStart, origStart);
        let after = plain.slice(origEnd, snipEnd);
        if (snipStart > 0) before = '…' + before.replace(/^\S*\s+/, '');
        if (snipEnd < plain.length) after = after.replace(/\s+\S*$/, '') + '…';
        hits.push({
          globalIndex: hits.length,
          pageNumber: page.pageNumber,
          occurrenceOnPage: occ,
          matchStart: origStart,
          matchLength: Math.max(1, origEnd - origStart),
          snippetBefore: before,
          snippetMatch: plain.slice(origStart, origEnd),
          snippetAfter: after,
        });
      } else {
        truncated = true;
      }
      occ++;
      pos = found + Math.max(1, needle.length);
    }
  }

  return { query, totalHits, truncated, hits, hitsByPage };
}

interface RectLike {
  left: number;
  top: number;
  width: number;
  height: number;
}

/**
 * Converts DOM selection client rects into zoom-invariant `[0, 1]` PDF highlight rects,
 * clamping to page bounds, dropping sub-pixel noise (`< 0.0005`), merging adjacent same-line
 * fragments, and capping at 64 rectangles.
 */
export function normalizeSelectionRects(
  clientRects: ReadonlyArray<RectLike>,
  containerRect: RectLike
): PdfHighlightRect[] {
  if (!containerRect || containerRect.width <= 0 || containerRect.height <= 0) {
    return [];
  }

  const raw: PdfHighlightRect[] = [];
  for (const r of clientRects) {
    if (!Number.isFinite(r.left) || !Number.isFinite(r.top)) continue;
    const x1 = Math.max(0, Math.min(1, (r.left - containerRect.left) / containerRect.width));
    const y1 = Math.max(0, Math.min(1, (r.top - containerRect.top) / containerRect.height));
    const x2 = Math.max(
      0,
      Math.min(1, (r.left + r.width - containerRect.left) / containerRect.width)
    );
    const y2 = Math.max(
      0,
      Math.min(1, (r.top + r.height - containerRect.top) / containerRect.height)
    );
    const width = x2 - x1;
    const height = y2 - y1;
    if (width >= 0.0005 && height >= 0.0005) {
      raw.push({
        x: +x1.toFixed(5),
        y: +y1.toFixed(5),
        width: +width.toFixed(5),
        height: +height.toFixed(5),
      });
    }
  }

  // Merge adjacent/overlapping rectangles sharing the same horizontal line band.
  raw.sort((a, b) => (Math.abs(a.y - b.y) < 0.008 ? a.x - b.x : a.y - b.y));
  const merged: PdfHighlightRect[] = [];
  for (const rect of raw) {
    const prev = merged[merged.length - 1];
    if (
      prev &&
      Math.abs(prev.y - rect.y) < 0.008 &&
      Math.abs(prev.height - rect.height) < 0.012 &&
      rect.x <= prev.x + prev.width + 0.004
    ) {
      const right = Math.max(prev.x + prev.width, rect.x + rect.width);
      const bottom = Math.max(prev.y + prev.height, rect.y + rect.height);
      prev.x = Math.min(prev.x, rect.x);
      prev.y = Math.min(prev.y, rect.y);
      prev.width = +(right - prev.x).toFixed(5);
      prev.height = +(bottom - prev.y).toFixed(5);
    } else {
      merged.push({ ...rect });
    }
    if (merged.length >= 64) break;
  }

  return merged;
}
