import { describe, expect, it } from 'vitest';
import {
  extractLibraryTaxonomies,
  filterAndSortLibraryBooks,
  groupLibraryBooksBySeries,
} from './libraryTools';
import type { CachedBookEntry, ReadingProgress } from './types';

function makeBook(overrides: Partial<CachedBookEntry> & { file_sha256: string; title: string }): CachedBookEntry {
  return {
    work_cluster_id: null,
    author: 'Unknown',
    format: 'epub',
    language: 'en',
    year: 2020,
    size_bytes: 1000,
    bt2_merkle_root: null,
    v2_infohash: null,
    v2_torrent_path: null,
    file_path: '/tmp/book.epub',
    acquired_at: 100,
    last_accessed_at: 100,
    pinned_by_user: false,
    seeding_active: false,
    bytes_uploaded: 0,
    source_tier: 'local-import',
    ...overrides,
  };
}

describe('libraryTools', () => {
  const books: CachedBookEntry[] = [
    makeBook({
      file_sha256: 'aaa',
      title: 'Dune Messiah',
      author: 'Frank Herbert',
      year: 1969,
      size_bytes: 400_000,
      last_accessed_at: 200,
      reading_status: 'want_to_read',
      shelves: ['Sci-Fi'],
      tags: ['classic', 'desert'],
      series_name: 'Dune Chronicles',
      series_index: 2,
    }),
    makeBook({
      file_sha256: 'bbb',
      title: 'Dune',
      author: 'Frank Herbert',
      year: 1965,
      size_bytes: 900_000,
      last_accessed_at: 500,
      pinned_by_user: true,
      reading_status: 'reading',
      shelves: ['Sci-Fi', 'Favorites'],
      tags: ['Classic'],
      series_name: 'Dune Chronicles',
      series_index: 1,
      isbn13: '9780441172719',
    }),
    makeBook({
      file_sha256: 'ccc',
      title: 'Dune Prequel Notes',
      author: 'Frank Herbert',
      year: 1972,
      format: 'pdf',
      reading_status: 'unread',
      series_name: 'dune chronicles',
      series_index: null,
    }),
    makeBook({
      file_sha256: 'ddd',
      title: 'Dune Novella 1.5',
      author: 'Frank Herbert',
      year: 1970,
      reading_status: 'finished',
      series_name: 'Dune Chronicles',
      series_index: 1.5,
    }),
    makeBook({
      file_sha256: 'eee',
      title: 'Operating Systems',
      author: 'Andrew Tanenbaum',
      year: 2015,
      format: 'pdf',
      size_bytes: 2_000_000,
      reading_status: 'reading',
      shelves: ['Textbooks'],
      tags: ['systems'],
      doi: '10.1000/os',
    }),
  ];

  const progressMap: Record<string, ReadingProgress> = {
    bbb: { file_sha256: 'bbb', chapter_index: 2, pdf_page: 1, scroll_ratio: 0.5, progress_percent: 42, updated_at: 10 },
    eee: { file_sha256: 'eee', chapter_index: 0, pdf_page: 80, scroll_ratio: 0, progress_percent: 80, updated_at: 20 },
  };

  it('extracts sorted unique taxonomies and status counts', () => {
    const tax = extractLibraryTaxonomies(books, ['Reading List', 'sci-fi']);
    expect(tax.shelves).toEqual(['Favorites', 'Reading List', 'sci-fi', 'Textbooks']);
    expect(tax.tags).toEqual(['classic', 'desert', 'systems']);
    expect(tax.formats).toEqual(['epub', 'pdf']);
    expect(tax.statusCounts).toEqual({
      unread: 1,
      want_to_read: 1,
      reading: 2,
      finished: 1,
    });
  });

  it('filters by status, shelf, tag, format, and search text including ISBN/DOI', () => {
    expect(
      filterAndSortLibraryBooks(books, progressMap, {
        search: '9780441172719',
        status: 'all',
        shelf: null,
        tag: null,
        format: null,
        sort: 'recent',
      }).map((b) => b.file_sha256)
    ).toEqual(['bbb']);

    expect(
      filterAndSortLibraryBooks(books, progressMap, {
        search: '',
        status: 'reading',
        shelf: 'Sci-Fi',
        tag: 'classic',
        format: 'epub',
        sort: 'title',
      }).map((b) => b.file_sha256)
    ).toEqual(['bbb']);

    expect(
      filterAndSortLibraryBooks(books, progressMap, {
        search: '10.1000/os',
        status: 'all',
        shelf: null,
        tag: null,
        format: 'pdf',
        sort: 'progress',
      }).map((b) => b.file_sha256)
    ).toEqual(['eee']);
  });

  it('sorts by progress, year, size, and title', () => {
    const byProg = filterAndSortLibraryBooks(books, progressMap, {
      search: '',
      status: 'all',
      shelf: null,
      tag: null,
      format: null,
      sort: 'progress',
    });
    expect(byProg.slice(0, 2).map((b) => b.file_sha256)).toEqual(['eee', 'bbb']);

    const bySize = filterAndSortLibraryBooks(books, progressMap, {
      search: '',
      status: 'all',
      shelf: null,
      tag: null,
      format: null,
      sort: 'size_desc',
    });
    expect(bySize[0].file_sha256).toBe('eee');
  });

  it('groups series case-insensitively and orders numeric indices before null', () => {
    const grouped = groupLibraryBooksBySeries(books);
    expect(grouped.seriesGroups).toHaveLength(1);
    expect(grouped.seriesGroups[0].seriesName).toBe('Dune Chronicles');
    expect(grouped.seriesGroups[0].books.map((b) => b.file_sha256)).toEqual([
      'bbb',
      'ddd',
      'aaa',
      'ccc',
    ]);
    expect(grouped.standalone.map((b) => b.file_sha256)).toEqual(['eee']);
  });
});
