import { describe, expect, it } from 'vitest';
import {
  extractPdfPagePlainText,
  normalizeSelectionRects,
  searchPdfPages,
} from './pdfTools';

describe('pdfTools', () => {
  it('joins pdfjs text items while honoring hasEOL', () => {
    const text = extractPdfPagePlainText([
      { str: 'Shannon', hasEOL: false },
      { str: '1948', hasEOL: true },
      { str: 'Information', hasEOL: false },
      { str: 'theory.', hasEOL: false },
    ]);
    expect(text).toBe('Shannon 1948\nInformation theory.');
  });

  it('searches across multiple PDF pages case- and diacritic-insensitively', () => {
    const res = searchPdfPages(
      [
        { pageNumber: 1, text: 'Résumé of decentralized archives and café networks.' },
        { pageNumber: 4, text: 'A second resume appears here.' },
      ],
      'resume'
    );
    expect(res.totalHits).toBe(2);
    expect(res.hitsByPage).toEqual({ 1: 1, 4: 1 });
    expect(res.hits[0].pageNumber).toBe(1);
    expect(res.hits[0].snippetMatch).toBe('Résumé');
    expect(res.hits[1].pageNumber).toBe(4);
    expect(res.hits[1].occurrenceOnPage).toBe(0);
  });

  it('normalizes, clamps, merges, and filters zoom-invariant highlight rects', () => {
    const container = { left: 100, top: 200, width: 500, height: 1000 };
    const rects = normalizeSelectionRects(
      [
        // Outside left bound, should clamp x to 0
        { left: 80, top: 300, width: 120, height: 20 },
        // Adjacent fragment on same line -> merges into first rect
        { left: 201, top: 301, width: 99, height: 20 },
        // Tiny sub-pixel noise -> dropped
        { left: 150, top: 400, width: 0.1, height: 0.1 },
        // Separate second line extending beyond bottom bound -> clamped
        { left: 150, top: 1180, width: 200, height: 50 },
      ],
      container
    );
    expect(rects).toHaveLength(2);
    expect(rects[0].x).toBe(0);
    expect(rects[0].y).toBeCloseTo(0.1, 3);
    expect(rects[0].width).toBeCloseTo(0.4, 3);
    expect(rects[1].x).toBeCloseTo(0.1, 3);
    expect(rects[1].y).toBeCloseTo(0.98, 3);
    expect(rects[1].height).toBeCloseTo(0.02, 3);
  });

  it('returns empty array for zero-size container or 64-rect cap', () => {
    expect(
      normalizeSelectionRects([{ left: 0, top: 0, width: 10, height: 10 }], {
        left: 0,
        top: 0,
        width: 0,
        height: 100,
      })
    ).toEqual([]);

    const many = Array.from({ length: 80 }, (_, i) => ({
      left: 10,
      top: i * 12,
      width: 50,
      height: 8,
    }));
    const capped = normalizeSelectionRects(many, {
      left: 0,
      top: 0,
      width: 200,
      height: 1000,
    });
    expect(capped.length).toBeLessThanOrEqual(64);
  });
});
