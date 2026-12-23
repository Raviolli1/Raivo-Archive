import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import {
  computeReadingPercent,
  extractPlainTextFromChapterHtml,
  findBestAnnotationOffset,
  foldSearchText,
  normalizeForSearchWithMap,
  readerModalInstanceKey,
  searchBookChapters,
} from './readerTools';
import type { EpubChapter, ReadingProgress } from './types';

function makeChapter(index: number, title: string, body_html: string): EpubChapter {
  return {
    index,
    id: `ch-${index + 1}`,
    title,
    href: `ch${index + 1}.xhtml`,
    body_html,
    word_count: body_html.split(/\s+/).filter(Boolean).length,
  };
}

describe('readerTools search & diacritic folding', () => {
  it('folds case and Unicode diacritics with exact 1:1 original index mapping', () => {
    const raw = 'Café Résumé naïve — ÉCOLE';
    const { normalized, normToOrig } = normalizeForSearchWithMap(raw);
    expect(normalized).toBe('cafe resume naive — ecole');
    expect(normToOrig.length).toBe(normalized.length);
    expect(raw[normToOrig[0]]).toBe('C');
    expect(raw[normToOrig[3]]).toBe('é');
    expect(foldSearchText('CAFÉ')).toBe('cafe');
  });

  it('extracts plain text cleanly while skipping KaTeX, scripts, and copy buttons', () => {
    const html = `
      <h1>Chapter One</h1>
      <p>Shannon wrote about <em>information</em> entropy.</p>
      <div class="rbook-math-block rbook-math-rendered">
        <span class="katex"><span class="katex-mathml">H(X) hidden mathml</span></span>
        <button class="rbook-math-copy-btn">TeX</button>
      </div>
      <p>Second paragraph mentions café entropy again.</p>
    `;
    const plain = extractPlainTextFromChapterHtml(html);
    expect(plain).toContain('Shannon wrote about information entropy.');
    expect(plain).toContain('café entropy again.');
    expect(plain).not.toContain('hidden mathml');
    expect(plain).not.toContain('TeX');
  });

  it('searches across multiple chapters with diacritic folding, hit counts, and snippets', () => {
    const chapters: EpubChapter[] = [
      makeChapter(
        0,
        'Introduction',
        '<p>At the Parisian café, Shannon pondered entropy and channel capacity.</p><p>Another CAFE note appeared later.</p>'
      ),
      makeChapter(
        1,
        'Multilingual Appendix',
        '<p>Ελληνικά and русский текст sit beside café au lait in chapter two.</p>'
      ),
    ];

    const res = searchBookChapters(chapters, 'cafe');
    expect(res.totalHits).toBe(3);
    expect(res.hits).toHaveLength(3);
    expect(res.hitsByChapter[0]).toBe(2);
    expect(res.hitsByChapter[1]).toBe(1);

    expect(res.hits[0].chapterIndex).toBe(0);
    expect(res.hits[0].occurrenceInChapter).toBe(0);
    expect(res.hits[0].snippetMatch).toBe('café');

    expect(res.hits[1].chapterIndex).toBe(0);
    expect(res.hits[1].occurrenceInChapter).toBe(1);
    expect(res.hits[1].snippetMatch).toBe('CAFE');

    expect(res.hits[2].chapterIndex).toBe(1);
    expect(res.hits[2].occurrenceInChapter).toBe(0);
    expect(res.hits[2].snippetMatch).toBe('café');

    // Empty / whitespace queries return empty hits
    expect(searchBookChapters(chapters, '   ').totalHits).toBe(0);
  });
});

