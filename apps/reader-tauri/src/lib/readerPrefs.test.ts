import { describe, expect, it } from 'vitest';
import {
  DEFAULT_READER_PREFS,
  PREFS_STORAGE_KEY,
  detectReaderMode,
  isSafeExternalBookFormat,
  loadReaderPrefs,
  saveReaderPrefs,
  type PersistedReaderPrefs,
} from './readerPrefs';

function createMemoryStorage(initial?: Record<string, string>) {
  const map = new Map<string, string>(Object.entries(initial ?? {}));
  return {
    getItem: (key: string) => map.get(key) ?? null,
    setItem: (key: string, value: string) => {
      map.set(key, value);
    },
    dump: () => map,
  };
}

describe('readerPrefs', () => {
  it('returns defaults when storage is absent or empty', () => {
    expect(loadReaderPrefs(null)).toEqual(DEFAULT_READER_PREFS);
    expect(loadReaderPrefs(createMemoryStorage())).toEqual(DEFAULT_READER_PREFS);
  });

  it('falls back gracefully on corrupted JSON and sanitizes invalid values', () => {
    expect(loadReaderPrefs(createMemoryStorage({ [PREFS_STORAGE_KEY]: '{broken' }))).toEqual(
      DEFAULT_READER_PREFS
    );

    const weird = createMemoryStorage({
      [PREFS_STORAGE_KEY]: JSON.stringify({
        theme: 'neon',
        fontSize: 99,
        fontPreset: 'comic-sans',
        lineHeight: 3.5,
        columnWidth: 'ultra',
        spreadMode: 1,
      }),
    });
    expect(loadReaderPrefs(weird)).toEqual({
      theme: 'paper',
      fontSize: 28,
      fontPreset: 'serif',
      lineHeight: 1.75,
      columnWidth: 'medium',
      spreadMode: true,
    });

    const tiny = createMemoryStorage({
      [PREFS_STORAGE_KEY]: JSON.stringify({ fontSize: 6.2 }),
    });
    expect(loadReaderPrefs(tiny).fontSize).toBe(14);
  });

  it('round-trips valid preferences through storage', () => {
    const store = createMemoryStorage();
    const prefs: PersistedReaderPrefs = {
      theme: 'night',
      fontSize: 22,
      fontPreset: 'dyslexic',
      lineHeight: 2.05,
      columnWidth: 'wide',
      spreadMode: true,
    };
    saveReaderPrefs(prefs, store);
    expect(loadReaderPrefs(store)).toEqual(prefs);
  });

  it('classifies book formats into the expected reader mode and blocks unsafe formats', () => {
    expect(detectReaderMode('PDF')).toBe('pdf');
    expect(detectReaderMode(' cbz ')).toBe('cbz');
    for (const fmt of ['rbk', 'rbook', 'EPUB', 'fb2', 'fb2.zip', 'txt', 'text', 'md', 'markdown']) {
      expect(detectReaderMode(fmt)).toBe('reflowable');
      expect(isSafeExternalBookFormat(fmt)).toBe(true);
    }
    for (const fmt of ['djvu', 'djv', 'mobi', 'prc', 'azw3', 'azw', 'cbr']) {
      expect(detectReaderMode(fmt)).toBe('external');
      expect(isSafeExternalBookFormat(fmt)).toBe(true);
    }
    for (const unsafe of [
      '',
      'bin',
      'exe',
      '.EXE',
      'bat',
      'cmd',
      'msi',
      'ps1',
      'vbs',
      'js',
      'hta',
      'lnk',
      'command',
      'scpt',
      'app',
      'dmg',
      'sh',
      'desktop',
      'html',
      'svg',
      '../evil.bat',
    ]) {
      expect(detectReaderMode(unsafe)).toBe('unsupported');
      expect(isSafeExternalBookFormat(unsafe)).toBe(false);
    }
  });
});
