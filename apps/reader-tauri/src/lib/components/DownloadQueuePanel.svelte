<script lang="ts">
  import { formatBytes, formatRate, sourceTierLabel } from '../format';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import type { CachedBookEntry, DownloadJob, SwarmTelemetrySnapshot } from '../types';

  interface Props {
    jobs: DownloadJob[];
    telemetry: SwarmTelemetrySnapshot;
    locale?: UiLocaleCode;
    onclose: () => void;
    onpause: (jobId: string) => void;
    onresume: (jobId: string) => void;
    oncancel: (jobId: string) => void;
    onclear: () => void;
    onopenbook: (book: CachedBookEntry) => void;
  }

  let {
    jobs,
    telemetry,
    locale = 'en',
    onclose,
    onpause,
    onresume,
    oncancel,
    onclear,
    onopenbook,
  }: Props = $props();

  const t = $derived(createTranslator(locale));

  const hasFinished = $derived(
    jobs.some((j) => j.state === 'completed' || j.state === 'failed' || j.state === 'cancelled')
  );

  function stateLabel(state: DownloadJob['state']): string {
    switch (state) {
      case 'queued':
        return t('queue.state_queued');
      case 'fetching_hot':
        return t('queue.state_hot');
      case 'fetching_magnet':
        return t('queue.state_magnet');
      case 'slicing_cold':
        return t('queue.state_slicing');
      case 'fetching_open_access':
        return t('queue.state_http');
      case 'verifying':
        return t('queue.state_verifying');
      case 'paused':
        return t('queue.state_paused');
      case 'cancelled':
        return t('queue.state_cancelled');
      case 'completed':
        return t('queue.state_completed');
      case 'failed':
        return t('queue.state_failed');
      default:
        return state;
    }
  }

  function isActiveState(state: DownloadJob['state']): boolean {
    return (
      state === 'queued' ||
      state === 'fetching_hot' ||
      state === 'fetching_magnet' ||
      state === 'slicing_cold' ||
      state === 'fetching_open_access' ||
      state === 'verifying'
    );
  }

  function stateBadgeClass(state: DownloadJob['state']): string {
    if (state === 'completed') return 'tag-sage';
    if (state === 'failed' || state === 'cancelled') return 'tag-danger';
    if (state === 'paused') return 'tag-amber';
    return 'tag-accent';
  }

  function jobPct(job: DownloadJob): number {
    return Math.max(0, Math.min(100, Math.round(job.progress_percent || 0)));
  }

  function jobTransferSummary(job: DownloadJob): string {
    const piecesTotal = job.pieces_total ?? 0;
    const piecesDone = job.pieces_done ?? 0;
    const bytesDone = job.bytes_downloaded ?? 0;
    const bytesTotal = job.total_bytes ?? null;
    if (piecesTotal > 0) {
      return t('queue.pieces', { done: piecesDone, total: piecesTotal });
    }
    if (bytesTotal && bytesTotal > 0) {
      return `${formatBytes(bytesDone)} / ${formatBytes(bytesTotal)}`;
    }
    if (bytesDone > 0) {
      return formatBytes(bytesDone);
    }
    return '—';
  }
</script>

<div
  class="modal-backdrop queue-backdrop"
  role="presentation"
  onclick={(e) => {
    if (e.target === e.currentTarget) onclose();
  }}
