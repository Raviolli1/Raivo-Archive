import { invoke } from '@tauri-apps/api/core';
import type {
  SaveSeedboxConfigRequest,
  SeedboxConfigView,
  SeedboxPlan,
  SeedboxPlanRequest,
  SeedboxPushReport,
  SeedboxStatusSnapshot,
  SeedboxZipExportResult,
} from '../types';
import { isTauriRuntime } from './runtime';

const DEFAULT_BUDGET = 500 * 1024 * 1024 * 1024;

let previewSeedboxConfig: SeedboxConfigView = {
  configured: false,
  client: 'qbittorrent',
  url: '',
  username: null,
  has_password: false,
  tag: 'raivo-archive',
  category: null,
  save_path: null,
  disk_budget_bytes: DEFAULT_BUDGET,
  target_max_seeders: 10,
  paused: false,
};

export async function getSeedboxConfig(): Promise<SeedboxConfigView> {
  if (isTauriRuntime()) {
    return invoke<SeedboxConfigView>('get_seedbox_config');
  }
  return { ...previewSeedboxConfig };
}

export async function saveSeedboxConfig(
  req: SaveSeedboxConfigRequest
): Promise<SeedboxConfigView> {
  if (isTauriRuntime()) {
    return invoke<SeedboxConfigView>('save_seedbox_config', { req });
  }
  previewSeedboxConfig = {
    configured: Boolean(req.url.trim()),
    client: req.client,
    url: req.url.trim().replace(/\/+$/, ''),
    username: req.username?.trim() || null,
    has_password:
      req.password === undefined || req.password === null
        ? previewSeedboxConfig.has_password
        : req.password.length > 0,
    tag: req.tag?.trim() || 'raivo-archive',
    category: req.category?.trim() || null,
    save_path: req.save_path?.trim() || null,
    disk_budget_bytes: req.disk_budget_bytes ?? previewSeedboxConfig.disk_budget_bytes,
    target_max_seeders: req.target_max_seeders ?? previewSeedboxConfig.target_max_seeders,
    paused: req.paused ?? previewSeedboxConfig.paused,
  };
  return { ...previewSeedboxConfig };
}

export async function clearSeedboxConfig(): Promise<SeedboxConfigView> {
  if (isTauriRuntime()) {
    return invoke<SeedboxConfigView>('clear_seedbox_config');
  }
  previewSeedboxConfig = {
    configured: false,
    client: 'qbittorrent',
    url: '',
    username: null,
    has_password: false,
    tag: 'raivo-archive',
    category: null,
    save_path: null,
    disk_budget_bytes: DEFAULT_BUDGET,
    target_max_seeders: 10,
    paused: false,
  };
  return { ...previewSeedboxConfig };
}

export async function getSeedboxStatus(): Promise<SeedboxStatusSnapshot> {
  if (isTauriRuntime()) {
    return invoke<SeedboxStatusSnapshot>('get_seedbox_status');
  }
  if (!previewSeedboxConfig.configured) {
    throw new Error('Configure your seedbox URL first.');
  }
  return {
    connected: true,
    client: previewSeedboxConfig.client,
    client_version:
      previewSeedboxConfig.client === 'qbittorrent' ? 'v4.6.7 (Preview)' : '4.0.5 (Preview)',
    url: previewSeedboxConfig.url,
    tag: previewSeedboxConfig.tag,
    total_seedbox_torrents: 14,
    managed_count: 2,
    seeding_count: 2,
    downloading_count: 0,
    managed_size_bytes: 72 * 1024 * 1024,
    total_uploaded_bytes: 210 * 1024 * 1024,
    total_downloaded_bytes: 72 * 1024 * 1024,
    overall_ratio: 2.92,
    upload_rate_bps: 384 * 1024,
    download_rate_bps: 0,
    managed_torrents: [
      {
        infohash: 'a'.repeat(64),
        secondary_infohash: null,
        name: 'Raivo Public-Domain Starter Search Index',
        state: 'uploading',
        is_seeding: true,
        progress_pct: 100,
        size_bytes: 64 * 1024 * 1024,
        uploaded_bytes: 192 * 1024 * 1024,
        downloaded_bytes: 64 * 1024 * 1024,
        ratio: 3.0,
        upload_rate_bps: 320 * 1024,
        download_rate_bps: 0,
        tagged_raivo: true,
      },
    ],
  };
}

export async function previewSeedboxPlan(req: SeedboxPlanRequest): Promise<SeedboxPlan> {
  if (isTauriRuntime()) {
    return invoke<SeedboxPlan>('preview_seedbox_plan', { req });
  }
  const budget = req.disk_budget_bytes ?? previewSeedboxConfig.disk_budget_bytes;
  return {
    budget_bytes: budget,
    already_managed_bytes: 0,
    remaining_budget_bytes: budget,
    selected_bytes: 64 * 1024 * 1024,
    total_candidates: 1,
    already_on_seedbox_count: 0,
    skipped_over_budget_count: 0,
    with_torrent_file_count: 1,
    magnet_only_count: 0,
    selected: [
      {
        name: 'Raivo Public-Domain Starter Search Index',
        infohash: 'a'.repeat(64),
        secondary_infohash: null,
        magnet_uri: `magnet:?xt=urn:btmh:1220${'a'.repeat(64)}`,
        size_bytes: 64 * 1024 * 1024,
        estimated_seeders: 2,
        tier: 'search_index',
        source: 'Curator: Raivo Public-Domain Starter',
        has_torrent_file: true,
        already_on_seedbox: false,
      },
    ],
    warnings: [],
  };
}

export async function pushSeedboxPlan(req: SeedboxPlanRequest): Promise<SeedboxPushReport> {
  if (isTauriRuntime()) {
    return invoke<SeedboxPushReport>('push_seedbox_plan', { req });
  }
  const status = await getSeedboxStatus();
  return {
    client: previewSeedboxConfig.client,
    tag: previewSeedboxConfig.tag,
    pushed_count: 1,
    pushed_torrent_files: 1,
    pushed_magnets: 0,
    already_present_count: 0,
    failed_count: 0,
    pushed_bytes: 64 * 1024 * 1024,
    errors: [],
    status,
  };
}

export async function exportSeedboxPackZip(
  req: SeedboxPlanRequest,
  outputPath: string | null = null
): Promise<SeedboxZipExportResult> {
  if (isTauriRuntime()) {
    return invoke<SeedboxZipExportResult>('export_seedbox_pack_zip', { req, outputPath });
  }
  return {
    output_path: outputPath ?? 'raivo-seedbox-pack.zip',
    byte_len: 2048,
    total_swarms: 1,
    torrent_files_included: 1,
    magnet_links_included: 1,
    estimated_payload_bytes: 64 * 1024 * 1024,
    base64_zip: null,
    warnings: [],
  };
}
