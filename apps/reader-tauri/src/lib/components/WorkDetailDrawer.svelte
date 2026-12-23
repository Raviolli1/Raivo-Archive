<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { formatBytes, shortHash } from '../format';
  import {
    createTranslator,
    formatCatalogLanguage,
    shortCatalogLanguageName,
    type UiLocaleCode,
  } from '../i18n';
  import { isSafeExternalBookFormat } from '../readerPrefs';
  import type {
    CachedBookEntry,
    CatalogDocument,
    FederatedSearchHit,
    WorkMirrorSource,
  } from '../types';

  interface Props {
    hit: FederatedSearchHit;
    cached: CachedBookEntry | null;
    busy?: boolean;
    locale?: UiLocaleCode;
    onclose: () => void;
    ondownload: (doc: CatalogDocument, sources: WorkMirrorSource[]) => void;
    ondownloadmirror: (
      doc: CatalogDocument,
      mirror: WorkMirrorSource,
      allSources: WorkMirrorSource[]
    ) => void;
    onread: (book: CachedBookEntry) => void;
    onopenexternal: (book: CachedBookEntry) => void;
    onopenwifi: () => void;
    ontogglepin?: (book: CachedBookEntry) => void;
    onexport?: (book: CachedBookEntry, format: 'epub' | 'html') => void;
  }

  let {
    hit,
    cached,
    busy = false,
    locale = 'en',
    onclose,
    ondownload,
    ondownloadmirror,
    onread,
    onopenexternal,
    onopenwifi,
    ontogglepin,
    onexport,
  }: Props = $props();

  const t = $derived(createTranslator(locale));
  let copiedKey = $state<string | null>(null);

  const COVER_PALETTES = [
    { bg: 'linear-gradient(155deg, #7c2d12 0%, #431407 100%)', spine: '#9a3412', ink: '#fef3eb' },
    { bg: 'linear-gradient(155deg, #1e3a5f 0%, #0f1d30 100%)', spine: '#2c5282', ink: '#eff6ff' },
    { bg: 'linear-gradient(155deg, #1b4332 0%, #0d231a 100%)', spine: '#2d6a4f', ink: '#ecf7f0' },
    { bg: 'linear-gradient(155deg, #6b213a 0%, #3b0f1e 100%)', spine: '#8c2d4d', ink: '#fdf2f6' },
    { bg: 'linear-gradient(155deg, #784915 0%, #422508 100%)', spine: '#9a6020', ink: '#fef8ec' },
    { bg: 'linear-gradient(155deg, #33302c 0%, #1c1917 100%)', spine: '#4a453f', ink: '#f5f1ea' },
  ] as const;

  function hashString(input: string): number {
    let h = 2166136261;
    for (let i = 0; i < input.length; i++) {
      h ^= input.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    return Math.abs(h);
  }

  const coverTheme = $derived(
    COVER_PALETTES[
      hashString(hit.doc.work_cluster_id || hit.doc.title || 'raivo') % COVER_PALETTES.length
    ]
  );

  const allSources = $derived<WorkMirrorSource[]>(
    hit.sources && hit.sources.length > 0
      ? hit.sources
      : [
          {
            source_label: hit.primary_curator,
            source_kind: hit.primary_shard_id.startsWith('opds:')
              ? 'opds'
              : hit.primary_shard_id.startsWith('nostr:')
                ? 'nostr'
                : 'curator',
            format: hit.doc.format,
            filesize: hit.doc.filesize,
            file_sha256: hit.doc.file_sha256,
            v2_infohash: hit.doc.v2_infohash,
            v1_infohash: hit.doc.v1_infohash,
            retrieval_json: hit.doc.retrieval_json,
            oa_pdf_url: hit.doc.oa_pdf_url,
            opds_entry_url: null,
            opds_catalog_id: null,
          },
        ]
  );

  interface RetrievalSummary {
    kind: 'swarm_tracker' | 'cold_slice';
    seeders?: number | null;
    leechers?: number | null;
    group?: string | null;
    trackers: string[];
    containerInfohash?: string;
    byteOffset?: number;
    compressedSize?: number;
  }

  const retrievalInfo = $derived.by<RetrievalSummary | null>(() => {
    const raw = hit.doc.retrieval_json;
    if (!raw) return null;
    try {
      const parsed = JSON.parse(raw) as Record<string, unknown>;
      if (parsed.kind === 'swarm_tracker_hint') {
        const trackers = Array.isArray(parsed.trackers)
          ? parsed.trackers.filter((x): x is string => typeof x === 'string')
          : [];
        return {
          kind: 'swarm_tracker',
          seeders: typeof parsed.seeders === 'number' ? parsed.seeders : null,
          leechers: typeof parsed.leechers === 'number' ? parsed.leechers : null,
          group: typeof parsed.group === 'string' ? parsed.group : null,
          trackers,
        };
      }
      if (typeof parsed.container_infohash_v1 === 'string') {
        return {
          kind: 'cold_slice',
          trackers: [],
          containerInfohash: parsed.container_infohash_v1,
          byteOffset: typeof parsed.byte_offset === 'number' ? parsed.byte_offset : undefined,
          compressedSize:
            typeof parsed.compressed_length === 'number' ? parsed.compressed_length : undefined,
        };
      }
    } catch {
      // Ignore malformed JSON
    }
    return null;
  });

  const magnetUri = $derived.by<string | null>(() => {
    const params: string[] = [];
    const v2 = hit.doc.v2_infohash?.trim();
    const v1 = hit.doc.v1_infohash?.trim();

    if (v2) {
      if (v2.toLowerCase().startsWith('magnet:?')) return v2;
      const cleanV2 = v2.replace(/^(urn:)?btmh:1220/i, '').toLowerCase();
      if (/^[0-9a-f]{64}$/.test(cleanV2)) {
        params.push(`xt=urn:btmh:1220${cleanV2}`);
      }
    }
    if (v1) {
      if (v1.toLowerCase().startsWith('magnet:?')) return v1;
      const cleanV1 = v1.replace(/^(urn:)?btih:/i, '').toLowerCase();
      if (/^[0-9a-f]{40}$/.test(cleanV1)) {
        params.push(`xt=urn:btih:${cleanV1}`);
      }
    }
    if (params.length === 0) return null;

    if (hit.doc.title.trim()) {
      params.push(`dn=${encodeURIComponent(hit.doc.title.trim())}`);
    }
    if (hit.doc.oa_pdf_url?.trim()) {
      params.push(`ws=${encodeURIComponent(hit.doc.oa_pdf_url.trim())}`);
    }
    const trackers = new Set<string>();
    for (const s of allSources) {
      for (const tr of s.trackers ?? []) {
        if (tr.trim()) trackers.add(tr.trim());
      }
    }
    for (const tr of retrievalInfo?.trackers ?? []) {
      if (tr.trim()) trackers.add(tr.trim());
    }
    let trCount = 0;
    for (const tr of trackers) {
      if (trCount >= 8) break;
      params.push(`tr=${encodeURIComponent(tr)}`);
      trCount++;
    }
    return `magnet:?${params.join('&')}`;
  });

  function mirrorTierBadge(m: WorkMirrorSource): string {
    if (m.source_kind === 'nostr') return m.v2_infohash ? 'Nostr · BT v2' : 'Nostr · BT v1';
    if (m.v2_infohash) return 'BitTorrent v2';
    if (m.v1_infohash) return 'BitTorrent v1';
    if (m.retrieval_json) return 'Cold Slice → v2';
    if (m.source_kind === 'opds') return 'OPDS';
    if (m.oa_pdf_url) return 'Open-Access WebSeed';
    return m.source_kind;
  }

  function mirrorBadgeClass(m: WorkMirrorSource): string {
    if (m.source_kind === 'nostr') return 'mirror-chip nostr';
    if (m.v2_infohash || m.v1_infohash || m.retrieval_json) return 'mirror-chip bt';
    return 'mirror-chip opds';
  }

  async function copyValue(key: string, value: string) {
    try {
      await navigator.clipboard.writeText(value);
      copiedKey = key;
      setTimeout(() => {
        if (copiedKey === key) copiedKey = null;
      }, 1800);
    } catch {
      // Clipboard unavailable
    }
  }

  function handleKeydown(ev: KeyboardEvent) {
    if (ev.key === 'Escape') {
      onclose();
    }
  }

  onMount(() => {
    window.addEventListener('keydown', handleKeydown);
  });

  onDestroy(() => {
    window.removeEventListener('keydown', handleKeydown);
  });
</script>

<div
  class="drawer-backdrop"
  role="presentation"
  onclick={(e) => {
    if (e.target === e.currentTarget) onclose();
  }}
>
  <div class="detail-drawer" role="dialog" aria-modal="true" aria-label={t('detail.aria')}>
    <header class="drawer-header">
      <div class="action-row" style="align-items: center;">
        <span class="tag tag-format">{hit.doc.format}</span>
        {#if hit.doc.language}
          <span class="tag">{shortCatalogLanguageName(hit.doc.language, locale)}</span>
        {/if}
        {#if hit.doc.is_stem}
          <span class="tag tag-amber">STEM</span>
        {/if}
      </div>
      <button id="detail-close-btn" type="button" class="btn btn-ghost" onclick={onclose}>
        ✕ {t('detail.close')}
      </button>
    </header>

    <div class="drawer-scroll">
      <div class="detail-hero">
        <div
          class="cover-card"
          style={`background: ${coverTheme.bg}; color: ${coverTheme.ink};`}
          aria-hidden="true"
        >
          <div class="cover-spine" style={`background: ${coverTheme.spine};`}></div>
          <div class="cover-content">
            <span class="cover-format">{hit.doc.format.toUpperCase()}</span>
            <div class="cover-title">{hit.doc.title}</div>
            <div class="cover-footer">
              <div class="cover-author">{hit.doc.author ?? t('discover.unknown_author')}</div>
              {#if hit.doc.year}
                <div class="cover-year">{hit.doc.year}</div>
              {/if}
            </div>
          </div>
        </div>

        <div class="detail-hero-info">
          <h2 class="detail-title">{hit.doc.title}</h2>
          <p class="detail-author">{hit.doc.author ?? t('discover.unknown_author')}</p>

          <div class="detail-primary-actions">
            {#if cached}
              <button class="btn btn-primary" onclick={() => onread(cached)}>
                {t('discover.read_format', { format: cached.format.toUpperCase() })}
              </button>
              {#if isSafeExternalBookFormat(cached.format)}
                <button class="btn btn-secondary" onclick={() => onopenexternal(cached)}>
                  {t('detail.open_system_reader')}
                </button>
              {/if}
              <button class="btn btn-secondary" onclick={onopenwifi}>
                {t('discover.ereader_btn')}
              </button>
              {#if onexport && (cached.format.toLowerCase() === 'rbk' || cached.format.toLowerCase() === 'rbook')}
                <button class="btn btn-secondary" onclick={() => onexport?.(cached, 'epub')}>
                  {t('modal.reader.export_epub')}
                </button>
                <button class="btn btn-ghost" onclick={() => onexport?.(cached, 'html')}>
                  {t('modal.reader.export_html')}
                </button>
              {/if}
              {#if ontogglepin}
                <button class="btn btn-ghost" onclick={() => ontogglepin?.(cached)}>
                  {cached.pinned_by_user ? t('library.unpin') : t('library.pin')}
                </button>
              {/if}
            {:else}
              <button
                id="detail-download-btn"
                class="btn btn-primary"
                disabled={busy}
                onclick={() => ondownload(hit.doc, allSources)}
              >
                {busy ? t('discover.fetching') : t('discover.one_click_download')}
              </button>
              {#if magnetUri}
                <button
                  type="button"
                  class="btn btn-secondary"
                  onclick={() => void copyValue('magnet-top', magnetUri)}
                >
                  {copiedKey === 'magnet-top' ? t('modal.copied') : t('detail.copy_magnet')}
                </button>
              {/if}
            {/if}
          </div>

          {#if cached}
            <div class="meta-line" style="margin-top: 8px;">
              <span class="tag tag-sage">
                {cached.seeding_active ? t('discover.cached_seeding') : t('discover.saved_locally')}
              </span>
              {#if cached.pinned_by_user}
                <span class="tag tag-amber">{t('library.pinned_favorite')}</span>
              {/if}
            </div>
          {/if}
        </div>
      </div>

      <!-- Bibliographic Metadata -->
      <section class="detail-section">
        <h3>{t('detail.metadata')}</h3>
        <dl class="detail-meta-grid">
          <div>
            <dt>{t('detail.format')}</dt>
            <dd class="mono">{hit.doc.format.toUpperCase()}</dd>
          </div>
          <div>
            <dt>{t('detail.size')}</dt>
            <dd>{hit.doc.filesize > 0 ? formatBytes(hit.doc.filesize) : '—'}</dd>
          </div>
          <div>
            <dt>{t('detail.year')}</dt>
            <dd>{hit.doc.year ?? '—'}</dd>
          </div>
          <div>
            <dt>{t('detail.language')}</dt>
            <dd>{hit.doc.language ? formatCatalogLanguage(hit.doc.language, locale) : '—'}</dd>
          </div>
          {#if hit.doc.collection_name}
            <div>
              <dt>{t('detail.collection')}</dt>
              <dd>{hit.doc.collection_name}</dd>
            </div>
          {/if}
          {#if hit.doc.demand_score > 0}
            <div>
              <dt>{t('detail.demand')}</dt>
              <dd class="mono">{hit.doc.demand_score.toFixed(1)}</dd>
            </div>
          {/if}
        </dl>
      </section>

      <!-- Swarm Snapshot / Cold Slice Geometry -->
      {#if retrievalInfo}
        <section class="detail-section">
          <h3>{t('detail.swarm_health')}</h3>
          {#if retrievalInfo.kind === 'swarm_tracker'}
            <div class="meta-line">
              <span class="tag tag-sage">
                {t('detail.seeders_leechers', {
                  seeders: retrievalInfo.seeders ?? 0,
                  leechers: retrievalInfo.leechers ?? 0,
                })}
              </span>
              {#if retrievalInfo.trackers.length > 0}
                <span class="tag">{t('detail.trackers_count', { count: retrievalInfo.trackers.length })}</span>
              {/if}
              {#if retrievalInfo.group}
                <span class="tag">{retrievalInfo.group}</span>
              {/if}
            </div>
          {:else}
            <div class="meta-line">
              <span class="tag tag-amber">Cold Archive Slice</span>
              {#if retrievalInfo.containerInfohash}
                <span class="mono">container:{shortHash(retrievalInfo.containerInfohash)}</span>
              {/if}
              {#if retrievalInfo.byteOffset !== undefined}
                <span class="mono">offset:{retrievalInfo.byteOffset}</span>
              {/if}
              {#if retrievalInfo.compressedSize !== undefined}
                <span class="mono">{formatBytes(retrievalInfo.compressedSize)}</span>
              {/if}
            </div>
          {/if}
        </section>
      {/if}

      <!-- All Available Editions & Mirrors -->
      <section class="detail-section">
        <h3>{t('detail.editions_mirrors', { count: allSources.length })}</h3>
        <div class="mirror-table">
          {#each allSources as mirror, idx (`${mirror.source_label}-${mirror.format}-${idx}`)}
            <div class="mirror-card">
              <div class="mirror-card-main">
                <div class="mirror-card-head">
                  <strong>{mirror.source_label}</strong>
                  <span class={mirrorBadgeClass(mirror)}>{mirrorTierBadge(mirror)}</span>
                </div>
                <div class="meta-line">
                  <span class="tag tag-format">{mirror.format || hit.doc.format}</span>
                  {#if mirror.filesize > 0}
                    <span>{formatBytes(mirror.filesize)}</span>
                  {/if}
                  {#if mirror.trackers && mirror.trackers.length > 0}
                    <span>{t('detail.trackers_count', { count: mirror.trackers.length })}</span>
                  {/if}
                  {#if mirror.file_sha256}
                    <span class="mono">sha256:{shortHash(mirror.file_sha256)}</span>
                  {/if}
                </div>
              </div>
              <button
                type="button"
                class="btn btn-secondary"
                disabled={busy}
                onclick={() => ondownloadmirror(hit.doc, mirror, allSources)}
              >
                {t('detail.download_mirror')}
              </button>
            </div>
          {/each}
        </div>
      </section>

      <!-- Cryptographic & Bibliographic Identifiers -->
      <section class="detail-section">
        <h3>{t('detail.identifiers')}</h3>
        <div class="id-list">
          {#if hit.doc.isbn13}
            <div class="id-row">
              <span class="id-label">ISBN-13</span>
              <code class="id-val">{hit.doc.isbn13}</code>
              <button class="btn btn-ghost" onclick={() => void copyValue('isbn', hit.doc.isbn13!)}>
                {copiedKey === 'isbn' ? t('modal.copied') : t('modal.copy')}
              </button>
            </div>
          {/if}
          {#if hit.doc.doi}
            <div class="id-row">
              <span class="id-label">DOI</span>
              <code class="id-val">{hit.doc.doi}</code>
              <button class="btn btn-ghost" onclick={() => void copyValue('doi', hit.doc.doi!)}>
                {copiedKey === 'doi' ? t('modal.copied') : t('modal.copy')}
              </button>
            </div>
          {/if}
          {#if hit.doc.file_sha256}
            <div class="id-row">
              <span class="id-label">SHA-256</span>
              <code class="id-val">{hit.doc.file_sha256}</code>
              <button class="btn btn-ghost" onclick={() => void copyValue('sha256', hit.doc.file_sha256!)}>
                {copiedKey === 'sha256' ? t('modal.copied') : t('modal.copy')}
              </button>
            </div>
          {/if}
          {#if hit.doc.file_md5}
            <div class="id-row">
              <span class="id-label">MD5</span>
              <code class="id-val">{hit.doc.file_md5}</code>
              <button class="btn btn-ghost" onclick={() => void copyValue('md5', hit.doc.file_md5!)}>
                {copiedKey === 'md5' ? t('modal.copied') : t('modal.copy')}
              </button>
            </div>
          {/if}
          {#if hit.doc.v2_infohash}
            <div class="id-row">
              <span class="id-label">BT v2</span>
              <code class="id-val">{hit.doc.v2_infohash}</code>
              <button class="btn btn-ghost" onclick={() => void copyValue('v2', hit.doc.v2_infohash!)}>
                {copiedKey === 'v2' ? t('modal.copied') : t('modal.copy')}
              </button>
            </div>
          {/if}
          {#if hit.doc.v1_infohash}
            <div class="id-row">
              <span class="id-label">BT v1</span>
              <code class="id-val">{hit.doc.v1_infohash}</code>
              <button class="btn btn-ghost" onclick={() => void copyValue('v1', hit.doc.v1_infohash!)}>
                {copiedKey === 'v1' ? t('modal.copied') : t('modal.copy')}
              </button>
            </div>
          {/if}
          {#if magnetUri}
            <div class="id-row">
              <span class="id-label">{t('detail.magnet_uri')}</span>
              <code class="id-val">{magnetUri}</code>
              <button class="btn btn-ghost" onclick={() => void copyValue('magnet', magnetUri)}>
                {copiedKey === 'magnet' ? t('modal.copied') : t('modal.copy')}
              </button>
            </div>
          {/if}
        </div>
      </section>

      <!-- Vouched Curators -->
      {#if hit.curators_vouching.length > 0}
        <section class="detail-section">
          <h3>{t('detail.vouched_by')}</h3>
          <div class="meta-line">
            {#each hit.curators_vouching as voucher}
              <span class="tag tag-sage">✓ {voucher}</span>
            {/each}
          </div>
        </section>
      {/if}
    </div>
  </div>
</div>
