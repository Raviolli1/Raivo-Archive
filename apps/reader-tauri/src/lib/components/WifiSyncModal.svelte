<script lang="ts">
  import QRCode from 'qrcode';
  import { startWifiSync, stopWifiSync } from '../backend';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import type { WifiSyncStatus } from '../types';

  interface Props {
    status: WifiSyncStatus | null;
    defaultPort: number;
    defaultRequirePin: boolean;
    locale?: UiLocaleCode;
    onstatuschange: (next: WifiSyncStatus | null) => void;
    onclose: () => void;
  }

  let { status, defaultPort, defaultRequirePin, locale = 'en', onstatuschange, onclose }: Props = $props();

  const t = $derived(createTranslator(locale));

  let portInput = $state<number>(0);
  let requirePin = $state<boolean>(true);
  let initialized = false;
  let busy = $state<boolean>(false);
  let error = $state<string | null>(null);
  let copiedField = $state<string | null>(null);
  let qrSvg = $state<string>('');
  let qrSeq = 0;

  $effect(() => {
    if (!initialized) {
      portInput = defaultPort;
      requirePin = defaultRequirePin;
      initialized = true;
    }
  });

  $effect(() => {
    const url = status?.portal_url ?? '';
    const seq = ++qrSeq;
    if (!url) {
      qrSvg = '';
      return;
    }
    void QRCode.toString(url, {
      type: 'svg',
      margin: 1,
      color: { dark: '#1c1917', light: '#ffffff' },
    })
      .then((svg) => {
        if (seq === qrSeq) qrSvg = svg;
      })
      .catch(() => {
        if (seq === qrSeq) qrSvg = '';
      });
  });

  async function handleStart() {
    busy = true;
    error = null;
    try {
      const next = await startWifiSync(portInput > 0 ? portInput : null, requirePin);
      onstatuschange(next);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function handleStop() {
    busy = true;
    error = null;
    try {
      await stopWifiSync();
      onstatuschange(null);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function copyText(label: string, text: string) {
    try {
      await navigator.clipboard.writeText(text);
      copiedField = label;
      setTimeout(() => {
        if (copiedField === label) copiedField = null;
      }, 1800);
    } catch {
      // Clipboard may be unavailable in restricted contexts
    }
  }
</script>

<div
  class="modal-backdrop"
  role="presentation"
  onclick={(e) => {
    if (e.target === e.currentTarget) onclose();
  }}
>
  <div
    class="modal-card"
    role="dialog"
    aria-modal="true"
    tabindex="-1"
    aria-label={t('modal.wifi.title')}
  >
    <div class="modal-header">
      <div>
        <h2>{t('modal.wifi.title')}</h2>
        <p class="panel-sub" style="margin-bottom: 0;">
          {t('modal.wifi.sub')}
        </p>
      </div>
      <button id="wifi-sync-close-btn" class="btn btn-ghost" onclick={onclose}>✕</button>
    </div>

    {#if error}
      <div class="notice notice-error"><span>{error}</span></div>
    {/if}

    {#if status && status.running}
      <div class="sync-layout">
        <div class="qr-box" aria-label="QR code">
          {#if qrSvg}
            {@html qrSvg}
          {:else}
            <span class="mono">QR…</span>
          {/if}
        </div>
        <div>
          <div style="display: flex; align-items: center; gap: 8px; margin-bottom: 10px; flex-wrap: wrap;">
            <span class="tag tag-sage">{t('modal.wifi.live')}</span>
            <span class="tag">{t('modal.wifi.books_ready', { count: status.books_available })}</span>
            {#if status.pin}
              <span class="tag tag-accent mono">PIN: {status.pin}</span>
            {/if}
          </div>

          <p style="margin: 0 0 4px; font-size: 0.82rem; font-weight: 600; color: var(--ink-secondary);">
            {t('modal.wifi.opds_label')}
          </p>
          <div class="url-box">
            <code dir="ltr">{status.opds_url}</code>
            <button class="btn btn-secondary" onclick={() => void copyText('opds', status.opds_url)}>
              {copiedField === 'opds' ? t('modal.copied') : t('modal.copy')}
            </button>
          </div>

          <p style="margin: 0 0 4px; font-size: 0.82rem; font-weight: 600; color: var(--ink-secondary);">
            {t('modal.wifi.portal_label')}
          </p>
          <div class="url-box">
            <code dir="ltr">{status.portal_url}</code>
            <button class="btn btn-secondary" onclick={() => void copyText('portal', status.portal_url)}>
              {copiedField === 'portal' ? t('modal.copied') : t('modal.copy')}
            </button>
          </div>

          <p style="margin: 8px 0 0; font-size: 0.83rem; color: var(--ink-muted);">
            {t('modal.wifi.koreader_tip')}
          </p>
        </div>
      </div>

      <div class="action-row" style="justify-content: flex-end; margin-top: 12px;">
        <button id="wifi-sync-stop-btn" class="btn btn-danger" disabled={busy} onclick={handleStop}>
          {t('modal.wifi.stop')}
        </button>
      </div>
    {:else}
      <div class="form-grid" style="margin-top: 14px;">
        <div class="field">
          <label for="wifi-port-input">{t('modal.wifi.port_label')}</label>
          <input id="wifi-port-input" type="number" min="0" max="65535" bind:value={portInput} />
        </div>
        <div class="field" style="justify-content: flex-end;">
          <label class="facet-toggle" style="cursor: pointer;">
            <input type="checkbox" bind:checked={requirePin} />
            {t('modal.wifi.pin_toggle')}
          </label>
        </div>
      </div>

      <div class="action-row" style="justify-content: flex-end;">
        <button id="wifi-sync-start-btn" class="btn btn-primary" disabled={busy} onclick={handleStart}>
          {busy ? t('modal.wifi.starting') : t('modal.wifi.start')}
        </button>
      </div>
    {/if}
  </div>
</div>
