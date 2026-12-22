import { invoke } from '@tauri-apps/api/core';
import type {
  AppStatusSnapshot,
  BackupExportResult,
  BackupImportReport,
  BookAnnotation,
  BulkImportReport,
  BulkImportRequest,
  CachedBookEntry,
  CatalogDocument,
  ComicPagePayload,
  CuratorImportPreview,
  CuratorInvite,
  CuratorPack,
  CuratorSubscription,
  CuratorSyncSummary,
  DiscoveredCurator,
  DownloadJob,
  ExportedAnnotationsResult,
  ExportedBookFile,
  FederatedSearchResponse,
  FetchedFacsimilePage,
  FetchedTier2Asset,
  InstalledCodecInfo,
  NostrDirectoryRefreshReport,
  NostrIdentityView,
  NostrPublishReport,
  NostrRelayPreset,
  NostrRelaySubscription,
  NostrSyncKeyBundle,
  NostrSyncPullReport,
  NostrSyncPushReport,
  OpdsCatalogPreset,
  OpdsCatalogView,
  PackImportReport,
  ParsedComicBook,
  ParsedEpubBook,
  PinCatalogFile,
  PublishPreview,
  PublishShardRequest,
  PublishShardResult,
  PublishedShardProfile,
  ReaderSearchRequest,
  ReaderSettings,
  ReadingProgress,
  RpkPackOverview,
  SampleBootstrapResult,
  SaveAnnotationRequest,
  StarterCatalogInfo,
  StorageLocationUpdate,
  SwarmTelemetrySnapshot,
  SwarmTrackerImportReport,
  SwarmTrackerPreview,
  UpdateBookMetadataRequest,
  UpdateCheckResult,
  UpdateInstallOutcome,
  WifiSyncStatus,
  WorkMirrorSource,
} from '../types';
import { normalizeLabels, preview } from './previewState';
import { isTauriRuntime } from './runtime';

export async function startDownload(
  doc: CatalogDocument,
  fallbackSources: WorkMirrorSource[] = []
): Promise<DownloadJob> {
  if (isTauriRuntime()) {
    return invoke<DownloadJob>('start_download', {
      request: {
        doc,
        hot_v2_torrent_path: null,
        hot_peers: [],
        cold_peers: [],
        cold_torrent_path: null,
        fallback_sources: fallbackSources,
      },
    });
  }
  const sha = doc.file_sha256 ?? `preview-${doc.work_cluster_id}`;
  const entry: CachedBookEntry = {
    file_sha256: sha,
    work_cluster_id: doc.work_cluster_id,
    title: doc.title,
    author: doc.author,
    format: doc.format,
    language: doc.language,
    year: doc.year,
    size_bytes: doc.filesize,
    bt2_merkle_root: doc.bt2_merkle_root,
    v2_infohash: doc.v2_infohash,
    v2_torrent_path: null,
    file_path: `/cache/${sha}.${doc.format}`,
    acquired_at: Math.floor(Date.now() / 1000),
    last_accessed_at: Math.floor(Date.now() / 1000),
    pinned_by_user: false,
    seeding_active: preview.previewSettings.background_seeding_enabled,
    bytes_uploaded: 0,
    source_tier: 'hot-v2',
  };
  preview.previewBooks = [entry, ...preview.previewBooks.filter((b) => b.file_sha256 !== sha)];
  return {
    job_id: `dl-${Date.now()}`,
    title: doc.title,
    author: doc.author,
    format: doc.format,
    target_sha256: sha,
    state: 'completed',
    progress_percent: 100,
    source_tier: 'hot-v2',
    error: null,
    completed_book: entry,
    updated_at: Math.floor(Date.now() / 1000),
  };
}

export async function listLocalLibrary(): Promise<CachedBookEntry[]> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry[]>('list_local_library');
  }
  return [...preview.previewBooks];
}

export async function togglePinBook(fileSha256: string, pinned: boolean): Promise<CachedBookEntry> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry>('toggle_pin_book', { fileSha256, pinned });
  }
  preview.previewBooks = preview.previewBooks.map((b) =>
    b.file_sha256 === fileSha256 ? { ...b, pinned_by_user: pinned } : b
  );
  return preview.previewBooks.find((b) => b.file_sha256 === fileSha256)!;
}

