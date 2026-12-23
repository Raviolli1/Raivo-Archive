export type ReaderTheme = 'paper' | 'sepia' | 'night';
export type FontPreset = 'serif' | 'sans' | 'dyslexic' | 'cjk' | 'mono';
export type ColumnWidth = 'narrow' | 'medium' | 'wide';
export type ReaderMode = 'reflowable' | 'pdf' | 'cbz' | 'external' | 'unsupported';

/**
 * Exact non-executable ebook format allowlist permitted for OS system-reader launch.
 * Mirrors `reader_core::SAFE_EXTERNAL_BOOK_EXTENSIONS` (plus known ebook aliases).
 */
const SAFE_REFLOWABLE_FORMATS = new Set([
  'rbk',
  'rbook',
  'epub',
  'fb2',
  'fb2.zip',
  'txt',
  'text',
  'md',
  'markdown',
]);

const SAFE_EXTERNAL_ONLY_FORMATS = new Set([
  'djvu',
  'djv',
  'mobi',
  'prc',
  'azw3',
  'azw',
  'cbr',
]);

function normalizeFormatToken(fmtRaw: string): string {
  const clean = fmtRaw.trim().replace(/^\.+/, '').toLowerCase();
  if (!clean || clean.includes('..') || /[\\/\0\s]/.test(clean)) {
    return '';
  }
  return clean;
}

/** Returns `true` only for verified non-executable ebook formats safe to open in a system viewer. */
export function isSafeExternalBookFormat(fmtRaw: string): boolean {
  const fmt = normalizeFormatToken(fmtRaw);
  return (
    fmt === 'pdf' ||
    fmt === 'cbz' ||
    SAFE_REFLOWABLE_FORMATS.has(fmt) ||
    SAFE_EXTERNAL_ONLY_FORMATS.has(fmt)
  );
}

export const PREFS_STORAGE_KEY = 'raivo.reader.prefs.v1';

export interface PersistedReaderPrefs {
  theme: ReaderTheme;
  fontSize: number;
  fontPreset: FontPreset;
  lineHeight: number;
  columnWidth: ColumnWidth;
  spreadMode: boolean;
}

export const DEFAULT_READER_PREFS: PersistedReaderPrefs = {
  theme: 'paper',
  fontSize: 18,
  fontPreset: 'serif',
  lineHeight: 1.75,
  columnWidth: 'medium',
  spreadMode: false,
};

function defaultStorage(): Storage | null {
  if (typeof localStorage === 'undefined') return null;
  return localStorage;
}

/** Loads and sanitizes persisted reader typography preferences with safe defaults. */
export function loadReaderPrefs(
  storage: Pick<Storage, 'getItem'> | null = defaultStorage()
): PersistedReaderPrefs {
  if (!storage) return { ...DEFAULT_READER_PREFS };
  try {
    const raw = storage.getItem(PREFS_STORAGE_KEY);
    if (!raw) return { ...DEFAULT_READER_PREFS };
    const parsed = JSON.parse(raw) as Partial<PersistedReaderPrefs>;
    const theme: ReaderTheme =
      parsed.theme === 'sepia' || parsed.theme === 'night' ? parsed.theme : 'paper';
    const fontSize =
      typeof parsed.fontSize === 'number' && Number.isFinite(parsed.fontSize)
        ? Math.max(14, Math.min(28, Math.round(parsed.fontSize)))
        : 18;
    const fontPreset: FontPreset =
      parsed.fontPreset === 'sans' ||
      parsed.fontPreset === 'dyslexic' ||
      parsed.fontPreset === 'cjk' ||
      parsed.fontPreset === 'mono'
        ? parsed.fontPreset
        : 'serif';
    const lineHeight =
      parsed.lineHeight === 1.45 || parsed.lineHeight === 1.75 || parsed.lineHeight === 2.05
        ? parsed.lineHeight
        : 1.75;
    const columnWidth: ColumnWidth =
      parsed.columnWidth === 'narrow' || parsed.columnWidth === 'wide'
        ? parsed.columnWidth
        : 'medium';
    return {
      theme,
      fontSize,
      fontPreset,
      lineHeight,
      columnWidth,
      spreadMode: Boolean(parsed.spreadMode),
    };
  } catch {
    return { ...DEFAULT_READER_PREFS };
  }
}

/** Persists reader typography preferences without throwing on restricted storage environments. */
export function saveReaderPrefs(
  prefs: PersistedReaderPrefs,
  storage: Pick<Storage, 'setItem'> | null = defaultStorage()
): void {
  if (!storage) return;
  try {
    storage.setItem(PREFS_STORAGE_KEY, JSON.stringify(prefs));
  } catch {
    // Ignore storage quota / privacy mode errors.
  }
}

/**
 * Classifies a book file extension/format into the appropriate reader rendering mode.
 *
 * Unrecognized or non-book formats (including `.bin`, `.exe`, `.bat`, `.command`, `.scpt`, `.sh`,
 * `.html`, etc.) resolve to `'unsupported'` rather than `'external'` so they are never offered
 * for OS system-reader execution.
 */
export function detectReaderMode(fmtRaw: string): ReaderMode {
  const fmt = normalizeFormatToken(fmtRaw);
  if (fmt === 'pdf') return 'pdf';
  if (fmt === 'cbz') return 'cbz';
  if (SAFE_REFLOWABLE_FORMATS.has(fmt)) return 'reflowable';
  if (SAFE_EXTERNAL_ONLY_FORMATS.has(fmt)) return 'external';
  return 'unsupported';
}
