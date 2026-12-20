#!/usr/bin/env python3
"""Assembles the static GitHub Pages bundle for a signed Raivo Archive catalog shard."""

from __future__ import annotations

import argparse
import html
import json
import shutil
from datetime import datetime, timezone
from pathlib import Path


def format_bytes(num_bytes: int) -> str:
    units = ("B", "KiB", "MiB", "GiB")
    val = float(num_bytes)
    for unit in units:
        if val < 1024.0 or unit == units[-1]:
            return f"{val:.1f} {unit}" if unit != "B" else f"{int(val)} B"
        val /= 1024.0
    return f"{num_bytes} B"


def render_index_html(
    *,
    curator_name: str,
    pkarr_uri: str,
    sequence: int,
    base_manifest_sha256: str,
    invite_uri: str,
    mirror_base_url: str,
    stats: dict[str, int],
    chunk_count: int,
    total_index_bytes: int,
    has_torrent: bool,
    updated_iso: str,
) -> str:
    pack_url = f"{mirror_base_url.rstrip('/')}/starter-pack.json"
    manifest_url = f"{mirror_base_url.rstrip('/')}/root_manifest.json"
    index_url = f"{mirror_base_url.rstrip('/')}/index_manifest.json"
    torrent_url = f"{mirror_base_url.rstrip('/')}/shard.torrent"

    gutenberg = int(stats.get("gutenberg_books", 0))
    ia_bt = int(stats.get("internet_archive_bt_books", 0))
    oapen = int(stats.get("oapen_oa_books", 0))
    arxiv = int(stats.get("arxiv_papers", 0))
    se = int(stats.get("standard_ebooks", 0))
    total_docs = int(stats.get("total_documents", gutenberg + ia_bt + oapen + arxiv + se))
    extra_stat_cards: list[str] = []
    if ia_bt > 0:
        extra_stat_cards.append(
            f'<div class="stat"><strong>{ia_bt:,}</strong><span>Internet Archive (BT Swarms)</span></div>'
        )
    if oapen > 0:
        extra_stat_cards.append(
            f'<div class="stat"><strong>{oapen:,}</strong><span>OAPEN Academic OA Books</span></div>'
        )
    if se > 0:
        extra_stat_cards.append(
            f'<div class="stat"><strong>{se:,}</strong><span>Standard Ebooks EPUBs</span></div>'
        )
    extra_stats_html = "\n        ".join(extra_stat_cards)
    torrent_link_html = (
        f'<li><a href="{html.escape(torrent_url)}"><code>catalog/shard.torrent</code></a> — BitTorrent v2/hybrid shard torrent for P2P chunk seeding</li>'
        if has_torrent
        else ""
    )

    return f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{html.escape(curator_name)} — Raivo Archive Catalog</title>
  <style>
    :root {{
      --bg: #0f1419;
      --card: #161d26;
      --border: #263241;
      --ink: #eef2f6;
      --muted: #98a6b5;
      --accent: #38bdf8;
      --sage: #34d399;
      --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
      --sans: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      padding: 32px 16px 64px;
      background: var(--bg);
      color: var(--ink);
      font-family: var(--sans);
      line-height: 1.6;
    }}
    main {{ max-width: 820px; margin: 0 auto; }}
    .badge {{
      display: inline-block;
      padding: 3px 10px;
      border-radius: 999px;
      background: rgba(52, 211, 153, 0.14);
      color: var(--sage);
      font-size: 0.82rem;
      font-weight: 600;
      margin-bottom: 10px;
    }}
    h1 {{ margin: 0 0 8px; font-size: 2rem; }}
    .sub {{ color: var(--muted); margin: 0 0 24px; }}
    .card {{
      background: var(--card);
      border: 1px solid var(--border);
      border-radius: 12px;
      padding: 20px 22px;
      margin-bottom: 18px;
    }}
    .stats {{
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(160px, 1fr));
      gap: 12px;
      margin: 14px 0 6px;
    }}
    .stat {{
      background: rgba(255, 255, 255, 0.03);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 12px;
    }}
    .stat strong {{ display: block; font-size: 1.35rem; }}
    .stat span {{ color: var(--muted); font-size: 0.85rem; }}
    .btn-row {{ display: flex; flex-wrap: wrap; gap: 10px; margin-top: 14px; }}
    .btn {{
      display: inline-block;
      padding: 10px 16px;
      border-radius: 8px;
      text-decoration: none;
      font-weight: 600;
      font-size: 0.95rem;
    }}
    .btn-primary {{ background: var(--accent); color: #081018; }}
    .btn-secondary {{ border: 1px solid var(--border); color: var(--ink); }}
    code, pre {{
      font-family: var(--mono);
      font-size: 0.86rem;
    }}
    pre {{
      background: #0b0f14;
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 12px 14px;
      overflow-x: auto;
      white-space: pre-wrap;
      word-break: break-all;
    }}
    ul {{ padding-left: 20px; }}
    a {{ color: var(--accent); }}
    .meta {{ color: var(--muted); font-size: 0.85rem; }}
  </style>
</head>
<body>
  <main>
    <span class="badge">Zero-Backend Static Signed Shard · Ed25519 Verified</span>
    <h1>{html.escape(curator_name)}</h1>
    <p class="sub">
      Opt-in, 1-click removable public-domain &amp; open-access starter catalog for
      <a href="https://github.com/Raviolli1/Raivo-Archive">Raivo Archive</a>.
      Aggregates Project Gutenberg, Internet Archive Public-Domain BitTorrent swarms,
      OAPEN open-access academic books, arXiv STEM PDFs, and Standard Ebooks into
      content-addressed (128 KiB) SHA-256 search chunks rooted in an Ed25519-signed manifest.
    </p>

    <section class="card">
      <h2>1-Click Subscribe</h2>
      <div class="stats">
        <div class="stat"><strong>{total_docs:,}</strong><span>Total Indexed Works</span></div>
        <div class="stat"><strong>{gutenberg:,}</strong><span>Project Gutenberg EPUBs</span></div>
        {extra_stats_html}
        <div class="stat"><strong>{arxiv:,}</strong><span>arXiv STEM PDFs</span></div>
        <div class="stat"><strong>{format_bytes(total_index_bytes)}</strong><span>{chunk_count:,} Static Chunks</span></div>
      </div>
      <div class="btn-row">
        <a class="btn btn-primary" href="{html.escape(invite_uri)}">Open in Raivo Archive</a>
        <a class="btn btn-secondary" href="{html.escape(pack_url)}">Download starter-pack.json</a>
        <a class="btn btn-secondary" href="{html.escape(manifest_url)}">Inspect Signed Manifest</a>
      </div>
      <p class="meta" style="margin-top: 14px;">
        Sequence <strong>#{sequence}</strong> · Updated {html.escape(updated_iso)}
      </p>
    </section>

    <section class="card">
      <h2>Cryptographic Identity (Pin This Key)</h2>
      <p><strong>Curator Public Key (PKARR):</strong></p>
      <pre>{html.escape(pkarr_uri)}</pre>
      <p><strong>Signed <code>index_manifest.json</code> SHA-256:</strong></p>
      <pre>{html.escape(base_manifest_sha256)}</pre>
      <p><strong>Clickable <code>raivo://</code> Invite URI:</strong></p>
      <pre>{html.escape(invite_uri)}</pre>
    </section>

    <section class="card">
      <h2>Volunteer Hoster Quickstart</h2>
      <p>Mirror and seed this catalog automatically without downloading any files manually:</p>
      <pre>library-pin --curator {html.escape(pack_url)} --storage-budget 20G</pre>
    </section>

    <section class="card">
      <h2>Static Shard Endpoints</h2>
      <ul>
        <li><a href="{html.escape(manifest_url)}"><code>catalog/root_manifest.json</code></a> — Ed25519-signed root manifest</li>
        <li><a href="{html.escape(index_url)}"><code>catalog/index_manifest.json</code></a> — Tantivy virtual file table &amp; chunk SHA-256 hashes</li>
        <li><a href="{html.escape(pack_url)}"><code>catalog/starter-pack.json</code></a> — Shareable OPML-style Curator Pack</li>
        {torrent_link_html}
      </ul>
    </section>
  </main>
</body>
</html>
"""


def main() -> int:
    parser = argparse.ArgumentParser(description="Assemble static GitHub Pages bundle for Raivo Archive catalog.")
    parser.add_argument("--catalog-dir", type=Path, required=True, help="Compiled Tantivy shard dir (index_manifest.json + chunks/)")
    parser.add_argument("--root-manifest", type=Path, required=True, help="Signed root_manifest.json")
    parser.add_argument("--starter-pack", type=Path, required=True, help="Exported starter-pack.json")
    parser.add_argument("--invite-uri", type=str, required=True, help="Clickable raivo://subscribe?... URI")
    parser.add_argument("--summary-json", type=Path, required=True, help="build-starter-catalog summary JSON")
    parser.add_argument("--mirror-base-url", type=str, required=True, help="Public HTTPS base URL ending in /catalog")
    parser.add_argument("--out-site-dir", type=Path, required=True, help="Output directory for gh-pages root")
    args = parser.parse_args()

    out_site = args.out_site_dir
    if out_site.exists():
        shutil.rmtree(out_site)
    out_catalog = out_site / "catalog"
    out_catalog.mkdir(parents=True, exist_ok=True)

    # Disable Jekyll so GitHub Pages serves raw files and subdirectories untouched
    (out_site / ".nojekyll").write_text("", encoding="utf-8")

    # Copy static chunked shard + signed manifests
    shutil.copy2(args.root_manifest, out_catalog / "root_manifest.json")
    shutil.copy2(args.catalog_dir / "index_manifest.json", out_catalog / "index_manifest.json")
    shutil.copy2(args.starter_pack, out_catalog / "starter-pack.json")
    shutil.copytree(args.catalog_dir / "chunks", out_catalog / "chunks")

    torrent_src = args.catalog_dir / "shard.torrent"
    has_torrent = False
    if torrent_src.is_file():
        shutil.copy2(torrent_src, out_catalog / "shard.torrent")
        has_torrent = True

    root_data = json.loads(args.root_manifest.read_text(encoding="utf-8"))
    payload = root_data["payload"]
    idx_data = json.loads((args.catalog_dir / "index_manifest.json").read_text(encoding="utf-8"))
    stats = json.loads(args.summary_json.read_text(encoding="utf-8"))

    page_html = render_index_html(
        curator_name=payload["curator_name"],
        pkarr_uri=payload["curator_pubkey"],
        sequence=int(payload["sequence"]),
        base_manifest_sha256=payload["base_manifest_sha256"],
        invite_uri=args.invite_uri.strip(),
        mirror_base_url=args.mirror_base_url,
        stats=stats,
        chunk_count=int(idx_data.get("unique_chunks", 0)),
        total_index_bytes=int(idx_data.get("total_index_bytes", 0)),
        has_torrent=has_torrent,
        updated_iso=datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M UTC"),
    )
    (out_site / "index.html").write_text(page_html, encoding="utf-8")
    print(f"Assembled GitHub Pages static site in {out_site}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
