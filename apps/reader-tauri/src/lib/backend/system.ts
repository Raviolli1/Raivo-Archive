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
import { getAppStatus } from './catalog';
import { listLibraryShelves } from './library';
import { normalizeLabels, preview } from './previewState';
import { isTauriRuntime } from './runtime';

export async function startWifiSync(
  port: number | null,
  requirePin: boolean | null
): Promise<WifiSyncStatus> {
  if (isTauriRuntime()) {
    return invoke<WifiSyncStatus>('start_wifi_sync', { port, requirePin });
  }
  const p = port && port > 0 ? port : 8088;
  const pin = requirePin === false ? null : '482910';
  preview.previewWifi = {
    running: true,
    bind_addr: `0.0.0.0:${p}`,
    lan_ip: '192.168.1.42',
    port: p,
    portal_url: pin ? `http://192.168.1.42:${p}/?pin=${pin}` : `http://192.168.1.42:${p}/`,
    opds_url: pin ? `http://192.168.1.42:${p}/opds?pin=${pin}` : `http://192.168.1.42:${p}/opds`,
    pin,
    books_available: preview.previewBooks.length,
  };
  return preview.previewWifi;
}

export async function stopWifiSync(): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>('stop_wifi_sync');
  }
  preview.previewWifi = null;
  return true;
}

export async function updateSettings(settings: ReaderSettings): Promise<AppStatusSnapshot> {
  if (isTauriRuntime()) {
    return invoke<AppStatusSnapshot>('update_settings', { settings });
  }
  preview.previewSettings = settings;
  return getAppStatus();
}

export async function setUiLocale(locale: string): Promise<AppStatusSnapshot> {
  if (isTauriRuntime()) {
    return invoke<AppStatusSnapshot>('set_ui_locale', { locale });
  }
  preview.previewSettings = { ...preview.previewSettings, ui_locale: locale || 'auto' };
  return getAppStatus();
}


export async function setBooksStorageDir(
  newDir: string | null,
  migrateExisting: boolean
): Promise<StorageLocationUpdate> {
  if (isTauriRuntime()) {
    return invoke<StorageLocationUpdate>('set_books_storage_dir', {
      newDir,
      migrateExisting,
    });
  }
  const normalized = newDir?.trim() ? newDir.trim() : null;
  preview.previewSettings = { ...preview.previewSettings, books_storage_dir: normalized };
  const st = await getAppStatus();
  return {
    effective_books_dir: st.effective_books_dir,
    is_custom: normalized !== null,
    books_moved: migrateExisting ? preview.previewBooks.length : 0,
    status: st,
  };
}

export async function pickBooksStorageFolder(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_books_storage_folder');
  }
  return '/Books/Raivo-Archive';
}

export async function openBooksFolder(): Promise<void> {
  if (isTauriRuntime()) {
    return invoke<void>('open_books_folder');
  }
}

export async function checkForUpdates(): Promise<UpdateCheckResult> {
  if (isTauriRuntime()) {
    return invoke<UpdateCheckResult>('check_for_updates');
  }
  return {
    current_version: '0.5.0',
    latest_version: '0.5.0',
    latest_tag: 'v0.5.0',
    update_available: false,
    release_url: 'https://github.com/Raviolli1/Raivo-Archive/releases/tag/v0.5.0',
    release_notes: 'Preview mode — running the latest version.',
    published_at: new Date().toISOString(),
    installer_asset_name: 'Raivo.Archive_0.5.0_x64_en-US.msi',
    installer_download_url:
      'https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.5.0/Raivo.Archive_0.5.0_x64_en-US.msi',
    installer_size_bytes: 11_894_784,
    checksums_url:
      'https://github.com/Raviolli1/Raivo-Archive/releases/download/v0.5.0/SHA256SUMS.txt',
    direct_install_supported: false,
    checked_at: Math.floor(Date.now() / 1000),
  };
}

export async function installLatestUpdate(
  update?: UpdateCheckResult
): Promise<UpdateInstallOutcome> {
  if (isTauriRuntime()) {
    return invoke<UpdateInstallOutcome>('install_latest_update');
  }
  const tag = update?.latest_tag ?? 'latest';
  return {
    mode: 'opened_release_page',
    message: `Opened GitHub Release ${tag}.`,
    installer_path: null,
    sha256_hex: null,
  };
}

export async function openReleasePage(url: string): Promise<void> {
  if (isTauriRuntime()) {
    return invoke<void>('open_release_page', { url });
  }
  window.open(url, '_blank', 'noopener,noreferrer');
}


export async function pickBookFile(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_book_file');
  }
  return null;
}

export async function pickFolderPath(title?: string): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_folder_path', { title: title ?? null });
  }
  return null;
}

export async function pickCatalogFile(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_catalog_file');
  }
  return null;
}

export async function openLocalFolder(path: string): Promise<void> {
  if (isTauriRuntime()) {
    return invoke<void>('open_local_folder', { path });
  }
}


export async function pickRpkFile(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_rpk_file');
  }
  return null;
}

export async function pickCodecFile(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_codec_file');
  }
  return null;
}

export async function pickExportSavePath(
  defaultName: string,
  format: 'epub' | 'html' | 'rbk' | 'md' | 'json' | 'backup' | 'zip'
): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_export_save_path', { defaultName, format });
  }
  return null;
}


// ============================================================================
// Portable Reading State Backup & Encrypted Nostr NIP-78 Sync
// ============================================================================