>
  <div class="queue-drawer" role="dialog" aria-modal="true" aria-label={t('queue.title')}>
    <header class="queue-header">
      <div>
        <h2 style="margin: 0;">{t('queue.title')}</h2>
        <p class="panel-sub" style="margin: 3px 0 0;">{t('queue.subtitle')}</p>
      </div>
      <div class="action-row" style="gap: 6px;">
        {#if hasFinished}
          <button id="queue-clear-btn" type="button" class="btn btn-secondary btn-sm" onclick={onclear}>
            {t('queue.clear_finished')}
          </button>
        {/if}
        <button id="queue-close-btn" type="button" class="btn btn-ghost btn-sm" onclick={onclose}>✕</button>
      </div>
    </header>

    <section class="queue-telemetry-grid" aria-label={t('queue.title')}>
      <div class="queue-stat">
        <span class="queue-stat-label">{t('queue.down_rate')}</span>
        <strong class="mono">↓ {formatRate(telemetry.total_download_rate_bps)}</strong>
      </div>
      <div class="queue-stat">
        <span class="queue-stat-label">{t('queue.up_rate')}</span>
        <strong class="mono">↑ {formatRate(telemetry.total_upload_rate_bps)}</strong>
      </div>
      <div class="queue-stat">
        <span class="queue-stat-label">{t('queue.peers_seeds')}</span>
        <strong class="mono">{telemetry.total_active_peers} / {telemetry.total_active_seeds}</strong>
      </div>
      <div class="queue-stat">
        <span class="queue-stat-label">{t('queue.seeding_cap')}</span>
        <strong class="mono">
          {telemetry.seeding_books} · {telemetry.upload_limit_kbps === 0
            ? t('library.unlimited')
            : `${telemetry.upload_limit_kbps} KiB/s`}
        </strong>
      </div>
    </section>

    <div class="queue-list">
      {#if jobs.length === 0}
        <div class="empty-state" style="padding: 36px 18px;">
          <p style="margin: 0;">{t('queue.empty')}</p>
        </div>
      {:else}
        {#each jobs as job (job.job_id)}
          <article class={`queue-item state-${job.state}`}>
            <div class="queue-item-head">
              <div style="min-width: 0;">
                <strong class="queue-item-title">{job.title}</strong>
                <div class="meta-line" style="margin-top: 4px;">
                  <span class={`tag ${stateBadgeClass(job.state)}`}>{stateLabel(job.state)}</span>
                  <span class="tag tag-format">{job.format}</span>
                  {#if job.source_tier}
                    <span class="tag">{sourceTierLabel(job.source_tier)}</span>
                  {/if}
                </div>
              </div>
              <span class="mono queue-pct">{jobPct(job)}%</span>
            </div>

            <div
              class="library-progress-track"
              style="margin-top: 10px;"
              role="progressbar"
              aria-valuenow={jobPct(job)}
              aria-valuemin={0}
              aria-valuemax={100}
            >
              <div
                class={`library-progress-fill ${job.state === 'completed' ? 'is-done' : ''} ${job.state === 'paused' ? 'is-paused' : ''}`}
                style={`width: ${Math.max(job.state === 'queued' ? 2 : 4, jobPct(job))}%;`}
              ></div>
            </div>

            <div class="queue-item-meta mono">
              <span>{jobTransferSummary(job)}</span>
              {#if isActiveState(job.state)}
                <span>
                  ↓ {formatRate(job.download_rate_bps ?? 0)}
                  {#if (job.upload_rate_bps ?? 0) > 0}
                    · ↑ {formatRate(job.upload_rate_bps ?? 0)}
                  {/if}
                  {#if (job.active_peers ?? 0) > 0 || (job.active_seeds ?? 0) > 0}
                    · {t('queue.job_peers', {
                      peers: job.active_peers ?? 0,
                      seeds: job.active_seeds ?? 0,
                    })}
                  {/if}
                </span>
              {/if}
            </div>

            {#if job.error}
              <p class="queue-item-error">{job.error}</p>
            {/if}

            <div class="action-row" style="margin-top: 10px; gap: 6px; justify-content: flex-end;">
              {#if isActiveState(job.state)}
                <button
                  type="button"
                  class="btn btn-secondary btn-sm"
                  onclick={() => onpause(job.job_id)}
                >
                  {t('queue.pause')}
                </button>
                <button
                  type="button"
                  class="btn btn-danger btn-sm"
                  onclick={() => oncancel(job.job_id)}
                >
                  {t('queue.cancel')}
                </button>
              {:else if job.state === 'paused'}
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  onclick={() => onresume(job.job_id)}
                >
                  {t('queue.resume')}
                </button>
                <button
                  type="button"
                  class="btn btn-danger btn-sm"
                  onclick={() => oncancel(job.job_id)}
                >
                  {t('queue.cancel')}
                </button>
              {:else if job.state === 'completed' && job.completed_book}
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  onclick={() => {
                    if (job.completed_book) {
                      onclose();
                      onopenbook(job.completed_book);
                    }
                  }}
                >
                  {t('library.open_reader')}
                </button>
              {/if}
            </div>
          </article>
        {/each}
      {/if}
    </div>
  </div>
</div>