export async function deleteLocalBook(fileSha256: string): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>('delete_local_book', { fileSha256 });
  }
  preview.previewBooks = preview.previewBooks.filter((b) => b.file_sha256 !== fileSha256);
  return true;
}

export async function importLocalBook(req: {
  path: string;
  title: string | null;
  author: string | null;
  language: string | null;
  year: number | null;
}): Promise<CachedBookEntry> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry>('import_local_book', { req });
  }
  throw new Error('Local disk import requires the native Tauri v2 desktop/mobile app.');
}

export async function openEpubBook(fileSha256: string): Promise<ParsedEpubBook> {
  if (isTauriRuntime()) {
    return invoke<ParsedEpubBook>('open_epub_book', { fileSha256 });
  }
  return {
    title: 'The Elements of Euclid (Verified Critical Edition)',
    author: 'Euclid of Alexandria',
    language: 'en',
    total_words: 64,
    chapters: [
      {
        index: 0,
        id: 'ch1',
        href: 'OEBPS/ch1.xhtml',
        title: 'Book I: Definitions',
        body_html:
          '<h1>Book I: Definitions</h1><p>A point is that which has no part. A line is breadthless length. The extremities of a line are points.</p><p>A straight line is a line which lies evenly with the points on itself.</p>',
        word_count: 34,
      },
      {
        index: 1,
        id: 'ch2',
        href: 'OEBPS/ch2.xhtml',
        title: 'Book I: Postulates & Proposition 47',
        body_html:
          '<h1>Book I: Postulates &amp; Proposition 47</h1><p>Let the following be postulated: to draw a straight line from any point to any point; and to describe a circle of radius <span class="rbook-math-inline" data-math-syntax="latex">r &gt; 0</span> with any centre <span class="rbook-math-inline" data-math-syntax="latex">(x_0, y_0) \\in \\R^2</span>.</p><div class="rbook-math-block" data-math-syntax="latex">a^2 + b^2 = c^2 \\quad \\Longleftrightarrow \\quad \\int_0^{\\pi} \\sin(x)\\dd x = 2<span class="rbook-math-label">(I.47)</span></div><p>In Typst notation, the harmonic series satisfies <span class="rbook-math-inline" data-math-syntax="typst">sum_(n=1)^oo frac(1, n^2) = pi^2 / 6</span>.</p>',
        word_count: 48,
      },
    ],
  };
}

export async function openReadableBook(fileSha256: string): Promise<ParsedEpubBook> {
  if (isTauriRuntime()) {
    return invoke<ParsedEpubBook>('open_readable_book', { fileSha256 });
  }
  return openEpubBook(fileSha256);
}

export async function inspectCbzBook(fileSha256: string): Promise<ParsedComicBook> {
  if (isTauriRuntime()) {
    return invoke<ParsedComicBook>('inspect_cbz_book', { fileSha256 });
  }
  throw new Error('CBZ comic archive inspection requires the native Tauri v2 backend.');
}

export async function readCbzPageBase64(
  fileSha256: string,
  pageIndex: number
): Promise<ComicPagePayload> {
  if (isTauriRuntime()) {
    return invoke<ComicPagePayload>('read_cbz_page_base64', { fileSha256, pageIndex });
  }
  throw new Error('CBZ page streaming requires the native Tauri v2 backend.');
}

export async function openBookExternal(fileSha256: string): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>('open_book_external', { fileSha256 });
  }
  throw new Error('Opening a book in your native system viewer requires the desktop Tauri v2 app.');
}

export async function readPdfBase64(fileSha256: string): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>('read_pdf_base64', { fileSha256 });
  }
  throw new Error('PDF binary streaming requires the native Tauri v2 backend.');
}

export async function saveReadingProgress(progress: ReadingProgress): Promise<ReadingProgress> {
  if (isTauriRuntime()) {
    return invoke<ReadingProgress>('save_reading_progress', { progress });
  }
  const key = progress.file_sha256.toLowerCase();
  const clampedScroll = Number.isFinite(progress.scroll_ratio)
    ? Math.max(0, Math.min(1, progress.scroll_ratio))
    : 0;
  let pct = progress.progress_percent ?? null;
  if (pct === null || !Number.isFinite(pct)) {
    if (progress.total_pages && progress.total_pages > 0) {
      pct = Math.max(0, Math.min(100, (Math.min(progress.pdf_page, progress.total_pages) / progress.total_pages) * 100));
    } else if (progress.total_chapters && progress.total_chapters > 0) {
      const ch = Math.min(progress.chapter_index, Math.max(0, progress.total_chapters - 1));
      pct = Math.max(0, Math.min(100, ((ch + clampedScroll) / progress.total_chapters) * 100));
    }
  }
  const saved: ReadingProgress = {
    ...progress,
    file_sha256: key,
    scroll_ratio: clampedScroll,
    progress_percent: pct,
    updated_at: Math.floor(Date.now() / 1000),
  };
  preview.previewProgress.set(key, saved);
  return saved;
}

