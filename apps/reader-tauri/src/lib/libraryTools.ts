/**
 * Pure TypeScript Personal Library filtering, sorting, taxonomy extraction, and series grouping.
 */
import type { CachedBookEntry, ReadingProgress, ReadingStatus } from './types';

export type LibrarySortMode =
  | 'recent'
  | 'title'
  | 'author'
  | 'year_desc'
  | 'progress'
  | 'size_desc';

export interface LibraryFilterOptions {
  search: string;
  status: 'all' | ReadingStatus;
  shelf: string | null;
  tag: string | null;
  format: string | null;
  sort: LibrarySortMode;
  groupBySeries?: boolean;
}

export interface LibrarySeriesGroup {
  seriesName: string;
  books: CachedBookEntry[];
}

export interface LibraryGroupedResult {
  seriesGroups: LibrarySeriesGroup[];
  standalone: CachedBookEntry[];
}

export interface LibraryTaxonomies {
  shelves: string[];
  tags: string[];
  formats: string[];
  statusCounts: Record<ReadingStatus, number>;
}

function effectiveProgressPct(
  book: CachedBookEntry,
  progressMap: Record<string, ReadingProgress>
): number {
  const p = progressMap[book.file_sha256.toLowerCase()];
  if (!p) return 0;
  if (typeof p.progress_percent === 'number' && Number.isFinite(p.progress_percent)) {
    return Math.max(0, Math.min(100, p.progress_percent));
  }
  if (p.total_pages && p.total_pages > 0) {
    return Math.max(0, Math.min(100, (p.pdf_page / p.total_pages) * 100));
  }
  if (p.total_chapters && p.total_chapters > 0) {
    return Math.max(0, Math.min(100, ((p.chapter_index + p.scroll_ratio) / p.total_chapters) * 100));
  }
  return 0;
}

function effectiveStatus(book: CachedBookEntry): ReadingStatus {
  return book.reading_status ?? 'unread';
}

function uniqueSorted(values: string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of values) {
    const clean = raw.trim();
    if (!clean) continue;
    const key = clean.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(clean);
  }
  out.sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));
  return out;
}

export function extractLibraryTaxonomies(
  books: CachedBookEntry[],
  customShelves: string[] = []
): LibraryTaxonomies {
  const shelvesRaw: string[] = [...customShelves];
  const tagsRaw: string[] = [];
  const formatsRaw: string[] = [];
  const statusCounts: Record<ReadingStatus, number> = {
    unread: 0,
    want_to_read: 0,
    reading: 0,
    finished: 0,
  };

  for (const b of books) {
    statusCounts[effectiveStatus(b)]++;
    if (b.shelves) shelvesRaw.push(...b.shelves);
    if (b.tags) tagsRaw.push(...b.tags);
    if (b.format.trim()) formatsRaw.push(b.format.trim().toLowerCase());
  }

  return {
    shelves: uniqueSorted(shelvesRaw),
    tags: uniqueSorted(tagsRaw),
    formats: uniqueSorted(formatsRaw),
    statusCounts,
  };
}

export function filterAndSortLibraryBooks(
  books: CachedBookEntry[],
  progressMap: Record<string, ReadingProgress>,
  opts: LibraryFilterOptions
): CachedBookEntry[] {
  const q = opts.search.trim().toLowerCase();
  const shelfKey = opts.shelf?.trim().toLowerCase() || null;
  const tagKey = opts.tag?.trim().toLowerCase() || null;
  const fmtKey = opts.format?.trim().toLowerCase() || null;

  const filtered = books.filter((b) => {
    if (opts.status !== 'all' && effectiveStatus(b) !== opts.status) {
      return false;
    }
    if (shelfKey && !(b.shelves ?? []).some((s) => s.toLowerCase() === shelfKey)) {
      return false;
    }
    if (tagKey && !(b.tags ?? []).some((tg) => tg.toLowerCase() === tagKey)) {
      return false;
    }
    if (fmtKey && b.format.trim().toLowerCase() !== fmtKey) {
      return false;
    }
    if (q) {
      const hay = [
        b.title,
        b.author ?? '',
        b.series_name ?? '',
        b.isbn13 ?? '',
        b.doi ?? '',
        b.format,
        ...(b.shelves ?? []),
        ...(b.tags ?? []),
      ]
        .join(' ')
        .toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });

  const sorted = [...filtered];
  sorted.sort((a, b) => {
    switch (opts.sort) {
      case 'title':
        return a.title.toLowerCase().localeCompare(b.title.toLowerCase());
      case 'author': {
        const aa = (a.author ?? 'zzzz').toLowerCase();
        const ba = (b.author ?? 'zzzz').toLowerCase();
        return aa.localeCompare(ba) || a.title.toLowerCase().localeCompare(b.title.toLowerCase());
      }
      case 'year_desc': {
        const ay = a.year ?? -99999;
        const by = b.year ?? -99999;
        return by - ay || a.title.toLowerCase().localeCompare(b.title.toLowerCase());
      }
      case 'progress': {
        const ap = effectiveProgressPct(a, progressMap);
        const bp = effectiveProgressPct(b, progressMap);
        return bp - ap || b.last_accessed_at - a.last_accessed_at;
      }
      case 'size_desc':
        return b.size_bytes - a.size_bytes || a.title.toLowerCase().localeCompare(b.title.toLowerCase());
      case 'recent':
      default:
        return (
          Number(b.pinned_by_user) - Number(a.pinned_by_user) ||
          b.last_accessed_at - a.last_accessed_at ||
          a.title.toLowerCase().localeCompare(b.title.toLowerCase())
        );
    }
  });
  return sorted;
}

export function groupLibraryBooksBySeries(books: CachedBookEntry[]): LibraryGroupedResult {
  const groups = new Map<string, { display: string; books: CachedBookEntry[] }>();
  const standalone: CachedBookEntry[] = [];

  for (const b of books) {
    const rawSeries = b.series_name?.trim();
    if (!rawSeries) {
      standalone.push(b);
      continue;
    }
    const key = rawSeries.toLowerCase();
    const existing = groups.get(key);
    if (existing) {
      existing.books.push(b);
    } else {
      groups.set(key, { display: rawSeries, books: [b] });
    }
  }

  const seriesGroups: LibrarySeriesGroup[] = [...groups.values()]
    .map((g) => ({
      seriesName: g.display,
      books: [...g.books].sort((a, b) => {
        const ai = typeof a.series_index === 'number' && Number.isFinite(a.series_index)
          ? a.series_index
          : Number.POSITIVE_INFINITY;
        const bi = typeof b.series_index === 'number' && Number.isFinite(b.series_index)
          ? b.series_index
          : Number.POSITIVE_INFINITY;
        if (ai !== bi) return ai - bi;
        return a.title.toLowerCase().localeCompare(b.title.toLowerCase());
      }),
    }))
    .sort((a, b) => a.seriesName.toLowerCase().localeCompare(b.seriesName.toLowerCase()));

  return { seriesGroups, standalone };
}