describe('readerTools passage highlight anchoring', () => {
  it('disambiguates repeated quotes using prefix and suffix context', () => {
    const text =
      'Alpha start: the fundamental theorem holds here. Beta middle: the fundamental theorem holds in silence. Gamma end: the fundamental theorem holds forever.';
    const quote = 'the fundamental theorem holds';

    const locMiddle = findBestAnnotationOffset(text, quote, 'Beta middle: ', ' in silence.');
    expect(locMiddle).not.toBeNull();
    expect(text.slice(locMiddle!.start, locMiddle!.end)).toBe(quote);
    expect(text.slice(locMiddle!.end, locMiddle!.end + 12)).toBe(' in silence.');

    const locEnd = findBestAnnotationOffset(text, quote, 'Gamma end: ', ' forever.');
    expect(locEnd).not.toBeNull();
    expect(locEnd!.start).toBeGreaterThan(locMiddle!.start);
    expect(text.slice(locEnd!.end)).toBe(' forever.');
  });

  it('matches quotes even when DOM whitespace or diacritics vary slightly', () => {
    const text = 'Inside the   grand\n\tcafé we found   quiet clarity.';
    const loc = findBestAnnotationOffset(text, 'grand cafe we found quiet', 'Inside the', 'clarity');
    expect(loc).not.toBeNull();
    expect(text.slice(loc!.start, loc!.end)).toContain('café');
    expect(text.slice(loc!.start, loc!.end)).toContain('quiet');
  });
});

describe('readerTools computeReadingPercent', () => {
  it('computes accurate percentages from explicit percent, PDF pages, chapters, and fallbacks', () => {
    expect(computeReadingPercent(null)).toBe(0);

    const explicit: ReadingProgress = {
      file_sha256: 'abc',
      chapter_index: 1,
      pdf_page: 1,
      scroll_ratio: 0.2,
      total_chapters: 5,
      total_pages: null,
      progress_percent: 63.6,
      updated_at: 100,
    };
    expect(computeReadingPercent(explicit)).toBe(64);

    const pdfProg: ReadingProgress = {
      file_sha256: 'abc',
      chapter_index: 0,
      pdf_page: 15,
      scroll_ratio: 0,
      total_chapters: null,
      total_pages: 60,
      progress_percent: null,
      updated_at: 100,
    };
    expect(computeReadingPercent(pdfProg)).toBe(25);

    const chapterProg: ReadingProgress = {
      file_sha256: 'abc',
      chapter_index: 2,
      pdf_page: 1,
      scroll_ratio: 0.5,
      total_chapters: 5,
      total_pages: null,
      progress_percent: null,
      updated_at: 100,
    };
    expect(computeReadingPercent(chapterProg)).toBe(50);

    const legacyProg: ReadingProgress = {
      file_sha256: 'abc',
      chapter_index: 2,
      pdf_page: 1,
      scroll_ratio: 0,
      total_chapters: null,
      total_pages: null,
      progress_percent: null,
      updated_at: 100,
    };
    expect(computeReadingPercent(legacyProg)).toBe(5);
  });
});

describe('readerModalInstanceKey & App.svelte keying guard', () => {
  it('distinguishes books by sha256, local vs rpk source, and rpk editionId', () => {
    const kA = readerModalInstanceKey({ file_sha256: 'AAAA' }, null);
    const kB = readerModalInstanceKey({ file_sha256: 'BBBB' }, null);
    const kALocalLower = readerModalInstanceKey({ file_sha256: ' aaaa ' }, null);
    const kARpk1 = readerModalInstanceKey(
      { file_sha256: 'AAAA' },
      { rpkPath: '/packs/one.rpk', editionId: 'ed-1' }
    );
    const kARpk2 = readerModalInstanceKey(
      { file_sha256: 'AAAA' },
      { rpkPath: '/packs/one.rpk', editionId: 'ed-2' }
    );

    expect(kA).toBe(kALocalLower);
    expect(kA).not.toBe(kB);
    expect(kA).not.toBe(kARpk1);
    expect(kARpk1).not.toBe(kARpk2);
  });

  it('keeps <ReaderModal> wrapped in {#key readerModalInstanceKey(...)} in App.svelte', () => {
    const thisDir = path.dirname(fileURLToPath(import.meta.url));
    const appPath = path.resolve(thisDir, '../App.svelte');
    const source = fs.readFileSync(appPath, 'utf8');
    expect(source).toMatch(
      /\{#key\s+readerModalInstanceKey\(\s*openReaderBook\s*,\s*openReaderRpk\s*\)\}\s*<ReaderModal\b/
    );
    expect(source).toMatch(
      /\{#key\s+editingMetaBook\.file_sha256\s*\}\s*<BookMetadataModal\b/
    );
  });
});
