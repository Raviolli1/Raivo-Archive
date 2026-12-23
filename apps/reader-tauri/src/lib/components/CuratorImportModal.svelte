<script lang="ts">
  import { governanceLabel } from '../format';
  import { createTranslator, type UiLocaleCode } from '../i18n';
  import type { CuratorImportPreview, CuratorInvite, CuratorPack } from '../types';

  interface Props {
    preview: CuratorImportPreview;
    busy: boolean;
    error: string | null;
    locale?: UiLocaleCode;
    onconfirminvite: (invite: CuratorInvite) => void;
    onconfirmpack: (pack: CuratorPack, selectedAliasesOrAll: boolean, selectedKeys: string[]) => void;
    onclose: () => void;
  }

  let { preview, busy, error, locale = 'en', onconfirminvite, onconfirmpack, onclose }: Props = $props();

  const t = $derived(createTranslator(locale));

  let selectedIndices = $state<Record<number, boolean>>({});

  $effect(() => {
    if (preview.kind === 'pack') {
      const next: Record<number, boolean> = {};
      preview.pack.curators.forEach((_, idx) => {
        next[idx] = true;
      });
      selectedIndices = next;
    }
  });

  const selectedCount = $derived(
    preview.kind === 'pack'
      ? preview.pack.curators.filter((_, idx) => selectedIndices[idx]).length
      : 1
  );

  function toggleIndex(idx: number) {
    selectedIndices = { ...selectedIndices, [idx]: !selectedIndices[idx] };
  }

  function submitPack() {
    if (preview.kind !== 'pack') return;
    const chosen = preview.pack.curators.filter((_, idx) => selectedIndices[idx]);
    const filteredPack: CuratorPack = {
      ...preview.pack,
      curators: chosen,
    };
    onconfirmpack(filteredPack, chosen.length === preview.pack.curators.length, []);
  }
</script>

<div
  class="modal-backdrop"
  role="presentation"
  onclick={(e) => {
    if (e.target === e.currentTarget && !busy) onclose();
  }}
>
  <div
    class="modal-card"
    role="dialog"
    aria-modal="true"
    tabindex="-1"
    aria-label={t('modal.curator.confirm_invite')}
  >
    <div class="modal-header">
      <div>
        <h2>
          {preview.kind === 'single_invite'
            ? t('modal.curator.confirm_invite')
            : t('modal.curator.import_pack', { name: preview.pack.pack_name })}
        </h2>
        <p class="panel-sub" style="margin-bottom: 0;">
          {#if preview.kind === 'single_invite'}
            {t('modal.curator.invite_sub')}
          {:else}
            {preview.pack.description ?? t('modal.curator.pack_sub')}
          {/if}
        </p>
      </div>
      <button class="btn btn-ghost" disabled={busy} onclick={onclose}>✕</button>
    </div>

    {#if error}
      <div class="notice notice-error"><span>{error}</span></div>
    {/if}

    {#if preview.kind === 'single_invite'}
      <div class="panel" style="margin-bottom: 16px;">
        <h3 style="margin: 0 0 6px;">{preview.invite.alias}</h3>
        {#if preview.invite.description}
          <p class="panel-sub" style="margin-bottom: 10px;">{preview.invite.description}</p>
        {/if}
        <div class="meta-line" style="margin-bottom: 10px;">
          <span class="tag tag-sage">{governanceLabel(preview.invite.governance)}</span>
          <span class="tag">{t('sources.priority', { priority: preview.invite.trust_priority })}</span>
          <span class="mono">{preview.canonical_id}</span>
        </div>
        {#if preview.invite.nostr_relays.length > 0}
          <p style="margin: 6px 0 0; font-size: 0.82rem; color: var(--ink-secondary);">
            <strong>Nostr:</strong> {preview.invite.nostr_relays.join(', ')}
          </p>
        {/if}
        {#if preview.invite.mirror_urls.length > 0}
          <p style="margin: 6px 0 0; font-size: 0.82rem; color: var(--ink-secondary);">
            <strong>Mirrors:</strong> {preview.invite.mirror_urls.join(', ')}
          </p>
        {/if}
      </div>

      <div class="action-row" style="justify-content: flex-end;">
        <button class="btn btn-secondary" disabled={busy} onclick={onclose}>{t('modal.cancel')}</button>
        <button
          id="confirm-invite-btn"
          class="btn btn-primary"
          disabled={busy}
          onclick={() => onconfirminvite(preview.invite)}
        >
          {busy ? t('modal.curator.subscribing') : t('modal.curator.subscribe')}
        </button>
      </div>
    {:else}
      {#if preview.source_url || preview.pack.maintainer}
        <div class="meta-line" style="margin-bottom: 12px;">
          {#if preview.pack.maintainer}
            <span class="tag">{preview.pack.maintainer}</span>
          {/if}
          {#if preview.source_url}
            <span class="mono">{preview.source_url}</span>
          {/if}
        </div>
      {/if}

      <div class="book-list" style="max-height: 320px; overflow-y: auto; margin-bottom: 16px;">
        {#each preview.pack.curators as cur, idx (`${idx}:${cur.alias}`)}
          <label class="book-row" style="cursor: pointer; align-items: flex-start; gap: 12px;">
            <input
              type="checkbox"
              checked={Boolean(selectedIndices[idx])}
              onchange={() => toggleIndex(idx)}
              style="margin-top: 4px;"
            />
            <div class="book-info">
              <div style="font-weight: 600;">{cur.alias}</div>
              {#if cur.description}
                <div style="font-size: 0.84rem; color: var(--ink-secondary); margin: 2px 0 6px;">
                  {cur.description}
                </div>
              {/if}
              <div class="meta-line">
                <span class="tag tag-sage">{governanceLabel(cur.governance)}</span>
                <span class="tag">{t('sources.priority', { priority: cur.trust_priority })}</span>
                {#if cur.nostr_relays.length > 0}
                  <span>{cur.nostr_relays.length} Nostr</span>
                {/if}
              </div>
            </div>
          </label>
        {/each}
      </div>

      <div class="action-row" style="justify-content: flex-end;">
        <button class="btn btn-secondary" disabled={busy} onclick={onclose}>{t('modal.cancel')}</button>
        <button
          id="confirm-pack-btn"
          class="btn btn-primary"
          disabled={busy || selectedCount === 0}
          onclick={submitPack}
        >
          {busy ? t('modal.curator.importing') : t('modal.curator.subscribe_selected', { count: selectedCount })}
        </button>
      </div>
    {/if}
  </div>
</div>