export async function getReadingProgress(fileSha256: string): Promise<ReadingProgress | null> {
  if (isTauriRuntime()) {
    return invoke<ReadingProgress | null>('get_reading_progress', { fileSha256 });
  }
  return preview.previewProgress.get(fileSha256.toLowerCase()) ?? null;
}

export async function listReadingProgress(): Promise<Record<string, ReadingProgress>> {
  if (isTauriRuntime()) {
    return invoke<Record<string, ReadingProgress>>('list_reading_progress');
  }
  const out: Record<string, ReadingProgress> = {};
  for (const [k, v] of preview.previewProgress.entries()) {
    out[k] = v;
  }
  return out;
}

export async function listBookAnnotations(fileSha256: string): Promise<BookAnnotation[]> {
  if (isTauriRuntime()) {
    return invoke<BookAnnotation[]>('list_book_annotations', { fileSha256 });
  }
  return [...(preview.previewAnnotations.get(fileSha256.toLowerCase()) ?? [])];
}

export async function listAnnotationCounts(): Promise<Record<string, number>> {
  if (isTauriRuntime()) {
    return invoke<Record<string, number>>('list_annotation_counts');
  }
  const out: Record<string, number> = {};
  for (const [k, list] of preview.previewAnnotations.entries()) {
    if (list.length > 0) out[k] = list.length;
  }
  return out;
}

export async function saveBookAnnotation(request: SaveAnnotationRequest): Promise<BookAnnotation> {
  if (isTauriRuntime()) {
    return invoke<BookAnnotation>('save_book_annotation', { request });
  }
  const key = request.file_sha256.toLowerCase();
  const list = preview.previewAnnotations.get(key) ?? [];
  const now = Math.floor(Date.now() / 1000);
  const existingIdx = request.id ? list.findIndex((a) => a.id === request.id) : -1;
  let saved: BookAnnotation;
  if (existingIdx >= 0) {
    saved = {
      ...list[existingIdx],
      color: request.color,
      note: request.note.trim(),
      chapter_title: request.chapter_title.trim() || list[existingIdx].chapter_title,
      page_number: request.page_number ?? list[existingIdx].page_number ?? null,
      pdf_rects: request.pdf_rects ?? list[existingIdx].pdf_rects ?? [],
      updated_at: now,
    };
    list[existingIdx] = saved;
  } else {
    saved = {
      id: request.id?.trim() || `ann-preview-${Date.now()}-${preview.previewAnnotationSeq++}`,
      file_sha256: key,
      chapter_index: request.chapter_index,
      chapter_title: request.chapter_title.trim(),
      quote: request.quote.trim(),
      prefix_context: request.prefix_context,
      suffix_context: request.suffix_context,
      color: request.color,
      note: request.note.trim(),
      page_number: request.page_number ?? null,
      pdf_rects: request.pdf_rects ?? [],
      created_at: now,
      updated_at: now,
    };
    list.push(saved);
  }
  list.sort(
    (a, b) =>
      a.chapter_index - b.chapter_index ||
      (a.page_number ?? 0) - (b.page_number ?? 0) ||
      a.created_at - b.created_at ||
      a.id.localeCompare(b.id)
  );
  preview.previewAnnotations.set(key, list);
  return saved;
}

export async function deleteBookAnnotation(
  fileSha256: string,
  annotationId: string
): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>('delete_book_annotation', { fileSha256, annotationId });
  }
  const key = fileSha256.toLowerCase();
  const list = preview.previewAnnotations.get(key);
  if (!list) return false;
  const next = list.filter((a) => a.id !== annotationId);
  if (next.length === list.length) return false;
  if (next.length === 0) preview.previewAnnotations.delete(key);
  else preview.previewAnnotations.set(key, next);
  return true;
}

