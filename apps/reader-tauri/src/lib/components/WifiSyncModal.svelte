<script lang="ts">
  import QRCode from 'qrcode';
  import { startWifiSync, stopWifiSync } from '../backend';
  import type { WifiSyncStatus } from '../types';

  interface Props {
    status: WifiSyncStatus | null;
    defaultPort: number;
    defaultRequirePin: boolean;
    onstatuschange: (next: WifiSyncStatus | null) => void;
    onclose: () => void;
  }

  let { status, defaultPort, defaultRequirePin, onstatuschange, onclose }: Props = $props();

  let portInput = $state<number>(0);
  let requirePin = $state<boolean>(true);
  let initialized = false;
  let busy = $state<boolean>(false);
  let error = $state<string | null>(null);
  let copiedField = $state<string | null>(null);
  let qrSvg = $state<string>('');

  $effect(() => {
    if (!initialized) {
      portInput = defaultPort;
      requirePin = defaultRequirePin;
      initialized = true;
    }
  });

  $effect(() => {
    const url = status?.portal_url ?? '';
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
        qrSvg = svg;
      })
      .catch(() => {
        qrSvg = '';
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
    aria-label="Send to eReader and KOReader Wi-Fi Sync"
  >
    <div class="modal-header">
      <div>
        <h2>Send to eReader / KOReader</h2>
        <p class="panel-sub" style="margin-bottom: 0;">
          Serve your downloaded books over local Wi-Fi via standard OPDS 1.2 or E-Ink browser — zero cloud accounts.
        </p>
      </div>
      <button id="wifi-sync-close-btn" class="btn btn-ghost" onclick={onclose}>✕</button>
    </div>

    {#if error}
      <div class="notice notice-error"><span>{error}</span></div>
    {/if}

    {#if status && status.running}
      <div class="sync-layout">
        <div class="qr-box" aria-label="QR code for local eReader portal">
          {#if qrSvg}
            {@html qrSvg}
          {:else}
            <span class="mono">Generating QR…</span>
          {/if}
        </div>
        <div>
          <div style="display: flex; align-items: center; gap: 8px; margin-bottom: 10px;">
            <span class="tag tag-sage">Live on Local Wi-Fi</span>
            <span class="tag">{status.books_available} book{status.books_available === 1 ? '' : 's'} ready</span>
            {#if status.pin}
              <span class="tag tag-accent mono">PIN: {status.pin}</span>
            {/if}
          </div>

          <p style="margin: 0 0 4px; font-size: 0.82rem; font-weight: 600; color: var(--ink-secondary);">
            KOReader / Moon+ / PocketBook OPDS Catalog URL
          </p>
          <div class="url-box">
            <code>{status.opds_url}</code>
            <button class="btn btn-secondary" onclick={() => void copyText('opds', status.opds_url)}>
              {copiedField === 'opds' ? 'Copied' : 'Copy'}
            </button>
          </div>

          <p style="margin: 0 0 4px; font-size: 0.82rem; font-weight: 600; color: var(--ink-secondary);">
            Kindle / Kobo / Phone Browser Shelf
          </p>
          <div class="url-box">
            <code>{status.portal_url}</code>
            <button class="btn btn-secondary" onclick={() => void copyText('portal', status.portal_url)}>
              {copiedField === 'portal' ? 'Copied' : 'Copy'}
            </button>
          </div>

          <p style="margin: 8px 0 0; font-size: 0.83rem; color: var(--ink-muted);">
            In <strong>KOReader</strong>: open <em>Search → OPDS catalog → Add catalog</em> and enter the OPDS URL above while on the same Wi-Fi network.
          </p>
        </div>
      </div>

      <div class="action-row" style="justify-content: flex-end; margin-top: 12px;">
        <button id="wifi-sync-stop-btn" class="btn btn-danger" disabled={busy} onclick={handleStop}>
          Stop Wi-Fi Sync Server
        </button>
      </div>
    {:else}
      <div class="form-grid" style="margin-top: 14px;">
        <div class="field">
          <label for="wifi-port-input">Local TCP Port (0 = automatic)</label>
          <input id="wifi-port-input" type="number" min="0" max="65535" bind:value={portInput} />
        </div>
        <div class="field" style="justify-content: flex-end;">
          <label class="facet-toggle" style="cursor: pointer;">
            <input type="checkbox" bind:checked={requirePin} />
            Require 6-digit pairing PIN (recommended on shared Wi-Fi)
          </label>
        </div>
      </div>

      <div class="action-row" style="justify-content: flex-end;">
        <button id="wifi-sync-start-btn" class="btn btn-primary" disabled={busy} onclick={handleStart}>
          {busy ? 'Starting…' : 'Start Local Wi-Fi Sync'}
        </button>
      </div>
    {/if}
  </div>
</div>
