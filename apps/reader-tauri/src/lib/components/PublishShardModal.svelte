<script lang="ts">
  import {
    isTauriRuntime,
    openLocalFolder,
    pickCatalogFile,
    pickFolderPath,
    previewPublishShard,
    publishCuratorShard,
  } from '../backend';
  import { formatBytes } from '../format';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import type {
    PublishPreview,
    PublishShardRequest,
    PublishShardResult,
    PublishedShardProfile,
  } from '../types';

  interface Props {
    profiles: PublishedShardProfile[];
    localBookCount: number;
    initialIncludeLibrary?: boolean;
    locale?: UiLocaleCode;
    onpublished: (result: PublishShardResult) => void;
    onclose: () => void;
  }

  let {
    profiles,
    localBookCount,
    initialIncludeLibrary = false,
    locale = 'en',
    onpublished,
    onclose,
  }: Props = $props();

  const t = $derived(createTranslator(locale));
  const nativeDesktop = isTauriRuntime();

  let selectedSlug = $state<string | null>(null);
  let name = $state('');
  let description = $state('');
  let maintainer = $state('');
  let mirrorUrl = $state('');
  let outputDir = $state('');

  let includeLocalLibrary = $state(false);
  let pinnedOnly = $state(false);
  let booksDirs = $state<string[]>([]);
  let booksDirDraft = $state('');
  let catalogFiles = $state<string[]>([]);
  let catalogFileDraft = $state('');
  let torrentsDirs = $state<string[]>([]);
  let torrentsDirDraft = $state('');
  let inlineCatalogText = $state('');

  let seedLocalBooks = $state(true);
  let distillRpk = $state(false);
  let rpkUseZstdDict = $state(true);
  let rpkEnableDeltas = $state(true);
  let rpkPieceSize = $state(262144);
  let rpkCodecId = $state('');
  let buildTorrent = $state(true);
  let buildOfflineSqlite = $state(false);
  let subscribeLocally = $state(true);
  let announceNostr = $state(false);

  let previewing = $state(false);
  let publishing = $state(false);
  let error = $state<string | null>(null);
  let preview = $state<PublishPreview | null>(null);
  let receipt = $state<PublishShardResult | null>(null);
  let copiedKey = $state<string | null>(null);

  $effect(() => {
    includeLocalLibrary = initialIncludeLibrary;
  });

  function loadProfile(profile: PublishedShardProfile) {
    selectedSlug = profile.slug;
    name = profile.name;
    description = profile.description ?? '';
    maintainer = profile.maintainer ?? '';
    mirrorUrl = profile.mirror_url ?? '';
    outputDir = profile.output_dir ?? '';
    receipt = null;
    error = null;
  }

  function resetNewIdentity() {
    selectedSlug = null;
    name = '';
    description = '';
    maintainer = '';
    mirrorUrl = '';
    outputDir = '';
    receipt = null;
    error = null;
  }

  function addUnique(list: string[], value: string): string[] {
    const trimmed = value.trim();
    if (!trimmed || list.includes(trimmed)) return list;
    return [...list, trimmed];
  }

  function removeItem(list: string[], idx: number): string[] {
    return list.filter((_, i) => i !== idx);
  }

  async function browseBooksDir() {
    try {
      const picked = await pickFolderPath(t('publish.pick_books_folder'));
      if (picked) {
        booksDirs = addUnique(booksDirs, picked);
        preview = null;
      }
    } catch (e) {
      error = String(e);
    }
  }

  async function browseCatalogFile() {
    try {
      const picked = await pickCatalogFile();
      if (picked) {
        catalogFiles = addUnique(catalogFiles, picked);
        preview = null;
      }
    } catch (e) {
      error = String(e);
    }
  }

  async function browseTorrentsDir() {
    try {
      const picked = await pickFolderPath(t('publish.pick_torrents_folder'));
      if (picked) {
        torrentsDirs = addUnique(torrentsDirs, picked);
        preview = null;
      }
    } catch (e) {
      error = String(e);
    }
  }

  async function browseOutputDir() {
    try {
      const picked = await pickFolderPath(t('publish.pick_output_folder'));
      if (picked) {
        outputDir = picked;
      }
    } catch (e) {
      error = String(e);
    }
  }

  function buildRequest(): PublishShardRequest {
    const allBooksDirs = booksDirDraft.trim() ? addUnique(booksDirs, booksDirDraft) : booksDirs;
    const allCatalogFiles = catalogFileDraft.trim()
      ? addUnique(catalogFiles, catalogFileDraft)
      : catalogFiles;
    const allTorrentsDirs = torrentsDirDraft.trim()
      ? addUnique(torrentsDirs, torrentsDirDraft)
      : torrentsDirs;

    return {
      name: name.trim(),
      description: description.trim() || null,
      maintainer: maintainer.trim() || null,
      slug: selectedSlug,
      mirror_url: mirrorUrl.trim() || null,
      trust_priority: 65,
      include_local_library: includeLocalLibrary,
      pinned_only: pinnedOnly,
      books_dirs: allBooksDirs,
      catalog_files: allCatalogFiles,
      inline_catalog_text: inlineCatalogText.trim() || null,
      torrents_dirs: allTorrentsDirs,
      seed_local_books: seedLocalBooks,
      distill_rpk: distillRpk,
      rpk_piece_size: distillRpk ? rpkPieceSize : null,
      rpk_use_zstd_dict: distillRpk ? rpkUseZstdDict : true,
      rpk_codec_id: distillRpk ? rpkCodecId.trim() || null : null,
      rpk_enable_edition_deltas: distillRpk ? rpkEnableDeltas : true,
      rpk_max_books_per_frame: distillRpk ? 8 : null,
      build_torrent: buildTorrent,
      build_offline_sqlite: buildOfflineSqlite,
      subscribe_locally: subscribeLocally,
      announce_nostr: announceNostr,
      nostr_relays: [],
      recommend_invites: [],
      output_dir: outputDir.trim() || null,
      key_path: null,
      sequence_override: null,
    };
  }

  const hasAnySource = $derived(
    includeLocalLibrary ||
      booksDirs.length > 0 ||
      Boolean(booksDirDraft.trim()) ||
      catalogFiles.length > 0 ||
      Boolean(catalogFileDraft.trim()) ||
      torrentsDirs.length > 0 ||
      Boolean(torrentsDirDraft.trim()) ||
      Boolean(inlineCatalogText.trim())
  );

  async function handlePreview() {
    error = null;
    previewing = true;
    try {
      preview = await previewPublishShard(buildRequest());
    } catch (e) {
      error = String(e);
    } finally {
      previewing = false;
    }
  }

  async function handlePublish(e: Event) {
    e.preventDefault();
    error = null;
    if (!name.trim()) {
      error = t('publish.err_name_required');
      return;
    }
    if (!hasAnySource) {
      error = t('publish.err_source_required');
      return;
    }
    publishing = true;
    try {
      const res = await publishCuratorShard(buildRequest());
      receipt = res;
      selectedSlug = res.profile.slug;
      onpublished(res);
    } catch (err) {
      error = String(err);
    } finally {
      publishing = false;
    }
  }

  async function copyText(key: string, text: string) {
    try {
      await navigator.clipboard.writeText(text);
      copiedKey = key;
      setTimeout(() => {
        if (copiedKey === key) copiedKey = null;
      }, 2000);
    } catch (e) {
      error = String(e);
    }
  }

  async function handleOpenSiteFolder(path: string) {
    try {
      await openLocalFolder(path);
    } catch (e) {
      error = String(e);
    }
  }

  function handleWindowKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && !publishing) {
      onclose();
    }
  }