export async function exportBookAnnotations(
  fileSha256: string,
  format: 'md' | 'json',
  outputPath: string | null = null,
  titleOverride: string | null = null,
  authorOverride: string | null = null
): Promise<ExportedAnnotationsResult> {
  if (isTauriRuntime()) {
    return invoke<ExportedAnnotationsResult>('export_book_annotations', {
      fileSha256,
      format,
      outputPath,
      titleOverride,
      authorOverride,
    });
  }
  const key = fileSha256.toLowerCase();
  const book = preview.previewBooks.find((b) => b.file_sha256.toLowerCase() === key);
  const title = titleOverride?.trim() || book?.title || 'Untitled Book';
  const author = authorOverride?.trim() || book?.author || null;
  const annotations = preview.previewAnnotations.get(key) ?? [];
  let content: string;
  if (format === 'json') {
    content =
      JSON.stringify(
        {
          schema_version: 1,
          exported_at: Math.floor(Date.now() / 1000),
          file_sha256: key,
          title,
          ...(author ? { author } : {}),
          annotation_count: annotations.length,
          annotations,
        },
        null,
        2
      ) + '\n';
  } else {
    const lines = [`# ${title} — Reading Notes & Highlights`, ''];
    if (author) lines.push(`- **Author**: ${author}`);
    lines.push(`- **SHA-256**: \`${key}\``);
    lines.push(`- **Highlights**: ${annotations.length}`, '');
    if (annotations.length === 0) {
      lines.push('_No highlights or notes saved for this book yet._');
    } else {
      let curCh = -1;
      for (const ann of annotations) {
        if (ann.chapter_index !== curCh) {
          curCh = ann.chapter_index;
          lines.push(`## ${ann.chapter_title || `Chapter ${ann.chapter_index + 1}`}`, '');
        }
        for (const qLine of ann.quote.split(/\r?\n/)) {
          lines.push(`> ${qLine}`);
        }
        lines.push('');
        const colorLabel = ann.color.charAt(0).toUpperCase() + ann.color.slice(1);
        if (ann.note.trim()) {
          lines.push(`**Note (${colorLabel}):** ${ann.note.trim()}`, '');
        } else {
          lines.push(`_Highlight: ${colorLabel}_`, '');
        }
        lines.push('---', '');
      }
    }
    content = lines.join('\n') + '\n';
  }
  const safeStem = title.replace(/[^a-zA-Z0-9._-]+/g, '_').slice(0, 64) || 'book';
  return {
    format,
    output_path: outputPath ?? `/Exports/${safeStem}_notes.${format}`,
    byte_len: new TextEncoder().encode(content).length,
    annotation_count: annotations.length,
    content,
  };
}


export async function exportBookEpub3(
  fileSha256: string,
  outputPath: string | null = null
): Promise<ExportedBookFile> {
  if (isTauriRuntime()) {
    return invoke<ExportedBookFile>('export_book_epub3', { fileSha256, outputPath });
  }
  const book = preview.previewBooks.find((b) => b.file_sha256 === fileSha256);
  const title = book?.title ?? 'Raivo Book';
  return {
    format: 'epub',
    output_path: outputPath ?? `~/.local/share/org.raivoarchive.reader/exports/${title}.epub`,
    byte_len: 142_300,
    file_sha256: 'e'.repeat(64),
    title,
  };
}

export async function exportBookHtml(
  fileSha256: string,
  outputPath: string | null = null
): Promise<ExportedBookFile> {
  if (isTauriRuntime()) {
    return invoke<ExportedBookFile>('export_book_html', { fileSha256, outputPath });
  }
  const book = preview.previewBooks.find((b) => b.file_sha256 === fileSha256);
  const title = book?.title ?? 'Raivo Book';
  return {
    format: 'html',
    output_path: outputPath ?? `~/.local/share/org.raivoarchive.reader/exports/${title}.html`,
    byte_len: 98_420,
    file_sha256: 'h'.repeat(64),
    title,
  };
}

export async function inspectRpkPack(rpkPath: string): Promise<RpkPackOverview> {
  if (isTauriRuntime()) {
    return invoke<RpkPackOverview>('inspect_rpk_pack', { rpkPath });
  }
  throw new Error('Inspecting local .rpk solid packs requires the native Tauri v2 app.');
}

