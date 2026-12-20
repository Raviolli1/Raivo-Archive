import { describe, expect, it } from 'vitest';
import { formatBytes, governanceLabel, shortHash, sourceTierLabel } from './format';
import {
  checkForUpdates,
  enableStarterCatalog,
  getAppStatus,
  getStarterCatalogInfo,
  installLatestUpdate,
  listLocalLibrary,
  openEpubBook,
  pickBooksStorageFolder,
  searchCatalog,
  setBooksStorageDir,
  startDownload,
  startWifiSync,
  stopWifiSync,
  syncCurators,
  togglePinBook,
} from './backend';

describe('format utilities', () => {
  it('formats byte sizes cleanly', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(1024)).toBe('1.0 KiB');
    expect(formatBytes(10 * 1024 * 1024 * 1024)).toBe('10 GiB');
  });

  it('abbreviates hashes and formats governance policies', () => {
    expect(shortHash('abcdef1234567890fedcba')).toBe('abcdef12…dcba');
    expect(
      governanceLabel({ mode: 'threshold_quorum', threshold: 2, signers: ['a', 'b', 'c'] })
    ).toBe('2-of-3 Quorum');
    expect(sourceTierLabel('cold-v1-promoted')).toBe('Cold v1 Sliced → Hot');
    expect(sourceTierLabel('legacy-v1-magnet')).toBe('Legacy v1 Magnet → Hot');
    expect(sourceTierLabel('open-access-promoted')).toBe('Open-Access → Hot v2');
    expect(sourceTierLabel('hot-v2-magnet')).toBe('Hot BT v2 Magnet');
  });
});

describe('dual-mode reader backend contract', () => {
  it('supports faceted search, download, EPUB open, pinning, starter catalog, and Wi-Fi Sync lifecycle', async () => {
    const status = await getAppStatus();
    expect(status.settings.rolling_cache_budget_bytes).toBe(10 * 1024 * 1024 * 1024);
    expect(status.settings.upload_rate_limit_kbps).toBe(256);
    expect(status.app_version).toBeTruthy();
    expect(status.effective_books_dir).toBeTruthy();

    const starter = await getStarterCatalogInfo();
    expect(starter.already_subscribed).toBe(false);
    const enabled = await enableStarterCatalog();
    expect(enabled.synced_count).toBe(1);
    const synced = await syncCurators();
    expect(synced.failed_count).toBe(0);

    const stemPdf = await searchCatalog({
      text: 'Communication',
      format: 'pdf',
      language: 'en',
      isbn13: null,
      doi: null,
      is_stem: true,
      year_min: 1900,
      year_max: 2000,
      curator_alias: null,
      limit: 20,
      offset: 0,
    });
    expect(stemPdf.hits).toHaveLength(1);
    expect(stemPdf.hits[0].doc.title).toContain('Mathematical Theory');

    const dl = await startDownload(stemPdf.hits[0].doc);
    expect(dl.state).toBe('completed');
    const shelf = await listLocalLibrary();
    expect(shelf.some((b) => b.file_sha256 === stemPdf.hits[0].doc.file_sha256)).toBe(true);

    const pinned = await togglePinBook(dl.completed_book!.file_sha256, true);
    expect(pinned.pinned_by_user).toBe(true);

    const epub = await openEpubBook(shelf[0].file_sha256);
    expect(epub.chapters.length).toBeGreaterThanOrEqual(2);

    const sync = await startWifiSync(8088, true);
    expect(sync.running).toBe(true);
    expect(sync.opds_url).toContain('/opds?pin=');
    expect(await stopWifiSync()).toBe(true);

    const picked = await pickBooksStorageFolder();
    expect(picked).toBe('/Books/Raivo-Archive');
    const moved = await setBooksStorageDir(picked, true);
    expect(moved.is_custom).toBe(true);
    expect(moved.effective_books_dir).toBe('/Books/Raivo-Archive');
    expect(moved.books_moved).toBeGreaterThanOrEqual(1);
    const reset = await setBooksStorageDir(null, false);
    expect(reset.is_custom).toBe(false);

    const update = await checkForUpdates();
    expect(update.latest_tag.startsWith('v')).toBe(true);
    const install = await installLatestUpdate(update);
    expect(install.mode).toBe('opened_release_page');
  });
});

