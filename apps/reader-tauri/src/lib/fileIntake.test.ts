import { describe, expect, it } from 'vitest';
import {
  SUPPORTED_DROP_BADGES,
  classifyDroppedPath,
  extractFileBasename,
  extractFileExtension,
  partitionDroppedPaths,
  shouldAutoOpenSingleBook,
} from './fileIntake';

describe('fileIntake path classification and partitioning', () => {
  it('extracts basenames and extensions across POSIX, Windows, and compound .fb2.zip paths', () => {
    expect(extractFileBasename('/home/reader/books/Euclid.rbk')).toBe('Euclid.rbk');
    expect(extractFileBasename('C:\\Users\\Ada\\Downloads\\WarAndPeace.fb2.zip')).toBe(
      'WarAndPeace.fb2.zip'
    );
    expect(extractFileExtension('C:\\Users\\Ada\\Downloads\\WarAndPeace.fb2.zip')).toBe('fb2.zip');
    expect(extractFileExtension('/tmp/DICT_EN_PROSE.ZDICT')).toBe('zdict');
    expect(extractFileExtension('/tmp/no_extension_file')).toBe('');
  });

  it('classifies books, .rpk packs, .zdict/.rnlm codecs, and unsupported files accurately', () => {
    expect(classifyDroppedPath('/books/shannon.rbk')).toMatchObject({
      kind: 'book',
      extension: 'rbk',
      badgeLabel: 'RBK',
    });
    expect(classifyDroppedPath('/books/legacy.rbook')).toMatchObject({
      kind: 'book',
      extension: 'rbook',
      badgeLabel: 'RBK',
    });
    expect(classifyDroppedPath('/packs/starter-v1.rpk')).toMatchObject({
      kind: 'rpk',
      extension: 'rpk',
      badgeLabel: 'RPK',
    });
    expect(classifyDroppedPath('/codecs/raivo-dict-en-prose-v1.zdict')).toMatchObject({
      kind: 'codec',
      extension: 'zdict',
      badgeLabel: 'ZDICT',
    });
    expect(classifyDroppedPath('C:\\codecs\\rwkv-int8.rnlm')).toMatchObject({
      kind: 'codec',
      extension: 'rnlm',
      badgeLabel: 'RNLM',
    });
    expect(classifyDroppedPath('/comics/akira.cbz').kind).toBe('book');
    expect(classifyDroppedPath('/docs/paper.PDF').kind).toBe('book');
    expect(classifyDroppedPath('/books/novel.fb2.zip')).toMatchObject({
      kind: 'book',
      badgeLabel: 'FB2',
    });
    expect(classifyDroppedPath('/tmp/installer.exe').kind).toBe('unsupported');
  });

  it('deduplicates, partitions batches, and decides single-book auto-open cleanly', () => {
    const singleBook = partitionDroppedPaths(['/books/shannon.rbk']);
    expect(singleBook.books).toHaveLength(1);
    expect(shouldAutoOpenSingleBook(singleBook)).toBe(true);

    const bookWithCodec = partitionDroppedPaths([
      '/books/shannon.rbk',
      '/codecs/raivo-dict-en-prose-v1.zdict',
    ]);
    expect(bookWithCodec.books).toHaveLength(1);
    expect(bookWithCodec.codecs).toHaveLength(1);
    expect(shouldAutoOpenSingleBook(bookWithCodec)).toBe(true);

    const bookWithRpk = partitionDroppedPaths(['/books/shannon.rbk', '/packs/starter.rpk']);
    expect(bookWithRpk.rpks).toHaveLength(1);
    expect(shouldAutoOpenSingleBook(bookWithRpk)).toBe(false);

    const batch = partitionDroppedPaths([
      '/books/one.epub',
      '/books/two.pdf',
      '/books/one.epub',
      '/codecs/model.rnlm',
      '/tmp/notes.docx',
      '   ',
    ]);
    expect(batch.all).toHaveLength(4);
    expect(batch.books).toHaveLength(2);
    expect(batch.codecs).toHaveLength(1);
    expect(batch.unsupported).toHaveLength(1);
    expect(shouldAutoOpenSingleBook(batch)).toBe(false);

    expect(SUPPORTED_DROP_BADGES).toContain('.rbk');
    expect(SUPPORTED_DROP_BADGES).toContain('.rpk');
    expect(SUPPORTED_DROP_BADGES).toContain('.zdict');
    expect(SUPPORTED_DROP_BADGES).toContain('.rnlm');
  });
});