export async function openRpkBook(
  rpkPath: string,
  editionIdOrIndex: string
): Promise<ParsedEpubBook> {
  if (isTauriRuntime()) {
    return invoke<ParsedEpubBook>('open_rpk_book', { rpkPath, editionIdOrIndex });
  }
  return openEpubBook(editionIdOrIndex);
}

export async function exportRpkBook(
  rpkPath: string,
  editionIdOrIndex: string,
  format: 'epub' | 'html' | 'rbk',
  outputPath: string | null = null
): Promise<ExportedBookFile> {
  if (isTauriRuntime()) {
    return invoke<ExportedBookFile>('export_rpk_book', {
      rpkPath,
      editionIdOrIndex,
      format,
      outputPath,
    });
  }
  throw new Error('Exporting from local .rpk packs requires the native Tauri v2 app.');
}

export async function importRpkBook(
  rpkPath: string,
  editionIdOrIndex: string
): Promise<CachedBookEntry> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry>('import_rpk_book', { rpkPath, editionIdOrIndex });
  }
  throw new Error('Importing from local .rpk packs requires the native Tauri v2 app.');
}


export async function installCodecArtifact(
  path: string,
  expectedSha256: string | null = null
): Promise<InstalledCodecInfo> {
  if (isTauriRuntime()) {
    return invoke<InstalledCodecInfo>('install_codec_artifact', { path, expectedSha256 });
  }
  const clean = path.trim();
  const base = clean.split(/[\\/]/).pop() ?? clean;
  const lower = base.toLowerCase();
  const isNeural = lower.endsWith('.rnlm');
  const isZdict = lower.endsWith('.zdict');
  if (!isNeural && !isZdict) {
    throw new Error(`Unsupported codec artifact extension: ${base}`);
  }
  const codecId = base.replace(/\.(zdict|rnlm)$/i, '') || (isNeural ? 'raivo-neural-v1' : 'raivo-zdict-v1');
  const sha =
    expectedSha256?.trim().toLowerCase() ||
    `${isNeural ? 'b' : 'a'}${Array.from(base)
      .map((c) => c.charCodeAt(0).toString(16).padStart(2, '0'))
      .join('')}`.padEnd(64, '0').slice(0, 64);
  const info: InstalledCodecInfo = {
    codec_id: codecId,
    codec: isNeural ? 'neural_ans' : 'zstd_dict',
    artifact_sha256: sha,
    byte_len: isNeural ? 12_800_000 : 112_640,
    cached_path: `/preview/slicer_cas/${sha}.${isNeural ? 'rnlm' : 'zdict'}`,
  };
  const idx = preview.previewInstalledCodecs.findIndex((c) => c.artifact_sha256 === sha);
  if (idx >= 0) {
    preview.previewInstalledCodecs[idx] = info;
  } else {
    preview.previewInstalledCodecs.push(info);
  }
  return info;
}

export async function listInstalledCodecs(): Promise<InstalledCodecInfo[]> {
  if (isTauriRuntime()) {
    return invoke<InstalledCodecInfo[]>('list_installed_codecs');
  }
  return [...preview.previewInstalledCodecs];
}

export async function syncPinnedCodecs(): Promise<InstalledCodecInfo[]> {
  if (isTauriRuntime()) {
    return invoke<InstalledCodecInfo[]>('sync_pinned_codecs');
  }
  return [];
}

export async function ensurePinnedCodec(
  artifactSha256: string,
  peers: string[] | null = null
): Promise<InstalledCodecInfo> {
  if (isTauriRuntime()) {
    return invoke<InstalledCodecInfo>('ensure_pinned_codec', {
      artifactSha256,
      peers,
    });
  }
  throw new Error('Auto-fetching pinned codecs over P2P / mirrors requires the native Tauri v2 app.');
}