export async function exportReadingStateBackup(
  outputPath: string | null = null,
  passphrase: string | null = null,
  deviceLabel: string | null = null
): Promise<BackupExportResult> {
  if (isTauriRuntime()) {
    return invoke<BackupExportResult>('export_reading_state_backup', {
      outputPath,
      passphrase,
      deviceLabel,
    });
  }
  const reading_progress = Object.fromEntries(preview.previewProgress.entries());
  const annotations = Object.fromEntries(preview.previewAnnotations.entries());
  const book_metadata: Record<string, unknown> = {};
  for (const b of preview.previewBooks) {
    book_metadata[b.file_sha256.toLowerCase()] = {
      file_sha256: b.file_sha256.toLowerCase(),
      pinned_by_user: b.pinned_by_user,
      reading_status: b.reading_status ?? 'unread',
      shelves: b.shelves ?? [],
      tags: b.tags ?? [],
      series_name: b.series_name ?? null,
      series_index: b.series_index ?? null,
      isbn13: b.isbn13 ?? null,
      doi: b.doi ?? null,
      updated_at: b.metadata_updated_at ?? 0,
    };
  }
  // Explicitly omit OPDS passwords and private keys in preview backups too.
  const opds_catalogs = preview.previewOpdsCatalogs.map((c) => ({
    id: c.id,
    alias: c.alias,
    url: c.url,
    search_template: c.search_template,
    feed_format: c.feed_format,
    enabled: c.enabled,
    trust_priority: c.trust_priority,
  }));
  const payload = {
    schema_version: 1,
    exported_at: Math.floor(Date.now() / 1000),
    app_version: '0.16.1',
    device_label: deviceLabel?.trim() || null,
    reading_progress,
    annotations,
    book_metadata,
    custom_shelves: await listLibraryShelves(),
    curators: [],
    opds_catalogs,
    nostr_relays: preview.previewNostrRelays,
  };
  const content = JSON.stringify(payload, null, 2);
  let annotationCount = 0;
  for (const list of preview.previewAnnotations.values()) annotationCount += list.length;
  return {
    encrypted: Boolean(passphrase?.trim()),
    output_path: outputPath,
    byte_len: content.length,
    progress_count: preview.previewProgress.size,
    annotation_count: annotationCount,
    metadata_count: Object.keys(book_metadata).length,
    shelf_count: payload.custom_shelves.length,
    curator_count: preview.previewCurators.length,
    content,
  };
}

export async function importReadingStateBackup(opts: {
  path?: string | null;
  rawJson?: string | null;
  passphrase?: string | null;
}): Promise<BackupImportReport> {
  if (isTauriRuntime()) {
    return invoke<BackupImportReport>('import_reading_state_backup', {
      path: opts.path ?? null,
      rawJson: opts.rawJson ?? null,
      passphrase: opts.passphrase ?? null,
    });
  }
  const parsed = opts.rawJson ? JSON.parse(opts.rawJson) : null;
  const shelves = Array.isArray(parsed?.custom_shelves) ? (parsed.custom_shelves as string[]) : [];
  if (shelves.length > 0) {
    preview.previewCustomShelves = normalizeLabels([...preview.previewCustomShelves, ...shelves]);
  }
  return {
    was_encrypted: parsed?.format === 'raivo-encrypted-backup-v1',
    progress_merged: Object.keys(parsed?.reading_progress ?? {}).length,
    annotations_merged: 0,
    metadata_merged: Object.keys(parsed?.book_metadata ?? {}).length,
    shelves_total: preview.previewCustomShelves.length,
    curators_added: 0,
    opds_added: 0,
    relays_added: 0,
  };
}

export async function pickBackupImportFile(): Promise<string | null> {
  if (isTauriRuntime()) {
    return invoke<string | null>('pick_backup_import_file');
  }
  return null;
}

export async function pushReadingStateToNostr(
  passphrase: string | null = null,
  deviceLabel: string | null = null
): Promise<NostrSyncPushReport> {
  if (isTauriRuntime()) {
    return invoke<NostrSyncPushReport>('push_reading_state_to_nostr', {
      passphrase,
      deviceLabel,
    });
  }
  return {
    event_id: 'preview-nip78-event-id',
    publisher_pubkey: preview.previewNostrIdentity.pubkey_hex,
    byte_len: 512,
    accepted_relays: preview.previewNostrRelays.filter((r) => r.enabled).map((r) => r.url),
    rejected_relays: [],
  };
}

export async function pullReadingStateFromNostr(
  passphrase: string | null = null
): Promise<NostrSyncPullReport> {
  if (isTauriRuntime()) {
    return invoke<NostrSyncPullReport>('pull_reading_state_from_nostr', { passphrase });
  }
  return {
    relays_queried: preview.previewNostrRelays.filter((r) => r.enabled).length,
    relays_failed: [],
    event_id: null,
    event_created_at: null,
    import_report: null,
  };
}

export async function exportNostrSyncSecret(): Promise<NostrSyncKeyBundle> {
  if (isTauriRuntime()) {
    return invoke<NostrSyncKeyBundle>('export_nostr_sync_secret');
  }
  return {
    pubkey_hex: preview.previewNostrIdentity.pubkey_hex,
    secret_key_hex: preview.previewNostrSecretHex,
  };
}

export async function importNostrSyncSecret(secretKeyHex: string): Promise<NostrIdentityView> {
  if (isTauriRuntime()) {
    return invoke<NostrIdentityView>('import_nostr_sync_secret', { secretKeyHex });
  }
  const clean = secretKeyHex.trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(clean)) {
    throw new Error('Nostr secret key must be 64 hexadecimal characters (32 bytes).');
  }
  preview.previewNostrSecretHex = clean;
  return { ...preview.previewNostrIdentity };
}





