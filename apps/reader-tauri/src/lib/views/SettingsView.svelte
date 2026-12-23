<script lang="ts">
  import { untrack } from 'svelte';
  import {
    exportNostrSyncSecret,
    exportReadingStateBackup,
    importNostrSyncSecret,
    importReadingStateBackup,
    isTauriRuntime,
    openBooksFolder,
    pickBackupImportFile,
    pickBooksStorageFolder,
    pickExportSavePath,
    pullReadingStateFromNostr,
    pushReadingStateToNostr,
    setBooksStorageDir,
    updateSettings,
  } from '../backend';
  import { formatBytes } from '../format';
  import SeedboxPanel from '../components/SeedboxPanel.svelte';
  import {
    SUPPORTED_UI_LOCALES,
    createTranslator,
    getLocaleDirection,
    getLocaleMeta,
    type UiLocaleCode,
  } from '../i18n';
  import type {
    AppStatusSnapshot,
    NostrIdentityView,
    NostrRelaySubscription,
    PrivacyTransport,
    ReaderSettings,
    UpdateCheckResult,
  } from '../types';

  interface Props {
    status: AppStatusSnapshot | null;
    uiLocalePref: string;
    activeLocale: UiLocaleCode;
    systemDetectedLocale: UiLocaleCode;
    nostrRelays: NostrRelaySubscription[];
    nostrIdentity: NostrIdentityView | null;
    localBookCount: number;
    updateInfo: UpdateCheckResult | null;
    checkingUpdates: boolean;
    installingUpdate: boolean;
    updateError: string | null;
    onchangelocale: (nextPref: string) => void;
    oncheckupdates: (silent?: boolean) => void;
    oninstallupdate: () => void;
    onopenreleases: (url?: string) => void;
    onbootstrapsample: () => void;
    onrefresh: () => Promise<void> | void;
    onstatusupdate: (next: AppStatusSnapshot) => void;
    onnotice: (next: { kind: 'info' | 'error'; text: string } | null) => void;
  }

  let {
    status,
    uiLocalePref,
    activeLocale,
    systemDetectedLocale,
    nostrRelays,
    nostrIdentity,
    localBookCount,
    updateInfo,
    checkingUpdates,
    installingUpdate,
    updateError,
    onchangelocale,
    oncheckupdates,
    oninstallupdate,
    onopenreleases,
    onbootstrapsample,
    onrefresh,
    onstatusupdate,
    onnotice,
  }: Props = $props();

  const t = $derived(createTranslator(activeLocale));
  const activeLocaleDir = $derived(getLocaleDirection(activeLocale));

  const enabledNostrNip35Count = $derived(
    nostrRelays.filter((r) => r.enabled && r.nip35_enabled).length
  );

  // Portable Backup & Encrypted Nostr NIP-78 Sync state
  let syncPassphrase = $state<string>('');
  let syncDeviceLabel = $state<string>('');
  let syncBusy = $state<boolean>(false);
  let revealedNostrSecret = $state<string | null>(null);
  let importSecretDraft = $state<string>('');
  let backupFileInputEl = $state<HTMLInputElement | null>(null);

  let booksStorageDirDraft = $state<string>('');
  let migrateExistingBooks = $state<boolean>(true);
  let savingStorage = $state<boolean>(false);
  let cacheBudgetGb = $state<number>(10);
  let uploadLimitKbps = $state<number>(256);
  let backgroundSeeding = $state<boolean>(true);
  let canonicalizeOnPromote = $state<boolean>(false);
  let privacyMode = $state<'clearnet' | 'i2p_sam' | 'socks5' | 'wire_guard_interface'>('clearnet');
  let i2pSamHost = $state<string>('127.0.0.1');
  let i2pSamPort = $state<number>(7656);
  let socksHost = $state<string>('127.0.0.1');
  let socksPort = $state<number>(9050);
  let socksUsername = $state<string>('');
  let socksPassword = $state<string>('');
  let wgInterface = $state<string>('wg0');
  let offlineSqlitePath = $state<string>('');


  function syncSettingsForm(s: ReaderSettings) {
    booksStorageDirDraft = s.books_storage_dir ?? '';
    cacheBudgetGb = Math.max(1, Math.round(s.rolling_cache_budget_bytes / (1024 * 1024 * 1024)));
    uploadLimitKbps = s.upload_rate_limit_kbps;
    backgroundSeeding = s.background_seeding_enabled;
    canonicalizeOnPromote = Boolean(s.canonicalize_on_promote);
    privacyMode = s.privacy_transport.mode;
    if (s.privacy_transport.mode === 'i2p_sam') {
      i2pSamHost = s.privacy_transport.sam_host;
      i2pSamPort = s.privacy_transport.sam_port;
    } else if (s.privacy_transport.mode === 'socks5') {
      socksHost = s.privacy_transport.host;
      socksPort = s.privacy_transport.port;
      socksUsername = s.privacy_transport.username ?? '';
      socksPassword = '';
    } else if (s.privacy_transport.mode === 'wire_guard_interface') {
      wgInterface = s.privacy_transport.interface;
    }
    offlineSqlitePath = s.offline_sqlite_path ?? '';
  }


  let lastSyncedSettingsKey = '';
  $effect(() => {
    const s = status?.settings;
    if (!s) return;
    const key = JSON.stringify(s);
    if (key !== lastSyncedSettingsKey) {
      lastSyncedSettingsKey = key;
      untrack(() => syncSettingsForm(s));
    }
  });

  async function handleExportBackup() {
    syncBusy = true;
    onnotice(null);
    try {
      let outputPath: string | null = null;
      if (isTauriRuntime()) {
        outputPath = await pickExportSavePath('raivo-reading-state-backup', 'backup');
        if (outputPath === null) return;
      }
      const res = await exportReadingStateBackup(
        outputPath,
        syncPassphrase.trim() || null,
        syncDeviceLabel.trim() || null
      );
      if (!isTauriRuntime() && typeof document !== 'undefined') {
        const blob = new Blob([res.content], { type: 'application/json;charset=utf-8' });
        const url = URL.createObjectURL(blob);
        const a = document.createElement('a');
        a.href = url;
        a.download = 'raivo-reading-state-backup.json';
        document.body.appendChild(a);
        a.click();
        a.remove();
        URL.revokeObjectURL(url);
      }
      onnotice({
        kind: 'info',
        text: t('settings.sync.export_done', {
          mode: res.encrypted ? t('settings.sync.mode_encrypted') : t('settings.sync.mode_plain'),
          progress: res.progress_count,
          notes: res.annotation_count,
          size: formatBytes(res.byte_len),
        }),
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      syncBusy = false;
    }
  }

  async function handleImportBackupButton() {
    if (!isTauriRuntime()) {
      backupFileInputEl?.click();
      return;
    }
    syncBusy = true;
    onnotice(null);
    try {
      const filePath = await pickBackupImportFile();
      if (!filePath) return;
      const report = await importReadingStateBackup({
        path: filePath,
        passphrase: syncPassphrase.trim() || null,
      });
      await onrefresh();
      onnotice({
        kind: 'info',
        text: t('settings.sync.import_done', {
          progress: report.progress_merged,
          notes: report.annotations_merged,
          metadata: report.metadata_merged,
          curators: report.curators_added,
        }),
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      syncBusy = false;
    }
  }

  async function handleBackupFilePicked(ev: Event) {
    const input = ev.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    input.value = '';
    if (!file) return;
    syncBusy = true;
    onnotice(null);
    try {
      const rawJson = await file.text();
      const report = await importReadingStateBackup({
        rawJson,
        passphrase: syncPassphrase.trim() || null,
      });
      await onrefresh();
      onnotice({
        kind: 'info',
        text: t('settings.sync.import_done', {
          progress: report.progress_merged,
          notes: report.annotations_merged,
          metadata: report.metadata_merged,
          curators: report.curators_added,
        }),
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      syncBusy = false;
    }
  }

  async function handlePushNostrSync() {
    syncBusy = true;
    onnotice(null);
    try {
      const rep = await pushReadingStateToNostr(
        syncPassphrase.trim() || null,
        syncDeviceLabel.trim() || null
      );
      onnotice({
        kind: rep.accepted_relays.length > 0 ? 'info' : 'error',
        text: t('settings.sync.nostr_pushed', {
          accepted: rep.accepted_relays.length,
          rejected: rep.rejected_relays.length,
          size: formatBytes(rep.byte_len),
        }),
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      syncBusy = false;
    }
  }

  async function handlePullNostrSync() {
    syncBusy = true;
    onnotice(null);
    try {
      const rep = await pullReadingStateFromNostr(syncPassphrase.trim() || null);
      if (!rep.import_report) {
        onnotice({
          kind: 'info',
          text: t('settings.sync.nostr_none', { relays: rep.relays_queried }),
        });
      } else {
        await onrefresh();
        onnotice({
          kind: 'info',
          text: t('settings.sync.import_done', {
            progress: rep.import_report.progress_merged,
            notes: rep.import_report.annotations_merged,
            metadata: rep.import_report.metadata_merged,
            curators: rep.import_report.curators_added,
          }),
        });
      }
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      syncBusy = false;
    }
  }

  async function handleRevealSyncSecret() {
    if (revealedNostrSecret) {
      revealedNostrSecret = null;
      return;
    }
    try {
      const bundle = await exportNostrSyncSecret();
      revealedNostrSecret = bundle.secret_key_hex;
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleImportSyncSecret() {
    const clean = importSecretDraft.trim();
    if (!clean) return;
    syncBusy = true;
    onnotice(null);
    try {
      const nextId = await importNostrSyncSecret(clean);
      nostrIdentity = nextId;
      importSecretDraft = '';
      revealedNostrSecret = null;
      onnotice({
        kind: 'info',
        text: t('settings.sync.key_imported', { pubkey: nextId.short_pubkey }),
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      syncBusy = false;
    }
  }


  async function handleSaveSettings(ev: SubmitEvent) {
    ev.preventDefault();
    if (!status) return;
    onnotice(null);
    let transport: PrivacyTransport;
    if (privacyMode === 'i2p_sam') {
      transport = {
        mode: 'i2p_sam',
        sam_host: i2pSamHost.trim() || '127.0.0.1',
        sam_port: Number(i2pSamPort) || 7656,
        inbound_quantity: 3,
        outbound_quantity: 3,
        inbound_length: 3,
        outbound_length: 3,
      };
    } else if (privacyMode === 'socks5') {
      transport = {
        mode: 'socks5',
        host: socksHost.trim() || '127.0.0.1',
        port: Number(socksPort) || 9050,
        username: socksUsername.trim() || null,
        password: socksPassword.length > 0 ? socksPassword : null,
        enable_dht: false,
      };
    } else if (privacyMode === 'wire_guard_interface') {
      transport = {
        mode: 'wire_guard_interface',
        interface: wgInterface.trim() || 'wg0',
        listen_port: 0,
        enable_dht: true,
      };
    } else {
      transport = {
        mode: 'clearnet',
        listen_interfaces: '0.0.0.0:0',
        enable_dht: true,
        dht_loopback_mode: false,
      };
    }

    try {
      status = await updateSettings({
        ...status.settings,
        rolling_cache_budget_bytes: Math.max(1, Math.round(cacheBudgetGb)) * 1024 * 1024 * 1024,
        upload_rate_limit_kbps: Math.max(0, Math.round(uploadLimitKbps)),
        background_seeding_enabled: backgroundSeeding,
        canonicalize_on_promote: canonicalizeOnPromote,
        privacy_transport: transport,
        offline_sqlite_path: offlineSqlitePath.trim() || null,
        ui_locale: uiLocalePref,
      });
      await onrefresh();
      onnotice({ kind: 'info', text: 'Seeding budget, upload cap, and privacy transport updated.' });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }


  async function handlePickBooksFolder() {
    onnotice(null);
    try {
      const picked = await pickBooksStorageFolder();
      if (picked) {
        booksStorageDirDraft = picked;
      }
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleSaveBooksStorageDir(ev: SubmitEvent) {
    ev.preventDefault();
    if (savingStorage) return;
    savingStorage = true;
    onnotice(null);
    try {
      const target = booksStorageDirDraft.trim() || null;
      const res = await setBooksStorageDir(target, migrateExistingBooks);
      status = res.status;
      await onrefresh();
      const movedNote =
        res.books_moved > 0
          ? ` Moved ${res.books_moved} existing book${res.books_moved === 1 ? '' : 's'} and re-attached Hot v2 seeds.`
          : '';
      onnotice({
        kind: 'info',
        text: `Downloaded books folder set to ${res.effective_books_dir}.${movedNote}`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      savingStorage = false;
    }
  }

  async function handleResetBooksStorageDir() {
    if (savingStorage) return;
    savingStorage = true;
    onnotice(null);
    try {
      const res = await setBooksStorageDir(null, migrateExistingBooks);
      status = res.status;
      await onrefresh();
      const movedNote =
        res.books_moved > 0
          ? ` Moved ${res.books_moved} existing book${res.books_moved === 1 ? '' : 's'} back.`
          : '';
      onnotice({
        kind: 'info',
        text: `Reset downloaded books folder to default (${res.effective_books_dir}).${movedNote}`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      savingStorage = false;
    }
  }

  async function handleOpenBooksFolder() {
    onnotice(null);
    try {
      await openBooksFolder();
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

</script>

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('settings.language_title')}</h2>
          </div>
          <div class="meta-line">
            <span class="tag tag-accent">{getLocaleMeta(activeLocale).nativeName}</span>
            <span class={`tag ${activeLocaleDir === 'rtl' ? 'tag-amber' : 'tag-sage'}`}>
              {activeLocaleDir === 'rtl' ? t('settings.language_rtl_badge') : t('settings.language_ltr_badge')}
            </span>
          </div>
        </div>
        <p class="panel-sub">{t('settings.language_sub')}</p>
        <div class="form-grid" style="margin-bottom: 0;">
          <div class="field">
            <label for="settings-locale-select">{t('settings.language_label')}</label>
            <select
              id="settings-locale-select"
              value={uiLocalePref}
              onchange={(e) => void onchangelocale((e.currentTarget as HTMLSelectElement).value)}
            >
              <option value="auto">
                {t('settings.language_auto', { detected: getLocaleMeta(systemDetectedLocale).nativeName })}
              </option>
              {#each SUPPORTED_UI_LOCALES as loc (loc.code)}
                <option value={loc.code}>
                  {loc.nativeName} — {loc.englishName}{loc.dir === 'rtl' ? ' (RTL)' : ''}
                </option>
              {/each}
            </select>
          </div>
        </div>
      </section>

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('settings.storage_title')}</h2>
          </div>
          <div class="meta-line">
            {#if status?.settings.books_storage_dir}
              <span class="tag tag-accent">{t('settings.storage_custom')}</span>
            {:else}
              <span class="tag tag-sage">{t('settings.storage_default')}</span>
            {/if}
            <button
              id="open-books-folder-btn"
              type="button"
              class="btn btn-secondary"
              onclick={() => void handleOpenBooksFolder()}
            >
              {t('settings.open_folder')}
            </button>
          </div>
        </div>
        <p class="panel-sub">{t('settings.storage_sub')}</p>

        {#if status}
          <div class="url-box" title={status.effective_books_dir}>
            <code dir="ltr">{status.effective_books_dir}</code>
          </div>
        {/if}

        <form onsubmit={handleSaveBooksStorageDir}>
          <div class="field" style="margin-bottom: 12px;">
            <label for="set-books-dir">{t('settings.storage_path_label')}</label>
            <div class="path-input-row">
              <input
                id="set-books-dir"
                type="text"
                dir="ltr"
                placeholder={status?.effective_books_dir ?? '/path/to/Books'}
                bind:value={booksStorageDirDraft}
              />
              <button
                id="browse-books-dir-btn"
                type="button"
                class="btn btn-secondary"
                disabled={savingStorage}
                onclick={() => void handlePickBooksFolder()}
              >
                {t('settings.browse')}
              </button>
              <button
                id="reset-books-dir-btn"
                type="button"
                class="btn btn-ghost"
                disabled={savingStorage || (!status?.settings.books_storage_dir && !booksStorageDirDraft.trim())}
                onclick={() => void handleResetBooksStorageDir()}
              >
                {t('settings.reset_default')}
              </button>
            </div>
          </div>

          <label class="facet-toggle" style="cursor: pointer; margin-bottom: 14px; display: inline-flex;">
            <input id="set-migrate-books" type="checkbox" bind:checked={migrateExistingBooks} />
            {t('settings.migrate_books', { count: localBookCount })}
          </label>

          <div class="action-row">
            <button
              id="save-books-dir-btn"
              type="submit"
              class="btn btn-primary"
              disabled={savingStorage}
            >
              {savingStorage ? t('settings.applying_storage') : t('settings.apply_storage')}
            </button>
          </div>
        </form>
      </section>

      <section class="panel">
        <h2>{t('settings.seeding_title')}</h2>
        <p class="panel-sub">{t('settings.seeding_sub')}</p>

        <form onsubmit={handleSaveSettings}>
          <div class="form-grid">
            <div class="field">
              <label for="set-budget">{t('settings.cache_budget', { gb: cacheBudgetGb })}</label>
              <input id="set-budget" type="range" min="1" max="200" bind:value={cacheBudgetGb} />
            </div>
            <div class="field">
              <label for="set-upload">
                {t('settings.upload_limit', {
                  limit: uploadLimitKbps === 0 ? t('library.unlimited') : `${uploadLimitKbps} KiB/s`,
                })}
              </label>
              <input id="set-upload" type="number" min="0" max="50000" step="32" bind:value={uploadLimitKbps} />
            </div>
            <div class="field" style="justify-content: center;">
              <label class="facet-toggle" style="cursor: pointer;">
                <input id="set-seed-toggle" type="checkbox" bind:checked={backgroundSeeding} />
                {t('settings.auto_seed_toggle')}
              </label>
              <label class="facet-toggle" style="cursor: pointer; margin-top: 8px;">
                <input
                  id="set-canon-promote-toggle"
                  type="checkbox"
                  bind:checked={canonicalizeOnPromote}
                />
                {t('settings.canonicalize_on_promote_toggle')}
              </label>
            </div>
          </div>

          <div class="form-grid">
            <div class="field">
              <label for="set-transport">{t('settings.transport_label')}</label>
              <select id="set-transport" bind:value={privacyMode}>
                <option value="clearnet">{t('settings.transport_clearnet')}</option>
                <option value="i2p_sam">{t('settings.transport_i2p')}</option>
                <option value="socks5">{t('settings.transport_socks5')}</option>
                <option value="wire_guard_interface">{t('settings.transport_wg')}</option>
              </select>
            </div>

            {#if privacyMode === 'i2p_sam'}
              <div class="field">
                <label for="set-i2p-host">I2P SAM Host</label>
                <input id="set-i2p-host" dir="ltr" bind:value={i2pSamHost} />
              </div>
              <div class="field">
                <label for="set-i2p-port">I2P SAM Port</label>
                <input id="set-i2p-port" type="number" bind:value={i2pSamPort} />
              </div>
            {:else if privacyMode === 'socks5'}
              <div class="field">
                <label for="set-socks-host">SOCKS5 Host</label>
                <input id="set-socks-host" dir="ltr" bind:value={socksHost} />
              </div>
              <div class="field">
                <label for="set-socks-port">SOCKS5 Port</label>
                <input id="set-socks-port" type="number" bind:value={socksPort} />
              </div>
              <div class="field">
                <label for="set-socks-user">SOCKS5 Username (optional)</label>
                <input
                  id="set-socks-user"
                  dir="ltr"
                  autocomplete="off"
                  bind:value={socksUsername}
                />
              </div>
              <div class="field">
                <label for="set-socks-pass">SOCKS5 Password (optional)</label>
                <input
                  id="set-socks-pass"
                  type="password"
                  dir="ltr"
                  autocomplete="new-password"
                  placeholder="Leave blank to keep saved password"
                  bind:value={socksPassword}
                />
              </div>
            {:else if privacyMode === 'wire_guard_interface'}
              <div class="field">
                <label for="set-wg-iface">WireGuard Interface</label>
                <input id="set-wg-iface" dir="ltr" bind:value={wgInterface} />
              </div>
            {/if}

            <div class="field">
              <label for="set-sqlite">{t('settings.offline_sqlite_label')}</label>
              <input
                id="set-sqlite"
                dir="ltr"
                placeholder="/data/core_catalog.sqlite"
                bind:value={offlineSqlitePath}
              />
            </div>
          </div>

          <button id="save-settings-btn" type="submit" class="btn btn-primary">
            {t('settings.apply_policy')}
          </button>
        </form>
      </section>

      <SeedboxPanel {activeLocale} {onnotice} />

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('settings.sync.title')}</h2>
          </div>
          <div class="meta-line">
            {#if nostrIdentity}
              <span class="tag tag-accent mono">{nostrIdentity.short_pubkey}</span>
            {/if}
            <span class="tag tag-sage">
              {t('settings.sync.relay_count', { count: nostrRelays.filter((r) => r.enabled).length })}
            </span>
          </div>
        </div>
        <p class="panel-sub">{t('settings.sync.sub')}</p>

        <div class="form-grid" style="margin-bottom: 14px;">
          <div class="field">
            <label for="sync-passphrase">{t('settings.sync.passphrase_label')}</label>
            <input
              id="sync-passphrase"
              type="password"
              autocomplete="off"
              placeholder={t('settings.sync.passphrase_placeholder')}
              bind:value={syncPassphrase}
            />
          </div>
          <div class="field">
            <label for="sync-device-label">{t('settings.sync.device_label')}</label>
            <input
              id="sync-device-label"
              type="text"
              placeholder={t('settings.sync.device_placeholder')}
              bind:value={syncDeviceLabel}
            />
          </div>
        </div>

        <div class="sync-grid">
          <div class="sync-subcard">
            <h3>{t('settings.sync.backup_title')}</h3>
            <p class="panel-sub" style="margin-bottom: 10px;">{t('settings.sync.backup_sub')}</p>
            <div class="action-row" style="flex-wrap: wrap;">
              <button
                id="export-backup-btn"
                type="button"
                class="btn btn-primary btn-sm"
                disabled={syncBusy}
                onclick={() => void handleExportBackup()}
              >
                {t('settings.sync.export_btn')}
              </button>
              <button
                id="import-backup-btn"
                type="button"
                class="btn btn-secondary btn-sm"
                disabled={syncBusy}
                onclick={() => void handleImportBackupButton()}
              >
                {t('settings.sync.import_btn')}
              </button>
              <input
                bind:this={backupFileInputEl}
                type="file"
                accept=".json,application/json"
                style="display: none;"
                onchange={(e) => void handleBackupFilePicked(e)}
              />
            </div>
          </div>

          <div class="sync-subcard">
            <h3>{t('settings.sync.nostr_title')}</h3>
            <p class="panel-sub" style="margin-bottom: 10px;">{t('settings.sync.nostr_sub')}</p>
            <div class="action-row" style="flex-wrap: wrap;">
              <button
                id="nostr-sync-push-btn"
                type="button"
                class="btn btn-primary btn-sm"
                disabled={syncBusy}
                onclick={() => void handlePushNostrSync()}
              >
                {t('settings.sync.push_btn')}
              </button>
              <button
                id="nostr-sync-pull-btn"
                type="button"
                class="btn btn-secondary btn-sm"
                disabled={syncBusy}
                onclick={() => void handlePullNostrSync()}
              >
                {t('settings.sync.pull_btn')}
              </button>
            </div>
          </div>
        </div>

        <details
          class="link-device-details"
          ontoggle={(e) => {
            if (!(e.currentTarget as HTMLDetailsElement).open) {
              revealedNostrSecret = null;
            }
          }}
        >
          <summary>{t('settings.sync.link_title')}</summary>
          <p class="panel-sub" style="margin: 8px 0 10px;">{t('settings.sync.link_warning')}</p>
          <div class="action-row" style="flex-wrap: wrap; margin-bottom: 10px;">
            <button
              id="reveal-nostr-secret-btn"
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => void handleRevealSyncSecret()}
            >
              {revealedNostrSecret ? t('settings.sync.hide_key') : t('settings.sync.reveal_key')}
            </button>
            {#if revealedNostrSecret}
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onclick={() => {
                  if (revealedNostrSecret) {
                    void navigator.clipboard?.writeText(revealedNostrSecret).catch(() => {});
                    onnotice({ kind: 'info', text: t('settings.sync.key_copied') });
                  }
                }}
              >
                {t('settings.sync.copy_key')}
              </button>
            {/if}
          </div>
          {#if revealedNostrSecret}
            <div class="url-box" style="margin-bottom: 12px;">
              <code dir="ltr" style="word-break: break-all;">{revealedNostrSecret}</code>
            </div>
          {/if}
          <div class="path-input-row">
            <input
              id="import-nostr-secret-input"
              type="password"
              dir="ltr"
              autocomplete="off"
              placeholder={t('settings.sync.import_key_placeholder')}
              bind:value={importSecretDraft}
            />
            <button
              id="import-nostr-secret-btn"
              type="button"
              class="btn btn-secondary btn-sm"
              disabled={syncBusy || !importSecretDraft.trim()}
              onclick={() => void handleImportSyncSecret()}
            >
              {t('settings.sync.import_key_btn')}
            </button>
          </div>
        </details>
      </section>

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('version.panel_title')}</h2>
          </div>
          <div class="meta-line">
            <span class="mono">v{status?.app_version ?? '0.16.1'}</span>
            {#if updateInfo?.update_available}
              <span class="tag tag-accent">{t('version.update_available', { tag: updateInfo.latest_tag })}</span>
            {:else if updateInfo}
              <span class="tag tag-sage">{t('version.up_to_date')}</span>
            {/if}
          </div>
        </div>
        <p class="panel-sub">
          {t('version.panel_sub')}
          {#if status?.settings.privacy_transport.mode === 'i2p_sam'}
            {' '}{t('version.i2p_paused')}
          {/if}
        </p>

        {#if updateError}
          <p style="margin: 0 0 12px; font-size: 0.85rem; color: var(--danger);">{updateError}</p>
        {/if}

        <div class="action-row" style="flex-wrap: wrap;">
          <button
            id="settings-check-updates-btn"
            type="button"
            class="btn btn-secondary"
            disabled={checkingUpdates || installingUpdate}
            onclick={() => void oncheckupdates(false)}
          >
            {checkingUpdates ? t('version.checking_github') : t('version.check_btn')}
          </button>
          {#if updateInfo?.update_available}
            <button
              id="settings-install-update-btn"
              type="button"
              class="btn btn-primary"
              disabled={installingUpdate}
              onclick={() => void oninstallupdate()}
            >
              {#if installingUpdate}
                {t('version.downloading')}
              {:else if updateInfo.direct_install_supported}
                {t('version.install_direct', { tag: updateInfo.latest_tag })}
              {:else}
                {t('version.open_release', { tag: updateInfo.latest_tag })}
              {/if}
            </button>
          {/if}
          <button
            type="button"
            class="btn btn-ghost"
            onclick={() => void onopenreleases()}
          >
            {t('version.view_releases_btn')}
          </button>
        </div>
      </section>