export async function fetchTier2Asset(
  assetSha256: string,
  bookFileSha256: string | null = null,
  rpkPath: string | null = null,
  editionId: string | null = null
): Promise<FetchedTier2Asset> {
  if (isTauriRuntime()) {
    return invoke<FetchedTier2Asset>('fetch_tier2_asset', {
      assetSha256,
      bookFileSha256,
      rpkPath,
      editionId,
    });
  }
  // Browser preview fallback: return a crisp inline SVG diagram placeholder.
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="420" height="180" viewBox="0 0 420 180"><rect width="420" height="180" rx="8" fill="#f5f1e8" stroke="#9a3412" stroke-width="2"/><text x="210" y="84" text-anchor="middle" font-family="serif" font-size="16" fill="#1c1917">Tier 2 Verified Figure Preview</text><text x="210" y="110" text-anchor="middle" font-family="monospace" font-size="11" fill="#57534e">sha256:${assetSha256.slice(0, 16)}…</text></svg>`;
  return {
    sha256: assetSha256,
    mime_type: 'image/svg+xml',
    byte_len: svg.length,
    data_base64: btoa(svg),
    source_tier: 'preview-mock',
  };
}

export async function fetchTier3FacsimilePage(
  bookFileSha256: string | null,
  rpkPath: string | null,
  editionId: string | null,
  facsimilePage: number
): Promise<FetchedFacsimilePage> {
  if (isTauriRuntime()) {
    return invoke<FetchedFacsimilePage>('fetch_tier3_facsimile_page', {
      bookFileSha256,
      rpkPath,
      editionId,
      facsimilePage,
    });
  }
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="520" height="680" viewBox="0 0 520 680"><rect width="520" height="680" fill="#fbf7ee" stroke="#78716c" stroke-width="2"/><text x="260" y="70" text-anchor="middle" font-family="serif" font-size="20" fill="#1c1917">Tier 3 Original Facsimile Preview</text><text x="260" y="108" text-anchor="middle" font-family="monospace" font-size="13" fill="#57534e">Page ${facsimilePage}</text></svg>`;
  return {
    page_number: facsimilePage,
    print_label: String(facsimilePage),
    confidence: 62,
    reason: 'low_ocr_confidence',
    kind: 'image',
    mime_type: 'image/svg+xml',
    data_base64: btoa(svg),
    byte_len: svg.length,
    source_tier: 'preview-mock',
  };
}


export async function updateBookMetadata(
  request: UpdateBookMetadataRequest
): Promise<CachedBookEntry> {
  if (isTauriRuntime()) {
    return invoke<CachedBookEntry>('update_book_metadata', { request });
  }
  const key = request.file_sha256.toLowerCase();
  const book = preview.previewBooks.find((b) => b.file_sha256.toLowerCase() === key);
  if (!book) throw new Error(`Book not found in local library: ${request.file_sha256}`);
  if (request.title != null && request.title.trim()) book.title = request.title.trim();
  if (request.author !== undefined && request.author !== null) {
    book.author = request.author.trim() || null;
  }
  if (request.language !== undefined && request.language !== null) {
    book.language = request.language.trim() || null;
  }
  if (request.clear_year) book.year = null;
  else if (request.year !== undefined && request.year !== null) book.year = request.year;
  if (request.reading_status) book.reading_status = request.reading_status;
  if (request.shelves) {
    book.shelves = normalizeLabels(request.shelves);
    preview.previewCustomShelves = normalizeLabels([...preview.previewCustomShelves, ...book.shelves]);
  }
  if (request.tags) book.tags = normalizeLabels(request.tags);
  if (request.series_name !== undefined && request.series_name !== null) {
    book.series_name = request.series_name.trim() || null;
    if (!book.series_name) book.series_index = null;
  }
  if (request.clear_series_index) book.series_index = null;
  else if (request.series_index !== undefined && request.series_index !== null) {
    book.series_index = request.series_index;
  }
  if (request.isbn13 !== undefined && request.isbn13 !== null) {
    book.isbn13 = request.isbn13.trim() || null;
  }
  if (request.doi !== undefined && request.doi !== null) {
    book.doi = request.doi.trim() || null;
  }
  book.metadata_updated_at = Math.floor(Date.now() / 1000);
  return { ...book };
}

export async function listLibraryShelves(): Promise<string[]> {
  if (isTauriRuntime()) {
    return invoke<string[]>('list_library_shelves');
  }
  const all = [...preview.previewCustomShelves];
  for (const b of preview.previewBooks) {
    if (b.shelves) all.push(...b.shelves);
  }
  return normalizeLabels(all);
}

export async function createLibraryShelf(name: string): Promise<string[]> {
  if (isTauriRuntime()) {
    return invoke<string[]>('create_library_shelf', { name });
  }
  const clean = name.trim();
  if (!clean) throw new Error('Shelf name cannot be empty.');
  preview.previewCustomShelves = normalizeLabels([...preview.previewCustomShelves, clean]);
  return listLibraryShelves();
}

