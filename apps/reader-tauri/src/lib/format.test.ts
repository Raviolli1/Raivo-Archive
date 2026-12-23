import { describe, expect, it } from 'vitest';
import { formatBytes, formatRate, governanceLabel, shortHash, sourceTierLabel } from './format';
import {
  addNostrRelay,
  addOpdsCatalog,
  checkForUpdates,
  deleteBookAnnotation,
  discoverNostrDirectory,
  enableStarterCatalog,
  exportBookAnnotations,
  exportBookEpub3,
  exportBookHtml,
  exportSwarmTrackerPinCatalog,
  getAppStatus,
  getNostrIdentity,
  getStarterCatalogInfo,
  importSwarmTrackerCatalog,
  installCodecArtifact,
  installLatestUpdate,
  listAnnotationCounts,
  listBookAnnotations,
  listInstalledCodecs,
  listLocalLibrary,
  listNostrRelayPresets,
  listNostrRelays,
  listOpdsCatalogs,
  listOpdsPresets,
  listReadingProgress,
  openEpubBook,
  pickBooksStorageFolder,
  previewSwarmTracker,
  publishBookToNostr,
  publishCuratorToNostr,
  removeNostrRelay,
  removeOpdsCatalog,
  saveBookAnnotation,
  saveReadingProgress,
  searchCatalog,
  setBooksStorageDir,
  startDownload,
  startWifiSync,
  stopWifiSync,
  syncCurators,
  takePendingOpenFiles,
  toggleOpdsCatalog,
  togglePinBook,
  updateNostrRelay,
} from './backend';

describe('format utilities', () => {
  it('formats byte sizes cleanly', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(0.5)).toBe('0.5 B');
    expect(formatBytes(0.1)).toBe('0.1 B');
    expect(formatBytes(-5)).toBe('0 B');
    expect(formatBytes(Number.NaN)).toBe('0 B');
    expect(formatBytes(Number.POSITIVE_INFINITY)).toBe('0 B');
    expect(formatRate(0.5)).toBe('0.5 B/s');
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
    expect(sourceTierLabel('opds-promoted')).toBe('OPDS Library → Hot v2');
    expect(sourceTierLabel('nostr-bt-promoted')).toBe('Nostr NIP-35 → Hot v2');
    expect(sourceTierLabel('hot-v2-magnet')).toBe('Hot BT v2 Magnet');
    expect(sourceTierLabel('rpk-extracted')).toBe('RPK Solid Pack');
  });
});

