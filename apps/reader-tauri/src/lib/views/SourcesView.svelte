<script lang="ts">
  import {
    addCuratorSubscription,
    addNostrRelay,
    addOpdsCatalog,
    discoverNostrDirectory,
    exportCuratorInvite,
    exportCuratorPack,
    exportSeedboxPackZip,
    exportSwarmTrackerPinCatalog,
    importSwarmTrackerCatalog,
    isTauriRuntime,
    pickExportSavePath,
    pickFolderPath,
    previewSwarmTracker,
    publishCuratorToNostr,
    removeCuratorSubscription,
    removeNostrRelay,
    removeOpdsCatalog,
    subscribeRecommendedCurator,
    toggleOpdsCatalog,
    updateNostrRelay,
  } from '../backend';
  import { formatBytes, governanceLabel, shortHash } from '../format';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import type {
    CuratorImportPreview,
    CuratorSubscription,
    DiscoveredCurator,
    NostrDirectoryCurator,
    NostrDirectoryRefreshReport,
    NostrIdentityView,
    NostrRelayPreset,
    NostrRelaySubscription,
    OpdsCatalogPreset,
    OpdsCatalogView,
    PublishedShardProfile,
    StarterCatalogInfo,
    SwarmTrackerPreview,
  } from '../types';

  interface Props {
    curators: CuratorSubscription[];
    publishedShards: PublishedShardProfile[];
    recommendedCurators: DiscoveredCurator[];
    opdsCatalogs: OpdsCatalogView[];
    opdsPresets: OpdsCatalogPreset[];
    nostrRelays: NostrRelaySubscription[];
    nostrPresets: NostrRelayPreset[];
    nostrIdentity: NostrIdentityView | null;
    starterInfo: StarterCatalogInfo | null;
    enablingStarter: boolean;
    syncingCurators: boolean;
    activeLocale: UiLocaleCode;
    onrefresh: (refreshSearch?: boolean) => Promise<void> | void;
    onsynccurators: () => void;
    onenablestarter: () => void;
    onopeninvitepreview: (raw: string) => void;
    onshowpreview: (preview: CuratorImportPreview) => void;
    onopenpublish: (includeLibrary?: boolean) => void;
    onnotice: (next: { kind: 'info' | 'error'; text: string } | null) => void;
  }

  let {
    curators,
    publishedShards,
    recommendedCurators,
    opdsCatalogs,
    opdsPresets,
    nostrRelays,
    nostrPresets,
    nostrIdentity,
    starterInfo,
    enablingStarter,
    syncingCurators,
    activeLocale,
    onrefresh,
    onsynccurators,
    onenablestarter,
    onopeninvitepreview,
    onshowpreview,
    onopenpublish,
    onnotice,
  }: Props = $props();

  const t = $derived(createTranslator(activeLocale));

  let nostrDirectory = $state<NostrDirectoryRefreshReport | null>(null);
  let addingOpds = $state<boolean>(false);
  let addingNostr = $state<boolean>(false);
  let refreshingNostrDir = $state<boolean>(false);
  let publishingCuratorAlias = $state<string | null>(null);
  let inviteOrPackInput = $state<string>('');
  let previewLoading = $state<boolean>(false);
  let copiedInviteAlias = $state<string | null>(null);
  // Custom OPDS library form
  let newOpdsAlias = $state<string>('');
  let newOpdsUrl = $state<string>('');
  let newOpdsUsername = $state<string>('');
  let newOpdsPassword = $state<string>('');

  // Custom Nostr relay form
  let newNostrUrl = $state<string>('');
  let newNostrAlias = $state<string>('');
  let newNostrNip35 = $state<boolean>(true);
  let newNostrDirectory = $state<boolean>(true);
  let newNostrBooksOnly = $state<boolean>(true);

  // Swarm Tracker / Magnet Feed importer state
  let swarmInput = $state<string>('');
  let swarmAlias = $state<string>('');
  let swarmMinSeeders = $state<string>('');
  let swarmMaxSeeders = $state<string>('');
  let swarmMatchQuery = $state<string>('');
  let swarmLimit = $state<string>('2500');
  let swarmRarestFirst = $state<boolean>(true);
  let swarmBusy = $state<boolean>(false);
  let swarmPreview = $state<SwarmTrackerPreview | null>(null);


  // Manual Curator form (Advanced)
  let newCuratorAlias = $state<string>('');
  let newCuratorKey = $state<string>('');
  let newCuratorPriority = $state<number>(70);
  let newCuratorShardDir = $state<string>('');
  let newCuratorRelay = $state<string>('');


  const enabledNostrDirectoryCount = $derived(
    nostrRelays.filter((r) => r.enabled && r.directory_enabled).length
  );

  async function handleAddOpdsPreset(preset: OpdsCatalogPreset) {
    if (preset.requires_auth) {
      newOpdsAlias = preset.alias;
      newOpdsUrl = preset.url;
      onnotice({
        kind: 'info',
        text: `Pre-filled "${preset.alias}" below — enter your Username/Email (and Password if needed) and click Connect OPDS Library.`,
      });
      return;
    }
    addingOpds = true;
    onnotice(null);
    try {
      opdsCatalogs = await addOpdsCatalog({
        id: preset.id,
        alias: preset.alias,
        url: preset.url,
        search_template: preset.search_template,
        feed_format: preset.feed_format,
      });
      await onrefresh(true);
      onnotice({
        kind: 'info',
        text: `Connected "${preset.alias}" (${preset.feed_format.toUpperCase()}). Search Discover to merge results across all sources.`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      addingOpds = false;
    }
  }

  async function handleAddCustomOpds(ev: SubmitEvent) {
    ev.preventDefault();
    if (!newOpdsUrl.trim() || addingOpds) return;
    addingOpds = true;
    onnotice(null);
    try {
      opdsCatalogs = await addOpdsCatalog({
        alias: newOpdsAlias.trim() || null,
        url: newOpdsUrl.trim(),
        username: newOpdsUsername.trim() || null,
        password: newOpdsPassword || null,
      });
      const addedName = newOpdsAlias.trim() || newOpdsUrl.trim();
      newOpdsAlias = '';
      newOpdsUrl = '';
      newOpdsUsername = '';
      newOpdsPassword = '';
      await onrefresh(true);
      onnotice({ kind: 'info', text: `Connected OPDS library "${addedName}".` });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      addingOpds = false;
    }
  }

  async function handleToggleOpds(cat: OpdsCatalogView) {
    try {
      opdsCatalogs = await toggleOpdsCatalog(cat.id, !cat.enabled);
      await onrefresh(true);
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleRemoveOpds(cat: OpdsCatalogView) {
    try {
      opdsCatalogs = await removeOpdsCatalog(cat.id);
      await onrefresh(true);
      onnotice({ kind: 'info', text: `Removed OPDS library "${cat.alias}".` });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleAddNostrPreset(preset: NostrRelayPreset) {
    addingNostr = true;
    onnotice(null);
    try {
      nostrRelays = await addNostrRelay({
        id: preset.id,
        alias: preset.alias,
        url: preset.url,
        nip35_enabled: true,
        directory_enabled: true,
        books_only: true,
        supports_nip50_hint: preset.supports_nip50,
      });
      await onrefresh(true);
      onnotice({
        kind: 'info',
        text: `Connected Nostr relay "${preset.alias}"${preset.supports_nip50 ? ' (NIP-50 Search + NIP-35 + Directory)' : ' (NIP-35 + Directory)'}.`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      addingNostr = false;
    }
  }

  async function handleAddCustomNostr(ev: SubmitEvent) {
    ev.preventDefault();
    if (!newNostrUrl.trim() || addingNostr) return;
    addingNostr = true;
    onnotice(null);
    try {
      nostrRelays = await addNostrRelay({
        alias: newNostrAlias.trim() || null,
        url: newNostrUrl.trim(),
        nip35_enabled: newNostrNip35,
        directory_enabled: newNostrDirectory,
        books_only: newNostrBooksOnly,
      });
      const addedLabel = newNostrAlias.trim() || newNostrUrl.trim();
      newNostrUrl = '';
      newNostrAlias = '';
      await onrefresh(true);
      onnotice({ kind: 'info', text: `Connected Nostr relay "${addedLabel}".` });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      addingNostr = false;
    }
  }

  async function handleUpdateNostrRelay(
    relay: NostrRelaySubscription,
    patch: {
      enabled?: boolean;
      nip35_enabled?: boolean;
      directory_enabled?: boolean;
      books_only?: boolean;
    }
  ) {
    try {
      nostrRelays = await updateNostrRelay({ id: relay.id, ...patch });
      await onrefresh(true);
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleRemoveNostrRelay(relay: NostrRelaySubscription) {
    try {
      nostrRelays = await removeNostrRelay(relay.id);
      await onrefresh(true);
      onnotice({ kind: 'info', text: `Removed Nostr relay "${relay.alias}".` });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleRefreshNostrDirectory() {
    refreshingNostrDir = true;
    onnotice(null);
    try {
      const report = await discoverNostrDirectory();
      nostrDirectory = report;
      const failNote =
        report.relays_failed.length > 0 ? ` (${report.relays_failed.length} relay timeout/error)` : '';
      onnotice({
        kind: 'info',
        text: `Queried ${report.relays_queried} Nostr relay${report.relays_queried === 1 ? '' : 's'}: found ${report.curators.length} verified community curator${report.curators.length === 1 ? '' : 's'}${failNote}.`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      refreshingNostrDir = false;
    }
  }

  function handlePreviewNostrDirectoryCurator(entry: NostrDirectoryCurator) {
    onshowpreview({
      kind: 'single_invite',
      canonical_id: entry.canonical_id,
      invite: entry.invite,
    });
  }

  async function handlePublishCuratorToNostr(alias: string) {
    publishingCuratorAlias = alias;
    onnotice(null);
    try {
      const rep = await publishCuratorToNostr(alias, null);
      onnotice({
        kind: 'info',
        text: `Published "${alias}" to Nostr Community Directory on ${rep.accepted_relays.join(', ')} (event ${shortHash(rep.event_id)}).`,
      });
      if (nostrDirectory) {
        nostrDirectory = await discoverNostrDirectory();
      }
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      publishingCuratorAlias = null;
    }
  }


  async function handleAddCurator(ev: SubmitEvent) {
    ev.preventDefault();
    if (!newCuratorAlias.trim() || !newCuratorKey.trim()) return;
    onnotice(null);
    try {
      curators = await addCuratorSubscription({
        alias: newCuratorAlias.trim(),
        key_or_policy: newCuratorKey.trim(),
        trust_priority: Number(newCuratorPriority) || 50,
        local_shard_dir: newCuratorShardDir.trim() || null,
        nostr_relays: newCuratorRelay.trim() ? [newCuratorRelay.trim()] : [],
        mirror_urls: [],
      });
      newCuratorAlias = '';
      newCuratorKey = '';
      newCuratorShardDir = '';
      newCuratorRelay = '';
      await onrefresh(true);
      onnotice({ kind: 'info', text: 'Curator subscription verified and saved.' });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handlePickCuratorShardDir() {
    try {
      const picked = await pickFolderPath('Choose Local Search Shard Directory');
      if (picked) newCuratorShardDir = picked;
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleRemoveCurator(alias: string) {
    try {
      curators = await removeCuratorSubscription(alias);
      await onrefresh(true);
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }


  async function handlePackFileSelected(ev: Event) {
    const input = ev.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    try {
      const text = await file.text();
      await onopeninvitepreview(text);
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      input.value = '';
    }
  }


  async function handleCopyInviteLink(alias: string) {
    onnotice(null);
    try {
      const uri = await exportCuratorInvite(alias);
      await navigator.clipboard.writeText(uri);
      copiedInviteAlias = alias;
      onnotice({ kind: 'info', text: `Copied clickable raivo:// invite link for "${alias}".` });
      setTimeout(() => {
        if (copiedInviteAlias === alias) copiedInviteAlias = null;
      }, 2200);
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleExportPack() {
    onnotice(null);
    try {
      const pack = await exportCuratorPack('My Raivo Archive Pack', 'Exported curator subscriptions');
      const json = JSON.stringify(pack, null, 2);
      const blob = new Blob([json], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = 'raivo-curator-pack.json';
      a.click();
      URL.revokeObjectURL(url);
      onnotice({
        kind: 'info',
        text: `Exported ${pack.curators.length} curator${pack.curators.length === 1 ? '' : 's'} to raivo-curator-pack.json.`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handleSubscribeRecommended(rec: DiscoveredCurator) {
    onnotice(null);
    try {
      curators = await subscribeRecommendedCurator(rec.canonical_id);
      await onrefresh(true);
      onnotice({
        kind: 'info',
        text: `Subscribed to "${rec.alias}" (vouched by ${rec.recommended_by.join(', ')}).`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }


  function buildSwarmTrackerReq() {
    const parseOptInt = (raw: string): number | null => {
      const t = raw.trim();
      if (!t) return null;
      const n = Number(t);
      return Number.isFinite(n) && n >= 0 ? Math.floor(n) : null;
    };
    return {
      input: swarmInput.trim(),
      alias: swarmAlias.trim() || null,
      min_seeders: parseOptInt(swarmMinSeeders),
      max_seeders: parseOptInt(swarmMaxSeeders),
      match_query: swarmMatchQuery.trim() || null,
      limit: parseOptInt(swarmLimit),
      sort_rarest_first: swarmRarestFirst,
    };
  }

  async function handleSwarmFileSelected(ev: Event) {
    const inputEl = ev.currentTarget as HTMLInputElement;
    const file = inputEl.files?.[0];
    inputEl.value = '';
    if (!file) return;
    try {
      const text = await file.text();
      swarmInput = text;
      if (!swarmAlias.trim()) {
        swarmAlias = file.name.replace(/\.(json|jsonl|ndjson|csv|tsv|txt)$/i, '');
      }
      await handlePreviewSwarmTracker();
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    }
  }

  async function handlePreviewSwarmTracker() {
    if (swarmBusy || !swarmInput.trim()) return;
    swarmBusy = true;
    onnotice(null);
    try {
      swarmPreview = await previewSwarmTracker(buildSwarmTrackerReq());
      onnotice({
        kind: 'info',
        text: `Parsed ${swarmPreview.total_parsed} swarm${swarmPreview.total_parsed === 1 ? '' : 's'} — ${swarmPreview.matched_count} matched (${swarmPreview.endangered_count} endangered ≤3 seeders).`,
      });
    } catch (err) {
      swarmPreview = null;
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      swarmBusy = false;
    }
  }

  async function handleImportSwarmTracker() {
    if (swarmBusy || !swarmInput.trim()) return;
    swarmBusy = true;
    onnotice(null);
    try {
      const report = await importSwarmTrackerCatalog(buildSwarmTrackerReq());
      curators = report.subscriptions;
      await onrefresh(true);
      onnotice({
        kind: 'info',
        text: `Imported ${report.entries_imported} torrent${report.entries_imported === 1 ? '' : 's'} as "${report.alias}". Searchable now in Discover!`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      swarmBusy = false;
    }
  }

  async function handleExportSwarmPinCatalog() {
    if (swarmBusy || !swarmInput.trim()) return;
    swarmBusy = true;
    onnotice(null);
    try {
      const catalog = await exportSwarmTrackerPinCatalog(buildSwarmTrackerReq());
      const blob = new Blob([JSON.stringify(catalog, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      const slug = (swarmAlias.trim() || 'swarm-tracker')
        .toLowerCase()
        .replace(/[^a-z0-9]+/g, '-')
        .replace(/^-+|-+$/g, '');
      a.href = url;
      a.download = `${slug || 'swarm-tracker'}-library-pin-catalog.json`;
      document.body.appendChild(a);
      a.click();
      a.remove();
      URL.revokeObjectURL(url);
      onnotice({
        kind: 'info',
        text: `Exported ${catalog.candidates.length} candidate${catalog.candidates.length === 1 ? '' : 's'} for library-pin --catalog.`,
      });
    } catch (err) {
      onnotice({ kind: 'error', text: err instanceof Error ? err.message : String(err) });
    } finally {
      swarmBusy = false;
    }
  }

  async function handleExportSwarmSeedboxZip() {
    if (swarmBusy || !swarmInput.trim()) return;
    swarmBusy = true;
    onnotice(null);
    try {
      const req = buildSwarmTrackerReq();
      const slug = (swarmAlias.trim() || 'raivo-seedbox-pack')
        .toLowerCase()
        .replace(/[^a-z0-9]+/g, '-')
        .replace(/^-+|-+$/g, '');
      let outputPath: string | null = null;
      if (isTauriRuntime()) {
        outputPath = await pickExportSavePath(`${slug || 'raivo-seedbox-pack'}-torrents`, 'zip');
        if (outputPath === null) return;
      }
      const res = await exportSeedboxPackZip(
        {
          include_curators: false,
          include_local_library: false,
          swarm_tracker_input: req.input,
          disk_budget_bytes: null,
          max_seeders: req.max_seeders,
          max_shard_size_bytes: null,
          match_query: req.match_query,
          max_torrents: req.limit ?? 250,
          check_existing_on_seedbox: false,
        },
        outputPath
      );
      onnotice({
        kind: 'info',
        text: t('sources.swarm_export_zip_done', {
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
      swarmBusy = false;
    }
  }

</script>

      <section class="panel">
        <h2>{t('sources.invite_title')}</h2>
        <p class="panel-sub">{t('sources.invite_sub')}</p>
        <form
          class="form-grid"
          onsubmit={(e) => {
            e.preventDefault();
            void onopeninvitepreview(inviteOrPackInput);
          }}
        >
          <div class="field" style="grid-column: 1 / -1;">
            <label for="invite-or-pack-input">{t('sources.invite_input_label')}</label>
            <input
              id="invite-or-pack-input"
              type="text"
              dir="ltr"
              placeholder="raivo://subscribe?alias=...&pk=... or https://example.org/starter-pack.json"
              bind:value={inviteOrPackInput}
            />
          </div>
          <div class="action-row" style="grid-column: 1 / -1; justify-content: space-between;">
            <div class="action-row">
              <button
                id="preview-invite-btn"
                type="submit"
                class="btn btn-primary"
                disabled={previewLoading || !inviteOrPackInput.trim()}
              >
                {previewLoading ? t('sources.checking') : t('sources.preview_subscribe')}
              </button>
              <label class="btn btn-secondary" style="cursor: pointer; display: inline-flex; align-items: center;">
                {t('sources.import_pack_btn')}
                <input
                  type="file"
                  accept=".json,application/json"
                  style="display: none;"
                  onchange={handlePackFileSelected}
                />
              </label>
            </div>
            {#if curators.length > 0}
              <div class="action-row">
                <button
                  id="sync-curators-btn"
                  type="button"
                  class="btn btn-secondary"
                  disabled={syncingCurators}
                  onclick={() => void onsynccurators()}
                >
                  {syncingCurators ? t('sources.syncing') : t('sources.sync_curators')}
                </button>
                <button type="button" class="btn btn-secondary" onclick={() => void handleExportPack()}>
                  {t('sources.export_pack_btn')}
                </button>
              </div>
            {/if}
          </div>
        </form>
      </section>

      <section class="panel">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin-bottom: 2px;">{t('publish.card_title')}</h2>
            <p class="panel-sub" style="margin-bottom: 0;">{t('publish.card_sub')}</p>
          </div>
          <button
            id="open-publish-studio-btn"
            type="button"
            class="btn btn-primary"
            onclick={() => onopenpublish(false)}
          >
            {t('publish.open_studio_btn')}
          </button>
        </div>
        {#if publishedShards.length > 0}
          <div class="book-list" style="margin-top: 12px;">
            {#each publishedShards as prof (prof.slug)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 0.98rem;">{prof.name}</h3>
                  <div class="meta-line" style="margin-top: 4px;">
                    <span class="tag tag-sage">#{prof.last_sequence}</span>
                    <span class="tag">{t('publish.profile_works', { count: prof.last_doc_count })}</span>
                    <span class="mono" dir="ltr">{shortHash(prof.pkarr_uri)}</span>
                  </div>
                </div>
                <div class="book-actions">
                  <button
                    type="button"
                    class="btn btn-secondary btn-sm"
                    onclick={() => onopenpublish(false)}
                  >
                    {t('publish.update_btn')}
                  </button>
                </div>
              </article>
            {/each}
          </div>
        {/if}
      </section>

      {#if starterInfo && !starterInfo.already_subscribed}
        <section class="panel">
          <h2>{t('sources.starter_title')}</h2>
          <p class="panel-sub">
            {starterInfo.invite.description}
          </p>
          <div class="meta-line" style="margin-bottom: 12px;">
            <span class="tag tag-sage">{governanceLabel(starterInfo.invite.governance)}</span>
            <span class="mono" dir="ltr">{starterInfo.invite.mirror_urls[0]}</span>
          </div>
          <div class="action-row">
            <button
              class="btn btn-primary"
              disabled={enablingStarter}
              onclick={() => void onenablestarter()}
            >
              {enablingStarter ? t('discover.connecting_starter') : t('sources.subscribe_starter_btn')}
            </button>
          </div>
        </section>
      {/if}

      {#if recommendedCurators.length > 0}
        <section class="panel">
          <h2>{t('sources.recommended_title')}</h2>
          <p class="panel-sub">{t('sources.recommended_sub')}</p>
          <div class="book-list">
            {#each recommendedCurators as rec (rec.canonical_id)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 1rem;">{rec.alias}</h3>
                  {#if rec.description}
                    <p class="book-author" style="margin-top: 2px;">{rec.description}</p>
                  {/if}
                  <div class="meta-line" style="margin-top: 6px;">
                    <span class="tag tag-sage">{t('sources.vouched_by', { names: rec.recommended_by.join(', ') })}</span>
                    <span class="tag">{governanceLabel(rec.governance)}</span>
                    <span class="tag">{t('sources.priority', { priority: rec.suggested_priority })}</span>
                  </div>
                </div>
                <div class="book-actions">
                  {#if rec.already_subscribed}
                    <span class="tag tag-sage">{t('sources.subscribed')}</span>
                  {:else}
                    <button
                      class="btn btn-primary"
                      onclick={() => void handleSubscribeRecommended(rec)}
                    >
                      {t('sources.one_click_subscribe')}
                    </button>
                  {/if}
                </div>
              </article>
            {/each}
          </div>
        </section>
      {/if}

      <div class="book-list">
        {#each curators as cur (cur.alias)}
          <article class="book-row">
            <div class="book-info">
              <h2 class="book-title">{cur.alias}</h2>
              <div class="meta-line" style="margin-top: 6px;">
                <span class="tag tag-sage">{governanceLabel(cur.governance)}</span>
                <span class="tag">{t('sources.priority', { priority: cur.trust_priority })}</span>
                <span class="mono">seq:{cur.last_seen_sequence}</span>
                {#if cur.local_shard_dir}
                  <span class="mono" dir="ltr">{cur.local_shard_dir}</span>
                {/if}
              </div>
            </div>
            <div class="book-actions">
              <div class="action-row" style="flex-wrap: wrap;">
                <button
                  class="btn btn-secondary"
                  onclick={() => void handleCopyInviteLink(cur.alias)}
                >
                  {copiedInviteAlias === cur.alias ? t('sources.copied_link') : t('sources.copy_invite')}
                </button>
                {#if enabledNostrDirectoryCount > 0}
                  <button
                    type="button"
                    class="btn btn-secondary"
                    disabled={publishingCuratorAlias === cur.alias}
                    onclick={() => void handlePublishCuratorToNostr(cur.alias)}
                  >
                    {publishingCuratorAlias === cur.alias ? t('sources.publishing') : t('sources.publish_nostr')}
                  </button>
                {/if}
                <button class="btn btn-danger" onclick={() => void handleRemoveCurator(cur.alias)}>
                  {t('sources.unsubscribe')}
                </button>
              </div>
            </div>
          </article>
        {/each}
      </div>

      <section class="panel" style="margin-top: 16px;">
        <h2>{t('sources.opds_title')}</h2>
        <p class="panel-sub">{t('sources.opds_sub')}</p>

        {#if opdsPresets.length > 0}
          <div class="preset-grid">
            {#each opdsPresets as preset (preset.id)}
              <div class="preset-card">
                <div>
                  <div class="meta-line" style="margin-bottom: 6px;">
                    <span class="tag">{preset.feed_format.toUpperCase()}</span>
                    {#if preset.requires_auth}
                      <span class="tag tag-amber">Basic Auth</span>
                    {:else}
                      <span class="tag tag-sage">Open Access</span>
                    {/if}
                  </div>
                  <h3>{preset.alias}</h3>
                  <p>{preset.description}</p>
                </div>
                <div class="action-row">
                  {#if preset.already_added}
                    <span class="tag tag-sage">{t('sources.opds_connected')}</span>
                  {:else}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={addingOpds}
                      onclick={() => void handleAddOpdsPreset(preset)}
                    >
                      {preset.requires_auth ? t('sources.opds_configure_auth') : t('sources.opds_connect')}
                    </button>
                  {/if}
                </div>
              </div>
            {/each}
          </div>
        {/if}

        {#if opdsCatalogs.length > 0}
          <div class="book-list" style="margin-bottom: 16px;">
            {#each opdsCatalogs as cat (cat.id)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 1rem;">{cat.alias}</h3>
                  <div class="meta-line" style="margin-top: 6px;">
                    <span class={`tag ${cat.enabled ? 'tag-sage' : ''}`}>
                      {cat.enabled ? t('sources.opds_active') : t('sources.opds_paused')}
                    </span>
                    <span class="tag">{cat.feed_format.toUpperCase()}</span>
                    {#if cat.search_template}
                      <span class="tag tag-sage">{t('sources.opds_live_search')}</span>
                    {:else}
                      <span class="tag">{t('sources.opds_static_feed')}</span>
                    {/if}
                    {#if cat.has_credentials}
                      <span class="tag tag-amber">Auth: {cat.username}</span>
                    {/if}
                    <span class="mono" dir="ltr">{cat.url}</span>
                  </div>
                  {#if cat.last_error}
                    <p style="margin: 6px 0 0; font-size: 0.8rem; color: var(--danger);">
                      {cat.last_error}
                    </p>
                  {/if}
                </div>
                <div class="book-actions">
                  <div class="action-row">
                    <button
                      type="button"
                      class="btn btn-secondary"
                      onclick={() => void handleToggleOpds(cat)}
                    >
                      {cat.enabled ? t('sources.opds_pause') : t('sources.opds_enable')}
                    </button>
                    <button
                      type="button"
                      class="btn btn-danger"
                      onclick={() => void handleRemoveOpds(cat)}
                    >
                      {t('library.remove')}
                    </button>
                  </div>
                </div>
              </article>
            {/each}
          </div>
        {/if}

        <form onsubmit={handleAddCustomOpds}>
          <div class="form-grid">
            <div class="field" style="grid-column: 1 / -1;">
              <label for="opds-url">{t('sources.opds_url_label')}</label>
              <input
                id="opds-url"
                type="url"
                dir="ltr"
                required
                placeholder="https://books.example.org/opds"
                bind:value={newOpdsUrl}
              />
            </div>
            <div class="field">
              <label for="opds-alias">{t('sources.opds_alias_label')}</label>
              <input id="opds-alias" type="text" placeholder="Calibre-Web" bind:value={newOpdsAlias} />
            </div>
            <div class="field">
              <label for="opds-user">{t('sources.opds_user_label')}</label>
              <input id="opds-user" type="text" bind:value={newOpdsUsername} />
            </div>
            <div class="field">
              <label for="opds-pass">{t('sources.opds_pass_label')}</label>
              <input id="opds-pass" type="password" bind:value={newOpdsPassword} />
            </div>
          </div>
          <button
            id="add-opds-btn"
            type="submit"
            class="btn btn-primary"
            disabled={addingOpds || !newOpdsUrl.trim()}
          >
            {addingOpds ? t('sources.opds_probing') : t('sources.opds_add_btn')}
          </button>
        </form>
      </section>

      <section class="panel" style="margin-top: 16px;">
        <div class="meter-header" style="margin-bottom: 6px;">
          <div>
            <h2 style="margin: 0;">{t('sources.nostr_title')}</h2>
          </div>
          <div class="meta-line">
            {#if nostrIdentity}
              <span class="mono" dir="ltr" title={nostrIdentity.pubkey_hex}>
                nostr:{nostrIdentity.short_pubkey}
              </span>
            {/if}
            {#if enabledNostrDirectoryCount > 0}
              <button
                id="refresh-nostr-dir-btn"
                type="button"
                class="btn btn-secondary"
                disabled={refreshingNostrDir}
                onclick={() => void handleRefreshNostrDirectory()}
              >
                {refreshingNostrDir ? t('sources.nostr_querying') : t('sources.nostr_browse_dir')}
              </button>
            {/if}
          </div>
        </div>
        <p class="panel-sub">{t('sources.nostr_sub')}</p>

        {#if nostrPresets.length > 0}
          <div class="preset-grid">
            {#each nostrPresets as preset (preset.id)}
              <div class="preset-card">
                <div>
                  <div class="meta-line" style="margin-bottom: 6px;">
                    <span class="tag">NIP-35 + DIR</span>
                    {#if preset.supports_nip50}
                      <span class="tag tag-accent">NIP-50</span>
                    {:else}
                      <span class="tag tag-sage">Relay</span>
                    {/if}
                  </div>
                  <h3>{preset.alias}</h3>
                  <p>{preset.description}</p>
                </div>
                <div class="action-row">
                  {#if preset.already_added}
                    <span class="tag tag-sage">{t('sources.opds_connected')}</span>
                  {:else}
                    <button
                      type="button"
                      class="btn btn-secondary"
                      disabled={addingNostr}
                      onclick={() => void handleAddNostrPreset(preset)}
                    >
                      {t('sources.opds_connect')}
                    </button>
                  {/if}
                </div>
              </div>
            {/each}
          </div>
        {/if}

        {#if nostrRelays.length > 0}
          <div class="book-list" style="margin-bottom: 16px;">
            {#each nostrRelays as relay (relay.id)}
              <article class="book-row">
                <div class="book-info">
                  <h3 class="book-title" style="font-size: 1rem;">{relay.alias}</h3>
                  <div class="meta-line" style="margin-top: 6px;">
                    <span class={`tag ${relay.enabled ? 'tag-sage' : ''}`}>
                      {relay.enabled ? t('sources.opds_active') : t('sources.opds_paused')}
                    </span>
                    {#if relay.supports_nip50}
                      <span class="tag tag-accent">NIP-50</span>
                    {/if}
                    <span class={`tag ${relay.nip35_enabled ? 'tag-sage' : ''}`}>
                      {relay.nip35_enabled ? 'NIP-35 ✓' : 'NIP-35 ✗'}
                    </span>
                    <span class={`tag ${relay.directory_enabled ? 'tag-sage' : ''}`}>
                      {relay.directory_enabled ? 'NIP-78 ✓' : 'NIP-78 ✗'}
                    </span>
                    <span class="mono" dir="ltr">{relay.url}</span>
                  </div>
                  {#if relay.last_error}
                    <p style="margin: 6px 0 0; font-size: 0.8rem; color: var(--danger);">
                      {relay.last_error}
                    </p>
                  {/if}
                </div>
                <div class="book-actions">
                  <div class="action-row" style="flex-wrap: wrap;">
                    <button
                      type="button"
                      class="btn btn-secondary"
                      onclick={() => void handleUpdateNostrRelay(relay, { enabled: !relay.enabled })}
                    >
                      {relay.enabled ? t('sources.opds_pause') : t('sources.opds_enable')}
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost"
                      onclick={() =>
                        void handleUpdateNostrRelay(relay, { nip35_enabled: !relay.nip35_enabled })}
                    >
                      {relay.nip35_enabled ? 'NIP-35 ✓' : 'NIP-35 ✗'}
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost"
                      onclick={() =>
                        void handleUpdateNostrRelay(relay, { books_only: !relay.books_only })}
                    >
                      {relay.books_only ? 'Books Only' : 'All NIP-35'}
                    </button>
                    <button
                      type="button"
                      class="btn btn-danger"
                      onclick={() => void handleRemoveNostrRelay(relay)}
                    >
                      {t('library.remove')}
                    </button>
                  </div>
                </div>
              </article>
            {/each}
          </div>
        {/if}

        {#if nostrDirectory}
          <div style="margin-bottom: 16px; padding-top: 12px; border-top: 1px solid var(--border-hairline);">
            <div class="meter-header" style="margin-bottom: 8px;">
              <strong>{t('sources.nostr_found_title', { count: nostrDirectory.curators.length })}</strong>
              <span style="font-size: 0.82rem; color: var(--ink-secondary);">
                {t('sources.nostr_relays_responded', {
                  ok: nostrDirectory.relays_succeeded,
                  total: nostrDirectory.relays_queried,
                })}
              </span>
            </div>
            {#if nostrDirectory.curators.length > 0}
              <div class="book-list">
                {#each nostrDirectory.curators as entry (entry.canonical_id)}
                  <article class="book-row">
                    <div class="book-info">
                      <h3 class="book-title" style="font-size: 1rem;">{entry.invite.alias}</h3>
                      {#if entry.invite.description}
                        <p class="book-author" style="margin-top: 2px;">{entry.invite.description}</p>
                      {/if}
                      <div class="meta-line" style="margin-top: 6px;">
                        <span class="tag tag-sage">Nostr ×{entry.announced_by_pubkeys.length}</span>
                        <span class="tag">{governanceLabel(entry.invite.governance)}</span>
                        {#if entry.invite.mirror_urls.length > 0}
                          <span class="mono" dir="ltr">{entry.invite.mirror_urls[0]}</span>
                        {/if}
                      </div>
                    </div>
                    <div class="book-actions">
                      {#if entry.already_subscribed}
                        <span class="tag tag-sage">{t('sources.subscribed')}</span>
                      {:else}
                        <button
                          type="button"
                          class="btn btn-primary"
                          onclick={() => handlePreviewNostrDirectoryCurator(entry)}
                        >
                          {t('sources.preview_subscribe')}
                        </button>
                      {/if}
                    </div>
                  </article>
                {/each}
              </div>
            {/if}
          </div>
        {/if}

        <form onsubmit={handleAddCustomNostr}>
          <div class="form-grid">
            <div class="field" style="grid-column: 1 / -1;">
              <label for="nostr-url">{t('sources.nostr_url_label')}</label>
              <input
                id="nostr-url"
                type="text"
                dir="ltr"
                required
                placeholder="wss://relay.ditto.pub"
                bind:value={newNostrUrl}
              />
            </div>
            <div class="field">
              <label for="nostr-alias">{t('sources.nostr_alias_label')}</label>
              <input id="nostr-alias" type="text" bind:value={newNostrAlias} />
            </div>
            <div class="field" style="justify-content: center; gap: 8px;">
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrNip35} />
                NIP-35 (kind: 2003)
              </label>
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrDirectory} />
                NIP-78 (kind: 30078)
              </label>
              <label class="facet-toggle">
                <input type="checkbox" bind:checked={newNostrBooksOnly} />
                Books Filter
              </label>
            </div>
          </div>
          <button
            id="add-nostr-btn"
            type="submit"
            class="btn btn-primary"
            disabled={addingNostr || !newNostrUrl.trim()}
          >
            {addingNostr ? t('sources.nostr_probing') : t('sources.nostr_add_btn')}
          </button>
        </form>
      </section>

      <section class="panel" style="margin-top: 16px;">
        <h2>{t('sources.swarm_title')}</h2>
        <p class="panel-sub">{t('sources.swarm_sub')}</p>

        <div class="form-grid">
          <div class="field" style="grid-column: 1 / -1;">
            <label for="swarm-feed-input">{t('sources.swarm_input_label')}</label>
            <textarea
              id="swarm-feed-input"
              rows="3"
              dir="ltr"
              style="width: 100%; resize: vertical; font-family: var(--font-mono); font-size: 0.82rem; padding: 10px 12px; border: 1px solid var(--border); border-radius: var(--radius-sm); background: var(--bg-canvas); color: var(--ink);"
              placeholder="https://example.org/torrents.json  OR  magnet:?xt=urn:btih:..."
              bind:value={swarmInput}
            ></textarea>
          </div>
          <div class="field">
            <label for="swarm-alias">{t('sources.swarm_alias_label')}</label>
            <input id="swarm-alias" type="text" placeholder="ATor" bind:value={swarmAlias} />
          </div>
          <div class="field">
            <label for="swarm-match">{t('sources.swarm_match_label')}</label>
            <input id="swarm-match" type="text" bind:value={swarmMatchQuery} />
          </div>
          <div class="field">
            <label for="swarm-min-seeders">{t('sources.swarm_min_seeders')}</label>
            <input id="swarm-min-seeders" type="number" min="0" placeholder="1" bind:value={swarmMinSeeders} />
          </div>
          <div class="field">
            <label for="swarm-max-seeders">{t('sources.swarm_max_seeders')}</label>
            <input id="swarm-max-seeders" type="number" min="0" placeholder="3" bind:value={swarmMaxSeeders} />
          </div>
          <div class="field">
            <label for="swarm-limit">{t('sources.swarm_limit')}</label>
            <input id="swarm-limit" type="number" min="1" placeholder="2500" bind:value={swarmLimit} />
          </div>
          <div class="field" style="justify-content: flex-end;">
            <label class="facet-toggle">
              <input type="checkbox" bind:checked={swarmRarestFirst} />
              {t('sources.swarm_rarest_first')}
            </label>
          </div>
        </div>

        <div class="action-row" style="flex-wrap: wrap; justify-content: space-between; margin-top: 8px;">
          <div class="action-row" style="flex-wrap: wrap;">
            <button
              id="preview-swarm-btn"
              type="button"
              class="btn btn-secondary"
              disabled={swarmBusy || !swarmInput.trim()}
              onclick={() => void handlePreviewSwarmTracker()}
            >
              {swarmBusy ? t('sources.swarm_working') : t('sources.swarm_preview_btn')}
            </button>
            <label class="btn btn-secondary" style="cursor: pointer; display: inline-flex; align-items: center;">
              {t('sources.swarm_load_file')}
              <input
                type="file"
                accept=".json,.jsonl,.ndjson,.csv,.tsv,.txt,application/json,text/csv,text/plain"
                style="display: none;"
                onchange={handleSwarmFileSelected}
              />
            </label>
          </div>
          <div class="action-row" style="flex-wrap: wrap;">
            <button
              id="import-swarm-btn"
              type="button"
              class="btn btn-primary"
              disabled={swarmBusy || !swarmInput.trim()}
              onclick={() => void handleImportSwarmTracker()}
            >
              {t('sources.swarm_import_btn')}
            </button>
            <button
              id="export-swarm-pin-btn"
              type="button"
              class="btn btn-secondary"
              disabled={swarmBusy || !swarmInput.trim()}
              onclick={() => void handleExportSwarmPinCatalog()}
            >
              {t('sources.swarm_export_btn')}
            </button>
            <button
              id="export-swarm-zip-btn"
              type="button"
              class="btn btn-secondary"
              disabled={swarmBusy || !swarmInput.trim()}
              onclick={() => void handleExportSwarmSeedboxZip()}
            >
              {t('sources.swarm_export_zip_btn')}
            </button>
          </div>
        </div>

        {#if swarmPreview}
          <div style="margin-top: 14px; padding-top: 12px; border-top: 1px solid var(--border-hairline);">
            <div class="meta-line" style="margin-bottom: 10px;">
              <span class="tag">{swarmPreview.total_parsed} parsed</span>
              <span class="tag tag-accent">{swarmPreview.matched_count} matched</span>
              {#if swarmPreview.endangered_count > 0}
                <span class="tag tag-amber">{swarmPreview.endangered_count} (≤3)</span>
              {/if}
              {#if swarmPreview.total_bytes > 0}
                <span class="tag">{formatBytes(swarmPreview.total_bytes)}</span>
              {/if}
            </div>
            {#if swarmPreview.sample_entries.length > 0}
              <div style="max-height: 240px; overflow-y: auto; border: 1px solid var(--border-hairline); border-radius: var(--radius-sm);">
                {#each swarmPreview.sample_entries.slice(0, 15) as entry, idx (`${entry.infohash_v2 ?? entry.infohash_v1 ?? idx}`)}
                  <div style="display: flex; justify-content: space-between; align-items: center; gap: 12px; padding: 8px 12px; border-bottom: 1px solid var(--border-hairline); font-size: 0.84rem;">
                    <div style="min-width: 0;">
                      <div style="font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;">
                        {entry.name}
                      </div>
                      <div class="meta-line" style="margin-top: 2px;">
                        {#if entry.group}
                          <span class="tag">{entry.group}</span>
                        {/if}
                        {#if entry.size_bytes > 0}
                          <span>{formatBytes(entry.size_bytes)}</span>
                        {/if}
                        <span class="mono" dir="ltr">{shortHash(entry.infohash_v2 ?? entry.infohash_v1 ?? '')}</span>
                      </div>
                    </div>
                    <div style="flex-shrink: 0;">
                      {#if entry.seeders != null}
                        <span class={`tag ${entry.seeders <= 3 ? 'tag-amber' : 'tag-sage'}`}>
                          {entry.seeders}
                        </span>
                      {:else}
                        <span class="tag">magnet</span>
                      {/if}
                    </div>
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        {/if}
      </section>

      <section class="panel" style="margin-top: 16px;">
        <details>
          <summary style="cursor: pointer; font-weight: 600;">
            {t('sources.advanced_summary')}
          </summary>
          <form onsubmit={handleAddCurator} style="margin-top: 12px;">
            <div class="form-grid">
              <div class="field">
                <label for="cur-alias">{t('sources.swarm_alias_label')}</label>
                <input id="cur-alias" required placeholder="Community Classics" bind:value={newCuratorAlias} />
              </div>
              <div class="field">
                <label for="cur-key">Ed25519 (pk:/ed25519:) / M-of-N JSON</label>
                <input id="cur-key" dir="ltr" required placeholder="pk:... or ed25519:..." bind:value={newCuratorKey} />
              </div>
              <div class="field">
                <label for="cur-prio">{t('sources.priority', { priority: newCuratorPriority })}</label>
                <input id="cur-prio" type="number" min="1" max="1000" bind:value={newCuratorPriority} />
              </div>
              <div class="field">
                <label for="cur-shard">Local Search Shard Dir</label>
                <div class="path-input-row">
                  <input id="cur-shard" dir="ltr" placeholder="/data/search_base_shard" bind:value={newCuratorShardDir} />
                  <button
                    type="button"
                    class="btn btn-secondary btn-sm"
                    onclick={() => void handlePickCuratorShardDir()}
                  >
                    {t('settings.browse')}
                  </button>
                </div>
              </div>
              <div class="field">
                <label for="cur-relay">Nostr Relay</label>
                <input id="cur-relay" dir="ltr" placeholder="wss://relay.example.invalid" bind:value={newCuratorRelay} />
              </div>
            </div>
            <button type="submit" class="btn btn-primary">{t('sources.verify_subscribe')}</button>
          </form>
        </details>
      </section>