export async function renameLibraryShelf(oldName: string, newName: string): Promise<string[]> {
  if (isTauriRuntime()) {
    return invoke<string[]>('rename_library_shelf', { oldName, newName });
  }
  const from = oldName.trim().toLowerCase();
  const to = newName.trim();
  if (!from || !to) throw new Error('Shelf name cannot be empty.');
  preview.previewCustomShelves = normalizeLabels(
    preview.previewCustomShelves.map((s) => (s.toLowerCase() === from ? to : s))
  );
  for (const b of preview.previewBooks) {
    if (b.shelves) {
      b.shelves = normalizeLabels(b.shelves.map((s) => (s.toLowerCase() === from ? to : s)));
    }
  }
  return listLibraryShelves();
}

export async function deleteLibraryShelf(name: string): Promise<string[]> {
  if (isTauriRuntime()) {
    return invoke<string[]>('delete_library_shelf', { name });
  }
  const target = name.trim().toLowerCase();
  preview.previewCustomShelves = preview.previewCustomShelves.filter((s) => s.toLowerCase() !== target);
  for (const b of preview.previewBooks) {
    if (b.shelves) {
      b.shelves = b.shelves.filter((s) => s.toLowerCase() !== target);
    }
  }
  return listLibraryShelves();
}

export async function batchAssignShelf(
  fileSha256s: string[],
  shelf: string,
  add: boolean
): Promise<number> {
  if (isTauriRuntime()) {
    return invoke<number>('batch_assign_shelf', { fileSha256s, shelf, add });
  }
  const clean = shelf.trim();
  if (!clean) throw new Error('Shelf name cannot be empty.');
  if (add) preview.previewCustomShelves = normalizeLabels([...preview.previewCustomShelves, clean]);
  let updated = 0;
  for (const sha of fileSha256s) {
    const book = preview.previewBooks.find((b) => b.file_sha256.toLowerCase() === sha.toLowerCase());
    if (!book) continue;
    const cur = book.shelves ?? [];
    if (add) {
      if (!cur.some((s) => s.toLowerCase() === clean.toLowerCase())) {
        book.shelves = normalizeLabels([...cur, clean]);
        updated++;
      }
    } else {
      const next = cur.filter((s) => s.toLowerCase() !== clean.toLowerCase());
      if (next.length !== cur.length) {
        book.shelves = next;
        updated++;
      }
    }
  }
  return updated;
}

export async function bulkImportFolder(request: BulkImportRequest): Promise<BulkImportReport> {
  if (isTauriRuntime()) {
    return invoke<BulkImportReport>('bulk_import_folder', { request });
  }
  return {
    source_kind: 'folder',
    scanned: 0,
    imported: 0,
    skipped_existing: 0,
    failed: 0,
    warnings: ['Bulk folder / Calibre import requires the native Tauri v2 desktop app.'],
    imported_books: [],
  };
}

// ============================================================================
// Live Download Queue & Swarm Telemetry
// ============================================================================

export async function enqueueDownload(
  doc: CatalogDocument,
  fallbackSources: WorkMirrorSource[] = []
): Promise<DownloadJob> {
  if (isTauriRuntime()) {
    return invoke<DownloadJob>('enqueue_download', {
      request: {
        doc,
        hot_v2_torrent_path: null,
        hot_peers: [],
        cold_peers: [],
        cold_torrent_path: null,
        fallback_sources: fallbackSources,
      },
    });
  }
  const jobId = `preview-dl-${preview.previewDlSeq++}`;
  const now = Math.floor(Date.now() / 1000);
  const job: DownloadJob = {
    job_id: jobId,
    title: doc.title,
    author: doc.author,
    format: doc.format,
    target_sha256: doc.file_sha256,
    state: 'fetching_open_access',
    progress_percent: 24,
    source_tier: null,
    error: null,
    completed_book: null,
    updated_at: now,
    bytes_downloaded: Math.round((doc.filesize || 512_000) * 0.24),
    total_bytes: doc.filesize || 512_000,
    download_rate_bps: 384 * 1024,
    upload_rate_bps: 64 * 1024,
    active_peers: 4,
    active_seeds: 2,
    pieces_done: 3,
    pieces_total: 12,
    started_at: now,
  };
  preview.previewDownloadsMap.set(jobId, job);
  setTimeout(() => {
    const cur = preview.previewDownloadsMap.get(jobId);
    if (!cur || cur.state === 'paused' || cur.state === 'cancelled') return;
    const completed = preview.previewBooks.find(
      (b) => doc.file_sha256 && b.file_sha256.toLowerCase() === doc.file_sha256.toLowerCase()
    ) ?? null;
    preview.previewDownloadsMap.set(jobId, {
      ...cur,
      state: 'completed',
      progress_percent: 100,
      bytes_downloaded: cur.total_bytes ?? 512_000,
      download_rate_bps: 0,
      upload_rate_bps: 0,
      pieces_done: cur.pieces_total ?? 12,
      source_tier: 'preview-mock',
      completed_book: completed,
      updated_at: Math.floor(Date.now() / 1000),
    });
  }, 1500);
  return { ...job };
}