describe('dual-mode reader backend contract', () => {
  it('supports faceted search, download, EPUB open, pinning, starter catalog, OPDS feeds, Nostr Directory/NIP-35, Swarm Tracker import, and Wi-Fi Sync lifecycle', async () => {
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

    const presets = await listOpdsPresets();
    expect(presets.length).toBeGreaterThanOrEqual(3);
    const addedOpds = await addOpdsCatalog({
      id: presets[0].id,
      alias: presets[0].alias,
      url: presets[0].url,
      search_template: presets[0].search_template,
      feed_format: presets[0].feed_format,
    });
    expect(addedOpds).toHaveLength(1);
    expect((await listOpdsCatalogs())[0].enabled).toBe(true);

    // Nostr Relays + Community Directory + NIP-35 lifecycle
    const nostrId = await getNostrIdentity();
    expect(nostrId.pubkey_hex).toHaveLength(64);
    const nostrPresets = await listNostrRelayPresets();
    expect(nostrPresets.length).toBeGreaterThanOrEqual(3);
    const addedNostr = await addNostrRelay({
      id: nostrPresets[0].id,
      alias: nostrPresets[0].alias,
      url: nostrPresets[0].url,
      supports_nip50_hint: nostrPresets[0].supports_nip50,
    });
    expect(addedNostr).toHaveLength(1);
    expect((await listNostrRelays())[0].nip35_enabled).toBe(true);

    const dirReport = await discoverNostrDirectory();
    expect(dirReport.relays_succeeded).toBe(1);
    expect(dirReport.curators.length).toBeGreaterThanOrEqual(1);
    const pubCur = await publishCuratorToNostr('Sample Science & Math');
    expect(pubCur.accepted_relays).toHaveLength(1);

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
    expect((stemPdf.hits[0].sources ?? []).length).toBeGreaterThanOrEqual(3);
    expect(stemPdf.hits[0].sources?.some((s) => s.source_kind === 'nostr')).toBe(true);

    const toggled = await toggleOpdsCatalog(presets[0].id, false);
    expect(toggled[0].enabled).toBe(false);
    expect(await removeOpdsCatalog(presets[0].id)).toHaveLength(0);

    const dl = await startDownload(stemPdf.hits[0].doc, stemPdf.hits[0].sources ?? []);
    expect(dl.state).toBe('completed');
    const shelf = await listLocalLibrary();
    expect(shelf.some((b) => b.file_sha256 === stemPdf.hits[0].doc.file_sha256)).toBe(true);

    const pubBook = await publishBookToNostr(dl.completed_book!.file_sha256);
    expect(pubBook.accepted_relays).toHaveLength(1);

    const updatedRelay = await updateNostrRelay({ id: nostrPresets[0].id, books_only: false });
    expect(updatedRelay[0].books_only).toBe(false);
    expect(await removeNostrRelay(nostrPresets[0].id)).toHaveLength(0);

    // Swarm tracker preview, Discover import, and library-pin catalog export
    const sampleFeed =
      'magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Endangered+Physics+Pack.zip';
    const swarmPrev = await previewSwarmTracker({ input: sampleFeed, max_seeders: 5 });
    expect(swarmPrev.matched_count).toBe(1);
    const swarmImp = await importSwarmTrackerCatalog({
      input: sampleFeed,
      alias: 'ATor Preview',
    });
    expect(swarmImp.entries_imported).toBe(1);
    const pinCat = await exportSwarmTrackerPinCatalog({ input: sampleFeed });
    expect(pinCat.schema_version).toBe(1);
    expect(pinCat.candidates).toHaveLength(1);

    const pinned = await togglePinBook(dl.completed_book!.file_sha256, true);
    expect(pinned.pinned_by_user).toBe(true);

    const epub = await openEpubBook(shelf[0].file_sha256);
    expect(epub.chapters.length).toBeGreaterThanOrEqual(2);

    // Reading progress map + annotations CRUD & Markdown/JSON export lifecycle
    const targetSha = shelf[0].file_sha256;
    await saveReadingProgress({
      file_sha256: targetSha,
      chapter_index: 1,
      pdf_page: 1,
      scroll_ratio: 0.4,
      total_chapters: epub.chapters.length,
      total_pages: null,
      progress_percent: 70,
      updated_at: 1700000100,
    });
    const allProg = await listReadingProgress();
    expect(allProg[targetSha.toLowerCase()]?.progress_percent).toBe(70);

    const savedAnn = await saveBookAnnotation({
      file_sha256: targetSha,
      chapter_index: 0,
      chapter_title: epub.chapters[0].title,
      quote: 'Information entropy measures uncertainty.',
      prefix_context: 'In section 1, ',
      suffix_context: ' across discrete channels.',
      color: 'yellow',
      note: 'Key foundational definition',
    });
    expect(savedAnn.id).toBeTruthy();
    expect(await listBookAnnotations(targetSha)).toHaveLength(1);
    expect((await listAnnotationCounts())[targetSha.toLowerCase()]).toBe(1);

    const updatedAnn = await saveBookAnnotation({
      id: savedAnn.id,
      file_sha256: targetSha,
      chapter_index: 0,
      chapter_title: epub.chapters[0].title,
      quote: savedAnn.quote,
      prefix_context: savedAnn.prefix_context,
      suffix_context: savedAnn.suffix_context,
      color: 'blue',
      note: 'Revised note',
    });
    expect(updatedAnn.id).toBe(savedAnn.id);
    expect(updatedAnn.color).toBe('blue');

    const mdExport = await exportBookAnnotations(targetSha, 'md', null, shelf[0].title, shelf[0].author);
    expect(mdExport.format).toBe('md');
    expect(mdExport.annotation_count).toBe(1);
    expect(mdExport.content).toContain('> Information entropy measures uncertainty.');
    expect(mdExport.content).toContain('Revised note');

    const jsonExport = await exportBookAnnotations(targetSha, 'json', null, shelf[0].title, shelf[0].author);
    expect(jsonExport.format).toBe('json');
    expect(JSON.parse(jsonExport.content).annotations).toHaveLength(1);

    expect(await deleteBookAnnotation(targetSha, savedAnn.id)).toBe(true);
    expect(await listBookAnnotations(targetSha)).toHaveLength(0);

    const exportedEpub = await exportBookEpub3(shelf[0].file_sha256);
    expect(exportedEpub.format).toBe('epub');
    expect(exportedEpub.output_path.endsWith('.epub')).toBe(true);
    const exportedHtml = await exportBookHtml(shelf[0].file_sha256);
    expect(exportedHtml.format).toBe('html');
    expect(exportedHtml.output_path.endsWith('.html')).toBe(true);
    expect(await takePendingOpenFiles()).toEqual([]);
    const zdict = await installCodecArtifact('/codecs/raivo-dict-en-prose-v1.zdict');
    expect(zdict.codec).toBe('zstd_dict');
    const rnlm = await installCodecArtifact('/codecs/raivo-rwkv-int8-v1.rnlm');
    expect(rnlm.codec).toBe('neural_ans');
    expect((await listInstalledCodecs()).length).toBeGreaterThanOrEqual(2);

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
