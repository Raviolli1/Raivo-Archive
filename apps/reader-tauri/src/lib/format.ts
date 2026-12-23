export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  const exp = Math.max(0, Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1));
  const val = bytes / Math.pow(1024, exp);
  const formatted = exp === 0 ? (val < 1 ? val.toFixed(1) : val.toFixed(0)) : val >= 10 ? val.toFixed(0) : val.toFixed(1);
  return `${formatted} ${units[exp]}`;
}

export function triggerBlobDownload(blob: Blob, filename: string): void {
  if (typeof document === 'undefined' || typeof URL === 'undefined') return;
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => {
    URL.revokeObjectURL(url);
  }, 60_000);
}

export function formatRate(bps: number): string {
  if (!Number.isFinite(bps) || bps <= 0) return '0 B/s';
  return `${formatBytes(bps)}/s`;
}

export function shortHash(hash: string | null | undefined): string {
  if (!hash) return '—';
  return hash.length > 14 ? `${hash.slice(0, 8)}…${hash.slice(-4)}` : hash;
}

export function sourceTierLabel(tier: string | null | undefined): string {
  switch (tier) {
    case 'hot-v2':
      return 'Hot BT v2';
    case 'hot-v2-magnet':
      return 'Hot BT v2 Magnet';
    case 'cold-v1-promoted':
      return 'Cold v1 Sliced → Hot';
    case 'legacy-v1-magnet':
      return 'Legacy v1 Magnet → Hot';
    case 'open-access-promoted':
      return 'Open-Access → Hot v2';
    case 'opds-promoted':
      return 'OPDS Library → Hot v2';
    case 'nostr-bt-promoted':
      return 'Nostr NIP-35 → Hot v2';
    case 'local-cache':
      return 'Local Cache';
    case 'local-import':
      return 'Local Import';
    case 'rpk-extracted':
      return 'RPK Solid Pack';
    default:
      return tier ?? 'Swarm';
  }
}

export function governanceLabel(
  gov:
    | { mode: 'single_key'; public_key: string }
    | { mode: 'threshold_quorum'; threshold: number; signers: string[] }
): string {
  if (gov.mode === 'single_key') {
    return `Ed25519 (${shortHash(gov.public_key.replace(/^ed25519:/, ''))})`;
  }
  return `${gov.threshold}-of-${gov.signers.length} Quorum`;
}