</script>

<svelte:window onkeydown={handleWindowKeydown} />

<div
  class="modal-backdrop"
  role="presentation"
  onclick={(e) => {
    if (e.target === e.currentTarget && !publishing) onclose();
  }}
>
  <div
    class="modal-card publish-modal"
    role="dialog"
    aria-modal="true"
    tabindex="-1"
    aria-label={t('publish.modal_title')}
  >
    <div class="modal-header">
      <div>
        <h2>{t('publish.modal_title')}</h2>
        <p class="panel-sub" style="margin-bottom: 0;">{t('publish.modal_sub')}</p>
      </div>
      <button class="btn btn-ghost" type="button" disabled={publishing} onclick={onclose}>✕</button>
    </div>

    {#if error}
      <div class="notice notice-error"><span>{error}</span></div>
    {/if}

    {#if receipt}
      <div class="publish-receipt">
        <div class="notice notice-success">
          <span>
            {t('publish.receipt_banner', {
              name: receipt.profile.name,
              seq: receipt.sequence,
              count: receipt.total_documents,
              chunks: receipt.chunk_count,
              size: formatBytes(receipt.total_index_bytes),
            })}
          </span>
        </div>

        <div class="meta-line" style="margin-bottom: 14px;">
          <span class="tag tag-sage">#{receipt.sequence}</span>
          {#if receipt.subscribed_locally}
            <span class="tag tag-sage">{t('publish.badge_subscribed')}</span>
          {/if}
          {#if receipt.local_books_seeded > 0}
            <span class="tag tag-sage">
              {t('publish.badge_seeded', { count: receipt.local_books_seeded })}
            </span>
          {/if}
          {#if receipt.shard_torrent_path}
            <span class="tag">shard.torrent</span>
          {/if}
          {#if receipt.offline_sqlite_path}
            <span class="tag">SQLite FTS5</span>
          {/if}
          {#if receipt.rpk_summary}
            <span class="tag tag-accent">
              {t('publish.badge_rpk_packed', {
                count: receipt.rpk_summary.books_packed,
                ratio: receipt.rpk_summary.compression_ratio.toFixed(2),
              })}
            </span>
          {/if}
        </div>

        {#if receipt.rpk_summary}
          <div class="publish-receipt-block">
            <div class="publish-receipt-label">
              <strong>{t('publish.receipt_rpk_title')}</strong>
              <span class="tag tag-sage">
                {receipt.rpk_summary.compression_ratio.toFixed(2)}×
              </span>
            </div>
            <p class="panel-sub" style="margin: 4px 0 6px; font-size: 0.84rem;">
              {t('publish.receipt_rpk_stats', {
                packs: receipt.rpk_summary.packs_built,
                books: receipt.rpk_summary.books_packed,
                deltas: receipt.rpk_summary.edition_deltas_coded,
                assets: receipt.rpk_summary.tier2_unique_assets,
                size: formatBytes(receipt.rpk_summary.total_final_rpk_bytes),
              })}
            </p>
            {#if receipt.rpk_summary.pinned_codecs.length > 0}
              <div class="publish-chip-row">
                {#each receipt.rpk_summary.pinned_codecs as pin (pin.artifact_sha256)}
                  <span class="tag" dir="ltr">
                    {pin.codec_id} · {formatBytes(pin.byte_len)} · {pin.artifact_sha256.slice(0, 10)}…
                  </span>
                {/each}
              </div>
            {/if}
          </div>
        {/if}

        <div class="publish-receipt-block">
          <div class="publish-receipt-label">
            <strong>{t('publish.receipt_invite')}</strong>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => void copyText('invite', receipt!.invite_uri)}
            >
              {copiedKey === 'invite' ? t('publish.copied') : t('publish.copy')}
            </button>
          </div>
          <code class="publish-code" dir="ltr">{receipt.invite_uri}</code>
        </div>

        <div class="publish-receipt-block">
          <div class="publish-receipt-label">
            <strong>{t('publish.receipt_pkarr')}</strong>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => void copyText('pkarr', receipt!.pkarr_uri)}
            >
              {copiedKey === 'pkarr' ? t('publish.copied') : t('publish.copy')}
            </button>
          </div>
          <code class="publish-code" dir="ltr">{receipt.pkarr_uri}</code>
        </div>

        <div class="publish-receipt-block">
          <div class="publish-receipt-label">
            <strong>{t('publish.receipt_site_folder')}</strong>
            <div class="action-row">
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                onclick={() => void copyText('site', receipt!.site_dir)}
              >
                {copiedKey === 'site' ? t('publish.copied') : t('publish.copy')}
              </button>
              {#if nativeDesktop}
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  onclick={() => void handleOpenSiteFolder(receipt!.site_dir)}
                >
                  {t('publish.open_site_folder')}
                </button>
              {/if}
            </div>
          </div>
          <code class="publish-code" dir="ltr">{receipt.site_dir}</code>
          <p class="panel-sub" style="margin: 6px 0 0; font-size: 0.82rem;">
            {t('publish.deploy_hint')}
          </p>
        </div>

        <div class="publish-receipt-block">
          <div class="publish-receipt-label">
            <strong>{t('publish.receipt_pin_cmd')}</strong>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => void copyText('pin', receipt!.library_pin_command)}
            >
              {copiedKey === 'pin' ? t('publish.copied') : t('publish.copy')}
            </button>
          </div>
          <code class="publish-code" dir="ltr">{receipt.library_pin_command}</code>
        </div>

        {#if receipt.warnings.length > 0}
          <div class="notice" style="margin-top: 12px;">
            <span>{receipt.warnings.join(' · ')}</span>
          </div>
        {/if}

        <div class="action-row" style="justify-content: flex-end; margin-top: 16px;">
          <button
            type="button"
            class="btn btn-secondary"
            onclick={() => {
              receipt = null;
              preview = null;
            }}
          >
            {t('publish.publish_another')}
          </button>
          <button type="button" class="btn btn-primary" onclick={onclose}>
            {t('publish.done')}
          </button>
        </div>
      </div>
    {:else}
      <form class="publish-form" onsubmit={handlePublish}>
        {#if profiles.length > 0}
          <div class="publish-section">
            <div class="publish-section-title">{t('publish.saved_profiles')}</div>
            <div class="publish-chip-row">
              <button
                type="button"
                class={`filter-chip ${selectedSlug === null ? 'active' : ''}`}
                onclick={resetNewIdentity}
              >
                + {t('publish.new_identity')}
              </button>
              {#each profiles as prof (prof.slug)}
                <button
                  type="button"
                  class={`filter-chip ${selectedSlug === prof.slug ? 'active' : ''}`}
                  onclick={() => loadProfile(prof)}
                >
                  {prof.name} · #{prof.last_sequence} ({prof.last_doc_count})
                </button>
              {/each}
            </div>
          </div>
        {/if}

        <div class="publish-section">
          <div class="publish-section-title">{t('publish.step_identity')}</div>
          <div class="form-grid">
            <div class="field">
              <label for="pub-name">{t('publish.name_label')}</label>
              <input
                id="pub-name"
                type="text"
                placeholder={t('publish.name_placeholder')}
                bind:value={name}
                required
              />
            </div>
            <div class="field">
              <label for="pub-maintainer">{t('publish.maintainer_label')}</label>
              <input
                id="pub-maintainer"
                type="text"
                placeholder={t('publish.maintainer_placeholder')}
                bind:value={maintainer}
              />
            </div>
            <div class="field" style="grid-column: 1 / -1;">
              <label for="pub-desc">{t('publish.desc_label')}</label>
              <input
                id="pub-desc"
                type="text"
                placeholder={t('publish.desc_placeholder')}
                bind:value={description}
              />
            </div>
            <div class="field" style="grid-column: 1 / -1;">
              <label for="pub-mirror">{t('publish.mirror_label')}</label>
              <input
                id="pub-mirror"
                type="text"
                dir="ltr"
                placeholder="https://username.github.io/my-shard/catalog"
                bind:value={mirrorUrl}
              />
            </div>
            <div class="field" style="grid-column: 1 / -1;">
              <label for="pub-output-dir">{t('publish.output_dir_label')}</label>
              <div class="publish-input-row">
                <input
                  id="pub-output-dir"
                  type="text"
                  dir="ltr"
                  placeholder={t('publish.output_dir_placeholder')}
                  bind:value={outputDir}
                />
                {#if nativeDesktop}
                  <button
                    type="button"
                    class="btn btn-secondary btn-sm"
                    onclick={() => void browseOutputDir()}
                  >
                    {t('publish.browse')}
                  </button>
                {/if}
              </div>
            </div>
          </div>
        </div>

        <div class="publish-section">
          <div class="publish-section-title">{t('publish.step_sources')}</div>

          <div class="publish-check-group">
            <label class="publish-checkbox">
              <input
                type="checkbox"
                bind:checked={includeLocalLibrary}
                onchange={() => (preview = null)}
              />
              <span>{t('publish.include_library', { count: localBookCount })}</span>
            </label>
            {#if includeLocalLibrary}
              <label class="publish-checkbox" style="margin-inline-start: 22px;">
                <input
                  type="checkbox"
                  bind:checked={pinnedOnly}
                  onchange={() => (preview = null)}
                />
                <span>{t('publish.pinned_only')}</span>
              </label>
            {/if}
          </div>

          <div class="field" style="margin-top: 10px;">
            <label for="pub-books-dir">{t('publish.books_dir_label')}</label>
            <div class="publish-input-row">
              <input
                id="pub-books-dir"
                type="text"
                dir="ltr"
                placeholder="/path/to/Calibre Library or /path/to/ebooks"
                bind:value={booksDirDraft}
              />
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                disabled={!booksDirDraft.trim()}
                onclick={() => {
                  booksDirs = addUnique(booksDirs, booksDirDraft);
                  booksDirDraft = '';
                  preview = null;
                }}
              >
                {t('publish.add_path')}
              </button>
              {#if nativeDesktop}
                <button
                  type="button"
                  class="btn btn-secondary btn-sm"
                  onclick={() => void browseBooksDir()}
                >
                  {t('publish.browse')}
                </button>
              {/if}
            </div>
            {#if booksDirs.length > 0}
              <div class="publish-chip-row">
                {#each booksDirs as dir, idx (dir)}
                  <span class="tag publish-path-chip" dir="ltr">
                    {dir}
                    <button
                      type="button"
                      class="chip-remove"
                      aria-label={t('publish.remove')}
                      onclick={() => {
                        booksDirs = removeItem(booksDirs, idx);
                        preview = null;
                      }}
                    >
                      ×
                    </button>
                  </span>
                {/each}
              </div>
            {/if}
          </div>

          <div class="field" style="margin-top: 10px;">
            <label for="pub-catalog-file">{t('publish.catalog_file_label')}</label>
            <div class="publish-input-row">
              <input
                id="pub-catalog-file"
                type="text"
                dir="ltr"
                placeholder="/path/to/books.csv (.tsv, .json, .ndjson, .parquet)"
                bind:value={catalogFileDraft}
              />
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                disabled={!catalogFileDraft.trim()}
                onclick={() => {
                  catalogFiles = addUnique(catalogFiles, catalogFileDraft);
                  catalogFileDraft = '';
                  preview = null;
                }}
              >
                {t('publish.add_path')}
              </button>
              {#if nativeDesktop}
                <button
                  type="button"
                  class="btn btn-secondary btn-sm"
                  onclick={() => void browseCatalogFile()}
                >
                  {t('publish.browse')}
                </button>
              {/if}
            </div>
            {#if catalogFiles.length > 0}
              <div class="publish-chip-row">
                {#each catalogFiles as file, idx (file)}
                  <span class="tag publish-path-chip" dir="ltr">
                    {file}
                    <button
                      type="button"
                      class="chip-remove"
                      aria-label={t('publish.remove')}
                      onclick={() => {
                        catalogFiles = removeItem(catalogFiles, idx);
                        preview = null;
                      }}
                    >
                      ×
                    </button>
                  </span>
                {/each}
              </div>
            {/if}
          </div>

          <div class="field" style="margin-top: 10px;">
            <label for="pub-torrents-dir">{t('publish.torrents_dir_label')}</label>
            <div class="publish-input-row">
              <input
                id="pub-torrents-dir"
                type="text"
                dir="ltr"
                placeholder="/path/to/torrents-folder"
                bind:value={torrentsDirDraft}
              />
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                disabled={!torrentsDirDraft.trim()}
                onclick={() => {
                  torrentsDirs = addUnique(torrentsDirs, torrentsDirDraft);
                  torrentsDirDraft = '';
                  preview = null;
                }}
              >
                {t('publish.add_path')}
              </button>
              {#if nativeDesktop}
                <button
                  type="button"
                  class="btn btn-secondary btn-sm"
                  onclick={() => void browseTorrentsDir()}
                >
                  {t('publish.browse')}
                </button>
              {/if}
            </div>
            {#if torrentsDirs.length > 0}
              <div class="publish-chip-row">
                {#each torrentsDirs as dir, idx (dir)}
                  <span class="tag publish-path-chip" dir="ltr">
                    {dir}
                    <button
                      type="button"
                      class="chip-remove"
                      aria-label={t('publish.remove')}
                      onclick={() => {
                        torrentsDirs = removeItem(torrentsDirs, idx);
                        preview = null;
                      }}
                    >
                      ×
                    </button>
                  </span>
                {/each}
              </div>
            {/if}
          </div>

          <div class="field" style="margin-top: 10px;">
            <label for="pub-inline">{t('publish.inline_label')}</label>
            <textarea
              id="pub-inline"
              rows="3"
              dir="ltr"
              placeholder={'title,author,year,language,format,url\n"Frankenstein",Mary Shelley,1818,en,epub,https://www.gutenberg.org/ebooks/84.epub3.images'}
              bind:value={inlineCatalogText}
              oninput={() => (preview = null)}
            ></textarea>
          </div>
        </div>

        <div class="publish-section">
          <div class="publish-section-title">{t('publish.step_options')}</div>
          <div class="publish-options-grid">
            <label class="publish-checkbox">
              <input type="checkbox" bind:checked={distillRpk} />
              <span>{t('publish.opt_distill_rpk')}</span>
            </label>
            <label class="publish-checkbox">
              <input type="checkbox" bind:checked={seedLocalBooks} />
              <span>{t('publish.opt_seed_local')}</span>
            </label>
            <label class="publish-checkbox">
              <input type="checkbox" bind:checked={buildTorrent} />
              <span>{t('publish.opt_build_torrent')}</span>
            </label>
            <label class="publish-checkbox">
              <input type="checkbox" bind:checked={buildOfflineSqlite} />
              <span>{t('publish.opt_build_sqlite')}</span>
            </label>
            <label class="publish-checkbox">
              <input type="checkbox" bind:checked={subscribeLocally} />
              <span>{t('publish.opt_subscribe_local')}</span>
            </label>
            <label class="publish-checkbox">
              <input type="checkbox" bind:checked={announceNostr} />
              <span>{t('publish.opt_announce_nostr')}</span>
            </label>
          </div>

          {#if distillRpk}
            <div class="publish-preview-box" style="margin-top: 10px;">
              <div class="publish-options-grid" style="margin-bottom: 10px;">
                <label class="publish-checkbox">
                  <input type="checkbox" bind:checked={rpkUseZstdDict} />
                  <span>{t('publish.opt_rpk_zstd_dict')}</span>
                </label>
                <label class="publish-checkbox">
                  <input type="checkbox" bind:checked={rpkEnableDeltas} />
                  <span>{t('publish.opt_rpk_deltas')}</span>
                </label>
              </div>
              <div class="publish-form-grid">
                <div class="field">
                  <label for="pub-rpk-codec-id">{t('publish.rpk_codec_id_label')}</label>
                  <input
                    id="pub-rpk-codec-id"
                    type="text"
                    dir="ltr"
                    placeholder="raivo-dict-en-prose-v1"
                    disabled={!rpkUseZstdDict}
                    bind:value={rpkCodecId}
                  />
                </div>
                <div class="field">
                  <label for="pub-rpk-piece-size">{t('publish.rpk_piece_size_label')}</label>
                  <select id="pub-rpk-piece-size" bind:value={rpkPieceSize}>
                    <option value={131072}>128 KiB</option>
                    <option value={262144}>256 KiB (Recommended)</option>
                    <option value={524288}>512 KiB</option>
                    <option value={1048576}>1 MiB</option>
                  </select>
                </div>
              </div>
            </div>
          {/if}
        </div>

        {#if preview}
          <div class="publish-preview-box">
            <div class="meta-line" style="margin-bottom: 8px;">
              <strong>
                {t('publish.preview_summary', {
                  count: preview.total_documents,
                  dupes: preview.duplicates_merged,
                })}
              </strong>
              {#if preview.detected_calibre}
                <span class="tag tag-sage">{t('publish.calibre_detected')}</span>
              {/if}
              {#if preview.local_files_count > 0}
                <span class="tag">{t('publish.local_files', { count: preview.local_files_count })}</span>
              {/if}
            </div>
            <div class="publish-chip-row" style="margin-bottom: 8px;">
              {#each Object.entries(preview.format_counts) as [fmt, cnt] (fmt)}
                <span class="tag">{fmt.toUpperCase()} · {cnt}</span>
              {/each}
              {#each Object.entries(preview.language_counts) as [lang, cnt] (lang)}
                <span class="tag">{lang.toUpperCase()} · {cnt}</span>
              {/each}
            </div>
            {#if preview.samples.length > 0}
              <div class="publish-sample-list">
                {#each preview.samples.slice(0, 6) as sample, idx (`${idx}:${sample.title}`)}
                  <div class="publish-sample-row">
                    <span class="publish-sample-title">{sample.title}</span>
                    <span class="meta-line">
                      {#if sample.author}<span>{sample.author}</span>{/if}
                      <span class="tag">{sample.format.toUpperCase()}</span>
                      {#if sample.has_p2p}<span class="tag tag-sage">P2P</span>{/if}
                      {#if sample.has_web_seed}<span class="tag">HTTP</span>{/if}
                    </span>
                  </div>
                {/each}
              </div>
            {/if}
            {#if preview.warnings.length > 0}
              <p class="panel-sub" style="margin: 8px 0 0; color: var(--accent);">
                {preview.warnings.join(' · ')}
              </p>
            {/if}
          </div>
        {/if}

        <div class="action-row" style="justify-content: space-between; margin-top: 16px;">
          <button
            type="button"
            class="btn btn-secondary"
            disabled={previewing || publishing || !hasAnySource}
            onclick={() => void handlePreview()}
          >
            {previewing ? t('publish.previewing') : t('publish.preview_btn')}
          </button>
          <div class="action-row">
            <button type="button" class="btn btn-secondary" disabled={publishing} onclick={onclose}>
              {t('modal.cancel')}
            </button>
            <button
              id="publish-shard-submit-btn"
              type="submit"
              class="btn btn-primary"
              disabled={publishing || !name.trim() || !hasAnySource}
            >
              {publishing ? t('publish.publishing') : t('publish.publish_btn')}
            </button>
          </div>
        </div>
      </form>
    {/if}
  </div>
</div>
