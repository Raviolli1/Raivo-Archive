export type FileIntakeKind = 'book' | 'rpk' | 'codec' | 'unsupported';

export interface ClassifiedDroppedFile {
  path: string;
  filename: string;
  extension: string;
  kind: FileIntakeKind;
  badgeLabel: string;
}

export interface PartitionedDroppedFiles {
  all: ClassifiedDroppedFile[];
  books: ClassifiedDroppedFile[];
  rpks: ClassifiedDroppedFile[];
  codecs: ClassifiedDroppedFile[];
  unsupported: ClassifiedDroppedFile[];
}

export const SUPPORTED_DROP_BADGES: readonly string[] = [
  '.rbk',
  '.rpk',
  '.epub',
  '.pdf',
  '.fb2',
  '.cbz',
  '.zdict',
  '.rnlm',
];

const BOOK_EXTENSIONS = new Set([
  'rbk',
  'rbook',
  'epub',
  'pdf',
  'fb2',
  'fb2.zip',
  'cbz',
  'cbr',
  'djvu',
  'mobi',
  'azw3',
  'txt',
]);

const CODEC_EXTENSIONS = new Set(['zdict', 'rnlm']);

/** Extracts the basename across both POSIX `/` and Windows `\` paths. */
export function extractFileBasename(rawPath: string): string {
  const cleaned = rawPath.trim().replace(/[\\/]+$/, '');
  const lastSlash = Math.max(cleaned.lastIndexOf('/'), cleaned.lastIndexOf('\\'));
  return lastSlash >= 0 ? cleaned.slice(lastSlash + 1) : cleaned;
}

/** Extracts the lowercase extension (preserving compound `.fb2.zip`). */
export function extractFileExtension(rawPath: string): string {
  const name = extractFileBasename(rawPath).toLowerCase();
  if (!name) return '';
  if (name.endsWith('.fb2.zip')) return 'fb2.zip';
  const dot = name.lastIndexOf('.');
  if (dot <= 0 || dot === name.length - 1) return '';
  return name.slice(dot + 1);
}

/** Classifies a dropped or OS-opened local file path into its Raivo Archive action bucket. */
export function classifyDroppedPath(rawPath: string): ClassifiedDroppedFile {
  const trimmed = rawPath.trim();
  const filename = extractFileBasename(trimmed);
  const extension = extractFileExtension(trimmed);

  let kind: FileIntakeKind = 'unsupported';
  if (extension === 'rpk') {
    kind = 'rpk';
  } else if (CODEC_EXTENSIONS.has(extension)) {
    kind = 'codec';
  } else if (BOOK_EXTENSIONS.has(extension)) {
    kind = 'book';
  }

  const badgeLabel =
    extension === 'rbook'
      ? 'RBK'
      : extension === 'fb2.zip'
        ? 'FB2'
        : extension
          ? extension.toUpperCase()
          : 'FILE';

  return {
    path: trimmed,
    filename: filename || trimmed,
    extension,
    kind,
    badgeLabel,
  };
}

/** Deduplicates paths in order and partitions them into books, `.rpk` packs, codecs, and unsupported files. */
export function partitionDroppedPaths(paths: readonly string[]): PartitionedDroppedFiles {
  const seen = new Set<string>();
  const all: ClassifiedDroppedFile[] = [];
  const books: ClassifiedDroppedFile[] = [];
  const rpks: ClassifiedDroppedFile[] = [];
  const codecs: ClassifiedDroppedFile[] = [];
  const unsupported: ClassifiedDroppedFile[] = [];

  for (const raw of paths) {
    const trimmed = raw.trim();
    if (!trimmed) continue;
    if (seen.has(trimmed)) continue;
    seen.add(trimmed);

    const item = classifyDroppedPath(trimmed);
    all.push(item);
    switch (item.kind) {
      case 'book':
        books.push(item);
        break;
      case 'rpk':
        rpks.push(item);
        break;
      case 'codec':
        codecs.push(item);
        break;
      default:
        unsupported.push(item);
        break;
    }
  }

  return { all, books, rpks, codecs, unsupported };
}

/**
 * Single-book drops or OS double-clicks auto-open directly in `ReaderModal`, unless an `.rpk`
 * solid pack was also opened in the same gesture (in which case `RpkBrowserModal` takes focus).
 */
export function shouldAutoOpenSingleBook(partition: PartitionedDroppedFiles): boolean {
  return partition.books.length === 1 && partition.rpks.length === 0;
}