export async function listQueuedDownloads(): Promise<DownloadJob[]> {
  if (isTauriRuntime()) {
    return invoke<DownloadJob[]>('list_downloads');
  }
  return [...preview.previewDownloadsMap.values()].sort((a, b) => b.updated_at - a.updated_at);
}

export async function pauseDownload(jobId: string): Promise<DownloadJob> {
  if (isTauriRuntime()) {
    return invoke<DownloadJob>('pause_download', { jobId });
  }
  const cur = preview.previewDownloadsMap.get(jobId);
  if (!cur) throw new Error(`Download job not found: ${jobId}`);
  const next: DownloadJob = { ...cur, state: 'paused', download_rate_bps: 0 };
  preview.previewDownloadsMap.set(jobId, next);
  return { ...next };
}

export async function resumeDownload(jobId: string): Promise<DownloadJob> {
  if (isTauriRuntime()) {
    return invoke<DownloadJob>('resume_download', { jobId });
  }
  const cur = preview.previewDownloadsMap.get(jobId);
  if (!cur) throw new Error(`Download job not found: ${jobId}`);
  const next: DownloadJob = { ...cur, state: 'fetching_open_access', download_rate_bps: 384 * 1024 };
  preview.previewDownloadsMap.set(jobId, next);
  return { ...next };
}

export async function cancelDownload(jobId: string): Promise<DownloadJob> {
  if (isTauriRuntime()) {
    return invoke<DownloadJob>('cancel_download', { jobId });
  }
  const cur = preview.previewDownloadsMap.get(jobId);
  if (!cur) throw new Error(`Download job not found: ${jobId}`);
  const next: DownloadJob = { ...cur, state: 'cancelled', download_rate_bps: 0, upload_rate_bps: 0 };
  preview.previewDownloadsMap.set(jobId, next);
  return { ...next };
}

export async function clearFinishedDownloads(): Promise<number> {
  if (isTauriRuntime()) {
    return invoke<number>('clear_finished_downloads');
  }
  let removed = 0;
  for (const [k, v] of preview.previewDownloadsMap.entries()) {
    if (v.state === 'completed' || v.state === 'failed' || v.state === 'cancelled') {
      preview.previewDownloadsMap.delete(k);
      removed++;
    }
  }
  return removed;
}

export async function getSwarmTelemetry(): Promise<SwarmTelemetrySnapshot> {
  if (isTauriRuntime()) {
    return invoke<SwarmTelemetrySnapshot>('get_swarm_telemetry');
  }
  const snap: SwarmTelemetrySnapshot = {
    active_downloads: 0,
    paused_downloads: 0,
    completed_downloads: 0,
    failed_downloads: 0,
    total_download_rate_bps: 0,
    total_upload_rate_bps: 0,
    total_active_peers: 0,
    total_active_seeds: 0,
    seeding_books: preview.previewBooks.filter((b) => b.seeding_active).length,
    upload_limit_kbps: preview.previewSettings.upload_rate_limit_kbps,
  };
  for (const j of preview.previewDownloadsMap.values()) {
    if (j.state === 'paused') snap.paused_downloads++;
    else if (j.state === 'completed') snap.completed_downloads++;
    else if (j.state === 'failed' || j.state === 'cancelled') snap.failed_downloads++;
    else {
      snap.active_downloads++;
      snap.total_download_rate_bps += j.download_rate_bps ?? 0;
      snap.total_upload_rate_bps += j.upload_rate_bps ?? 0;
      snap.total_active_peers += j.active_peers ?? 0;
      snap.total_active_seeds += j.active_seeds ?? 0;
    }
  }
  return snap;
}

