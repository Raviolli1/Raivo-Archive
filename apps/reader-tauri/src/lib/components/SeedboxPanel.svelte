<script lang="ts">
  import { onMount } from 'svelte';
  import {
    clearSeedboxConfig,
    exportSeedboxPackZip,
    getSeedboxConfig,
    getSeedboxStatus,
    isTauriRuntime,
    pickExportSavePath,
    previewSeedboxPlan,
    pushSeedboxPlan,
    saveSeedboxConfig,
  } from '../backend';
  import { formatBytes, formatRate, shortHash } from '../format';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import type {
    SeedboxClientKind,
    SeedboxPlan,
    SeedboxPlanRequest,
    SeedboxStatusSnapshot,
  } from '../types';

  interface Props {
    activeLocale: UiLocaleCode;
    onnotice: (next: { kind: 'info' | 'error'; text: string } | null) => void;
  }

  let { activeLocale, onnotice }: Props = $props();

  const t = $derived(createTranslator(activeLocale));

  const GIB = 1024 * 1024 * 1024;

  // Connection form state
  let configured = $state<boolean>(false);
  let client = $state<SeedboxClientKind>('qbittorrent');
  let url = $state<string>('');
  let username = $state<string>('');
  let passwordDraft = $state<string>('');
  let hasPassword = $state<boolean>(false);
  let tag = $state<string>('raivo-archive');
  let category = $state<string>('');
  let savePath = $state<string>('');
  let budgetGb = $state<number>(500);
  let maxSeeders = $state<number>(10);
  let paused = $state<boolean>(false);

  // Live telemetry state
  let liveStatus = $state<SeedboxStatusSnapshot | null>(null);
  let connectionError = $state<string | null>(null);
  let connecting = $state<boolean>(false);

  // Planner & export state
  let includeCurators = $state<boolean>(true);
  let includeLocalLibrary = $state<boolean>(false);
  let swarmTrackerInput = $state<string>('');
  let matchQuery = $state<string>('');
  let maxShardGb = $state<number>(0);
  let maxTorrents = $state<number>(250);
  let plan = $state<SeedboxPlan | null>(null);
  let plannerBusy = $state<boolean>(false);

  const hasAnyPlanSource = $derived(
    includeCurators || includeLocalLibrary || swarmTrackerInput.trim().length > 0
  );

  function applyConfigView(cfg: Awaited<ReturnType<typeof getSeedboxConfig>>) {
    configured = cfg.configured;
    client = cfg.client;
    url = cfg.url;
    username = cfg.username ?? '';
    hasPassword = cfg.has_password;
    passwordDraft = '';
    tag = cfg.tag || 'raivo-archive';
    category = cfg.category ?? '';
    savePath = cfg.save_path ?? '';
    budgetGb = Math.max(1, Math.round(cfg.disk_budget_bytes / GIB));
    maxSeeders = cfg.target_max_seeders;
    paused = cfg.paused;
  }

  onMount(async () => {
    try {
      const cfg = await getSeedboxConfig();
      applyConfigView(cfg);
      if (cfg.configured) {
        await refreshLiveStatus(true);
      }
    } catch {
      // Non-fatal on initial load
    }
  });

  async function refreshLiveStatus(silent = false) {
    if (!configured && !url.trim()) return;
    connecting = true;
    connectionError = null;
    try {
      liveStatus = await getSeedboxStatus();
    } catch (err) {
      liveStatus = null;
      const msg = err instanceof Error ? err.message : String(err);
      connectionError = msg;
      if (!silent) {
        onnotice({ kind: 'error', text: msg });
      }
    } finally {
      connecting = false;
    }
  }

  async function handleSaveAndTest(e: SubmitEvent) {
    e.preventDefault();
    if (!url.trim() || connecting) return;
    connecting = true;
    connectionError = null;
    onnotice(null);
    try {
      const saved = await saveSeedboxConfig({
        client,
        url: url.trim(),
        username: username.trim() || null,
        // Undefined/null preserves an existing saved password on the backend.
        password: passwordDraft.length > 0 ? passwordDraft : null,
        tag: tag.trim() || 'raivo-archive',
        category: client === 'qbittorrent' ? category.trim() || null : null,
        save_path: savePath.trim() || null,
        disk_budget_bytes: Math.max(1, Math.floor(budgetGb)) * GIB,
        target_max_seeders: Math.max(0, Math.floor(maxSeeders)),
        paused,
      });
      applyConfigView(saved);
      try {
        const snap = await getSeedboxStatus();
        liveStatus = snap;
        onnotice({
          kind: 'info',
          text: t('settings.seedbox.saved_connected', {
            client: snap.client === 'qbittorrent' ? 'qBittorrent' : 'Transmission',
            version: snap.client_version,
            seeding: snap.seeding_count,
            managed: snap.managed_count,
          }),
        });
      } catch (connErr) {
        liveStatus = null;
        const msg = connErr instanceof Error ? connErr.message : String(connErr);
        connectionError = msg;
        onnotice({
          kind: 'error',
          text: t('settings.seedbox.saved_only', { error: msg }),
        });
      }
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      connecting = false;
    }
  }

  async function handleDisconnect() {
    if (connecting) return;
    connecting = true;
    onnotice(null);
    try {
      const cleared = await clearSeedboxConfig();
      applyConfigView(cleared);
      liveStatus = null;
      connectionError = null;
      plan = null;
      onnotice({ kind: 'info', text: t('settings.seedbox.disconnected') });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      connecting = false;
    }
  }

  function buildPlanRequest(): SeedboxPlanRequest {
    return {
      include_curators: includeCurators,
      include_local_library: includeLocalLibrary,
      swarm_tracker_input: swarmTrackerInput.trim() || null,
      disk_budget_bytes: Math.max(1, Math.floor(budgetGb)) * GIB,
      max_seeders: Math.max(0, Math.floor(maxSeeders)),
      max_shard_size_bytes: maxShardGb > 0 ? Math.floor(maxShardGb * GIB) : null,
      match_query: matchQuery.trim() || null,
      max_torrents: Math.max(1, Math.floor(maxTorrents || 250)),
      check_existing_on_seedbox: configured,
    };
  }

  async function handlePreviewPlan() {
    if (plannerBusy || !hasAnyPlanSource) return;
    plannerBusy = true;
    onnotice(null);
    try {
      plan = await previewSeedboxPlan(buildPlanRequest());
      if (plan.selected.length === 0) {
        onnotice({ kind: 'info', text: t('settings.seedbox.plan_empty') });
      }
    } catch (err) {
      plan = null;
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      plannerBusy = false;
    }
  }

  async function handlePushToSeedbox() {
    if (plannerBusy || !configured || !hasAnyPlanSource) return;
    plannerBusy = true;
    onnotice(null);
    try {
      const report = await pushSeedboxPlan(buildPlanRequest());
      if (report.status) {
        liveStatus = report.status;
        connectionError = null;
      }
      if (report.failed_count > 0) {
        onnotice({
          kind: 'error',
          text: t('settings.seedbox.push_partial', {
            pushed: report.pushed_count,
            failed: report.failed_count,
            tag: report.tag,
          }),
        });
      } else {
        onnotice({
          kind: 'info',
          text: t('settings.seedbox.push_done', {
            pushed: report.pushed_count,
            torrents: report.pushed_torrent_files,
            magnets: report.pushed_magnets,
            bytes: formatBytes(report.pushed_bytes),
            tag: report.tag,
          }),
        });
      }
      // Refresh preview so already-pushed items reflect their new status.
      try {
        plan = await previewSeedboxPlan(buildPlanRequest());
      } catch {
        // Ignore follow-up preview errors after a successful push.
      }
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      plannerBusy = false;
    }
  }

  async function handleExportZip() {
    if (plannerBusy || !hasAnyPlanSource) return;
    plannerBusy = true;
    onnotice(null);
    try {
      let outputPath: string | null = null;
      if (isTauriRuntime()) {
        outputPath = await pickExportSavePath('raivo-seedbox-pack', 'zip');
        if (outputPath === null) return;
      }
      const res = await exportSeedboxPackZip(buildPlanRequest(), outputPath);
      onnotice({
        kind: 'info',
        text: t('settings.seedbox.zip_done', {
          count: res.total_swarms,
          torrents: res.torrent_files_included,
          magnets: res.magnet_links_included,
          size: formatBytes(res.byte_len),
          path: res.output_path,
        }),
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      plannerBusy = false;
    }
  }
</script>

<section class="panel" id="seedbox-mode-panel">
  <div class="meter-header" style="margin-bottom: 6px;">
    <div>
      <h2 style="margin: 0;">{t('settings.seedbox.title')}</h2>
    </div>
    <div class="meta-line">
      {#if liveStatus?.connected}
        <span class="tag tag-sage">
          <span class="seedbox-dot" aria-hidden="true"></span>
          {t('settings.seedbox.badge_connected', { version: liveStatus.client_version })}
        </span>
      {:else if configured}
        <span class="tag tag-amber">{t('settings.seedbox.badge_configured')}</span>
      {:else}
        <span class="tag">{t('settings.seedbox.badge_offline')}</span>
      {/if}
    </div>
  </div>
  <p class="panel-sub">{t('settings.seedbox.sub')}</p>

  {#if liveStatus?.connected}
    <div class="seedbox-stats-grid">
      <div class="seedbox-stat-card">
        <div class="seedbox-stat-label">{t('settings.seedbox.stat_swarms')}</div>
        <div class="seedbox-stat-value">
          {liveStatus.seeding_count} / {liveStatus.managed_count}
        </div>
        <div class="seedbox-stat-sub">
          {t('settings.seedbox.stat_swarms_sub', {
            seeding: liveStatus.seeding_count,
            downloading: liveStatus.downloading_count,
            total: liveStatus.total_seedbox_torrents,
          })}
        </div>
      </div>

      <div class="seedbox-stat-card">
        <div class="seedbox-stat-label">{t('settings.seedbox.stat_ratio')}</div>
        <div class="seedbox-stat-value">{liveStatus.overall_ratio.toFixed(2)}×</div>
        <div class="seedbox-stat-sub">
          {t('settings.seedbox.stat_ratio_sub', {
            up: formatBytes(liveStatus.total_uploaded_bytes),
            down: formatBytes(liveStatus.total_downloaded_bytes),
          })}
        </div>
      </div>

      <div class="seedbox-stat-card">
        <div class="seedbox-stat-label">{t('settings.seedbox.stat_speed')}</div>
        <div class="seedbox-stat-value">↑ {formatRate(liveStatus.upload_rate_bps)}</div>
        <div class="seedbox-stat-sub">
          {t('settings.seedbox.stat_speed_sub', {
            up: formatRate(liveStatus.upload_rate_bps),
            down: formatRate(liveStatus.download_rate_bps),
          })}
        </div>
      </div>

      <div class="seedbox-stat-card">
        <div class="seedbox-stat-label">{t('settings.seedbox.stat_disk')}</div>
        <div class="seedbox-stat-value">{formatBytes(liveStatus.managed_size_bytes)}</div>
        <div class="seedbox-stat-sub">
          {t('settings.seedbox.stat_disk_sub', { tag: liveStatus.tag })}
        </div>
      </div>
    </div>

    {#if liveStatus.managed_torrents.length > 0}
      <details class="seedbox-torrents-details">
        <summary>
          {t('settings.seedbox.torrents_summary', { count: liveStatus.managed_torrents.length })}
        </summary>
        <div class="seedbox-list">
          {#each liveStatus.managed_torrents.slice(0, 50) as item, idx (`${item.infohash}:${idx}`)}
            <div class="seedbox-row">
              <div class="seedbox-row-main">
                <div class="seedbox-row-title">{item.name}</div>
                <div class="meta-line">
                  <span class={`tag ${item.is_seeding ? 'tag-sage' : 'tag-amber'}`}>
                    {item.state} · {item.progress_pct.toFixed(0)}%
                  </span>
                  <span>{formatBytes(item.size_bytes)}</span>
                  <span>{item.ratio.toFixed(2)}×</span>
                  {#if item.upload_rate_bps > 0}
                    <span>↑ {formatRate(item.upload_rate_bps)}</span>
                  {/if}
                </div>
              </div>
              <span class="mono seedbox-hash" dir="ltr">{shortHash(item.infohash)}</span>
            </div>
          {/each}
        </div>
      </details>
    {/if}
  {/if}

  {#if connectionError}
    <p class="seedbox-error">{connectionError}</p>
  {/if}

  <form onsubmit={handleSaveAndTest}>
    <div class="form-grid">
      <div class="field">
        <label for="seedbox-client">{t('settings.seedbox.client_label')}</label>
        <select id="seedbox-client" bind:value={client}>
          <option value="qbittorrent">{t('settings.seedbox.client_qbit')}</option>
          <option value="transmission">{t('settings.seedbox.client_transmission')}</option>
        </select>
      </div>

      <div class="field" style="grid-column: span 2;">
        <label for="seedbox-url">{t('settings.seedbox.url_label')}</label>
        <input
          id="seedbox-url"
          type="url"
          dir="ltr"
          placeholder={client === 'qbittorrent'
            ? 'https://seedbox.example.com/qbittorrent'
            : 'https://seedbox.example.com/transmission/rpc'}
          bind:value={url}
        />
      </div>

      <div class="field">
        <label for="seedbox-username">{t('settings.seedbox.username_label')}</label>
        <input
          id="seedbox-username"
          type="text"
          dir="ltr"
          autocomplete="off"
          placeholder="admin"
          bind:value={username}
        />
      </div>

      <div class="field">
        <label for="seedbox-password">{t('settings.seedbox.password_label')}</label>
        <input
          id="seedbox-password"
          type="password"
          dir="ltr"
          autocomplete="off"
          placeholder={hasPassword
            ? t('settings.seedbox.password_saved_placeholder')
            : t('settings.seedbox.password_placeholder')}
          bind:value={passwordDraft}
        />
      </div>

      <div class="field">
        <label for="seedbox-tag">{t('settings.seedbox.tag_label')}</label>
        <input
          id="seedbox-tag"
          type="text"
          dir="ltr"
          placeholder="raivo-archive"
          bind:value={tag}
        />
      </div>

      {#if client === 'qbittorrent'}
        <div class="field">
          <label for="seedbox-category">{t('settings.seedbox.category_label')}</label>
          <input
            id="seedbox-category"
            type="text"
            dir="ltr"
            placeholder="books"
            bind:value={category}
          />
        </div>
      {/if}

      <div class="field">
        <label for="seedbox-save-path">{t('settings.seedbox.save_path_label')}</label>
        <input
          id="seedbox-save-path"
          type="text"
          dir="ltr"
          placeholder="/downloads/raivo"
          bind:value={savePath}
        />
      </div>

      <div class="field">
        <label for="seedbox-budget">{t('settings.seedbox.budget_label', { gb: budgetGb })}</label>
        <input
          id="seedbox-budget"
          type="number"
          min="1"
          max="50000"
          step="1"
          bind:value={budgetGb}
        />
      </div>

      <div class="field">
        <label for="seedbox-max-seeders">{t('settings.seedbox.max_seeders_label')}</label>
        <input
          id="seedbox-max-seeders"
          type="number"
          min="0"
          max="1000"
          step="1"
          bind:value={maxSeeders}
        />
      </div>
    </div>

    <label class="facet-toggle" style="cursor: pointer; margin: 4px 0 12px;">
      <input id="seedbox-paused-toggle" type="checkbox" bind:checked={paused} />
      {t('settings.seedbox.paused_toggle')}
    </label>

    <div class="action-row" style="flex-wrap: wrap;">
      <button
        id="seedbox-save-test-btn"
        type="submit"
        class="btn btn-primary btn-sm"
        disabled={connecting || !url.trim()}
      >
        {connecting ? t('settings.seedbox.testing') : t('settings.seedbox.save_test_btn')}
      </button>
      {#if configured}
        <button
          id="seedbox-refresh-btn"
          type="button"
          class="btn btn-secondary btn-sm"
          disabled={connecting}
          onclick={() => void refreshLiveStatus(false)}
        >
          {t('settings.seedbox.refresh_btn')}
        </button>
        <button
          id="seedbox-disconnect-btn"
          type="button"
          class="btn btn-ghost btn-sm"
          disabled={connecting}
          onclick={() => void handleDisconnect()}
        >
          {t('settings.seedbox.disconnect_btn')}
        </button>
      {/if}
    </div>
  </form>

  <div class="seedbox-planner-section">
    <h3>{t('settings.seedbox.planner_title')}</h3>
    <p class="panel-sub" style="margin-bottom: 10px;">{t('settings.seedbox.planner_sub')}</p>

    <div class="seedbox-source-toggles">
      <label class="facet-toggle" style="cursor: pointer;">
        <input id="seedbox-src-curators" type="checkbox" bind:checked={includeCurators} />
        {t('settings.seedbox.src_curators')}
      </label>
      <label class="facet-toggle" style="cursor: pointer;">
        <input id="seedbox-src-library" type="checkbox" bind:checked={includeLocalLibrary} />
        {t('settings.seedbox.src_library')}
      </label>
    </div>

    <div class="form-grid" style="margin-top: 10px;">
      <div class="field" style="grid-column: 1 / -1;">
        <label for="seedbox-tracker-input">{t('settings.seedbox.tracker_label')}</label>
        <textarea
          id="seedbox-tracker-input"
          rows="2"
          dir="ltr"
          class="seedbox-textarea"
          placeholder={t('settings.seedbox.tracker_placeholder')}
          bind:value={swarmTrackerInput}
        ></textarea>
      </div>
      <div class="field">
        <label for="seedbox-match-query">{t('settings.seedbox.match_label')}</label>
        <input
          id="seedbox-match-query"
          type="text"
          placeholder={t('settings.seedbox.match_placeholder')}
          bind:value={matchQuery}
        />
      </div>
      <div class="field">
        <label for="seedbox-max-shard-gb">{t('settings.seedbox.max_shard_gb_label')}</label>
        <input
          id="seedbox-max-shard-gb"
          type="number"
          min="0"
          max="5000"
          step="1"
          bind:value={maxShardGb}
        />
      </div>
      <div class="field">
        <label for="seedbox-max-torrents">{t('settings.seedbox.max_torrents_label')}</label>
        <input
          id="seedbox-max-torrents"
          type="number"
          min="1"
          max="2000"
          step="1"
          bind:value={maxTorrents}
        />
      </div>
    </div>

    <div class="action-row" style="flex-wrap: wrap; margin-top: 8px;">
      <button
        id="seedbox-preview-plan-btn"
        type="button"
        class="btn btn-secondary btn-sm"
        disabled={plannerBusy || !hasAnyPlanSource}
        onclick={() => void handlePreviewPlan()}
      >
        {plannerBusy ? t('settings.seedbox.working') : t('settings.seedbox.preview_btn')}
      </button>
      <button
        id="seedbox-push-btn"
        type="button"
        class="btn btn-primary btn-sm"
        disabled={plannerBusy || !configured || !hasAnyPlanSource}
        onclick={() => void handlePushToSeedbox()}
      >
        {t('settings.seedbox.push_btn')}
      </button>
      <button
        id="seedbox-export-zip-btn"
        type="button"
        class="btn btn-secondary btn-sm"
        disabled={plannerBusy || !hasAnyPlanSource}
        onclick={() => void handleExportZip()}
      >
        {t('settings.seedbox.export_zip_btn')}
      </button>
    </div>

    {#if plan}
      <div class="seedbox-plan-box">
        <div class="meta-line" style="margin-bottom: 8px;">
          <span class="tag tag-accent">
            {t('settings.seedbox.plan_summary', {
              selected: plan.selected.length,
              total: plan.total_candidates,
              bytes: formatBytes(plan.selected_bytes),
              remaining: formatBytes(plan.remaining_budget_bytes),
            })}
          </span>
          {#if plan.already_on_seedbox_count > 0 || plan.skipped_over_budget_count > 0}
            <span class="tag">
              {t('settings.seedbox.plan_skipped', {
                existing: plan.already_on_seedbox_count,
                over: plan.skipped_over_budget_count,
              })}
            </span>
          {/if}
          {#if plan.with_torrent_file_count > 0}
            <span class="tag tag-sage">
              {plan.with_torrent_file_count} {t('settings.seedbox.col_torrent_file')}
            </span>
          {/if}
          {#if plan.magnet_only_count > 0}
            <span class="tag">
              {plan.magnet_only_count} {t('settings.seedbox.col_magnet_only')}
            </span>
          {/if}
        </div>

        {#if plan.warnings.length > 0}
          <div class="meta-line" style="margin-bottom: 8px;">
            {#each plan.warnings as w, idx (idx)}
              <span class="tag tag-amber">{w}</span>
            {/each}
          </div>
        {/if}

        {#if plan.selected.length > 0}
          <div class="seedbox-list">
            {#each plan.selected.slice(0, 40) as cand, idx (`${cand.infohash}:${idx}`)}
              <div class="seedbox-row">
                <div class="seedbox-row-main">
                  <div class="seedbox-row-title">{cand.name}</div>
                  <div class="meta-line">
                    <span class="tag">{cand.source}</span>
                    <span class="tag">{cand.tier}</span>
                    <span class={`tag ${cand.has_torrent_file ? 'tag-sage' : ''}`}>
                      {cand.has_torrent_file
                        ? t('settings.seedbox.col_torrent_file')
                        : t('settings.seedbox.col_magnet_only')}
                    </span>
                    {#if cand.size_bytes > 0}
                      <span>{formatBytes(cand.size_bytes)}</span>
                    {/if}
                    <span class="mono" dir="ltr">{shortHash(cand.infohash)}</span>
                  </div>
                </div>
                <div style="flex-shrink: 0;">
                  {#if cand.estimated_seeders != null}
                    <span class={`tag ${cand.estimated_seeders <= 3 ? 'tag-amber' : 'tag-sage'}`}>
                      {t('settings.seedbox.seeders_badge', { count: cand.estimated_seeders })}
                    </span>
                  {:else}
                    <span class="tag">{t('settings.seedbox.seeders_unknown')}</span>
                  {/if}
                </div>
              </div>
            {/each}
          </div>
        {/if}
      </div>
    {/if}
  </div>
</section>

<style>
  .seedbox-dot {
    display: inline-block;
    width: 7px;
    height: 7px;
    border-radius: 999px;
    background: var(--sage);
    margin-inline-end: 5px;
  }

  .seedbox-stats-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(175px, 1fr));
    gap: 10px;
    margin-bottom: 14px;
  }

  .seedbox-stat-card {
    background: var(--bg-page);
    border: 1px solid var(--border-hairline);
    border-radius: var(--radius-sm);
    padding: 10px 12px;
  }

  .seedbox-stat-label {
    font-size: 0.74rem;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--ink-muted);
    margin-bottom: 2px;
  }

  .seedbox-stat-value {
    font-size: 1.15rem;
    font-weight: 700;
    color: var(--ink-primary);
    font-variant-numeric: tabular-nums;
  }

  .seedbox-stat-sub {
    font-size: 0.78rem;
    color: var(--ink-secondary);
    margin-top: 2px;
  }

  .seedbox-torrents-details {
    margin-bottom: 14px;
  }

  .seedbox-torrents-details summary {
    cursor: pointer;
    font-size: 0.85rem;
    font-weight: 600;
    color: var(--ink-secondary);
    margin-bottom: 8px;
  }

  .seedbox-error {
    margin: 0 0 12px;
    padding: 8px 10px;
    border-radius: var(--radius-sm);
    background: var(--danger-soft);
    color: var(--danger);
    font-size: 0.84rem;
  }

  .seedbox-planner-section {
    margin-top: 18px;
    padding-top: 16px;
    border-top: 1px solid var(--border-hairline);
  }

  .seedbox-planner-section h3 {
    margin: 0 0 4px;
    font-size: 0.98rem;
  }

  .seedbox-source-toggles {
    display: flex;
    flex-wrap: wrap;
    gap: 14px;
  }

  .seedbox-textarea {
    width: 100%;
    resize: vertical;
    font-family: var(--font-mono);
    font-size: 0.82rem;
    padding: 8px 10px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-sm);
    background: var(--bg-page);
    color: var(--ink-primary);
  }

  .seedbox-plan-box {
    margin-top: 12px;
    padding-top: 12px;
    border-top: 1px solid var(--border-hairline);
  }

  .seedbox-list {
    max-height: 240px;
    overflow-y: auto;
    border: 1px solid var(--border-hairline);
    border-radius: var(--radius-sm);
    background: var(--bg-page);
  }

  .seedbox-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--border-hairline);
    font-size: 0.84rem;
  }

  .seedbox-row:last-child {
    border-bottom: none;
  }

  .seedbox-row-main {
    min-width: 0;
  }

  .seedbox-row-title {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    margin-bottom: 2px;
  }

  .seedbox-hash {
    flex-shrink: 0;
    font-size: 0.78rem;
    color: var(--ink-muted);
  }
</style>
