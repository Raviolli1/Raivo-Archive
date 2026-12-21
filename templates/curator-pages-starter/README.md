# Raivo Archive — Publish Your Own Curator Shard in 5 Minutes ($0/month)

Copy this folder into a brand-new GitHub repository (or any static web host) to publish your own cryptographically signed, multilingual, censorship-resistant Raivo Archive book shard with **zero servers, zero databases, and zero hosting cost**.

Every time you update your catalog CSV, JSON, Parquet, Calibre metadata, or `.torrent` list, Raivo compiles a `128 KiB` SHA-256 content-addressed Tantivy search shard, signs `root_manifest.json` with your Ed25519 key (automatically incrementing the anti-rollback `sequence` number), generates a 1-click `raivo://subscribe?...` invite link + `curator-pack.json`, and builds a zero-CDN static landing page (`index.html`).

---

## Option A — Publish Automatically with GitHub Pages ($0/month)

1. **Create a new GitHub repository** (e.g. `my-community-library`) and copy the contents of this `templates/curator-pages-starter/` directory into it:
   - `curator.toml`
   - `catalog-sources/books.sample.csv`
   - `.github/workflows/publish-my-shard.yml`
2. **Generate your curator signing keypair once** (either via **Raivo Archive → Sources → Publish a Shard** or via CLI):
   ```bash
   curator-cli keygen --label "my-community-library" --output curator.key.json
   ```
   > **Keep `curator.key.json` private and backed up!** Never commit it to Git. Anyone who pins your `pk:...` public key will reject manifests signed by any other key.
3. **Add the key as a GitHub Actions Secret**:
   - Open your repository **Settings → Secrets and variables → Actions → New repository secret**.
   - Name: `RAIVO_CURATOR_KEY_JSON`
   - Value: paste the full JSON contents of `curator.key.json`.
4. **Customize `curator.toml` and `catalog-sources/`**:
   - Edit `name`, `description`, and `maintainer` in `curator.toml`.
   - Replace or add `.csv`, `.tsv`, `.json`, `.ndjson`, `.parquet`, or magnet/swarm tracker files under `catalog-sources/` (and list them in `catalog_files`).
5. **Enable GitHub Pages**:
   - Push your commit to `main` (or trigger **Actions → Publish My Raivo Curator Shard → Run workflow**).
   - Once the workflow finishes, open **Settings → Pages → Source: Deploy from a branch → `gh-pages` / `(root)`**.
6. **Share your shard!**
   - Open `https://<your-username>.github.io/<your-repo>/` — visitors get a 1-click **Open in Raivo Archive** button (`raivo://subscribe?...`), your `curator-pack.json`, your pinned `pk:...` public key, and a copy-paste `library-pin` command for volunteer hosters.

---

## Option B — Publish Locally in 1 Command (Cloudflare Pages, Netlify Drop, IPFS, Tor Onion)

You do **not** need GitHub at all! Build your static site locally from any combination of a **Calibre library**, **local book folders**, **CSV/JSON/Parquet catalogs**, or **`.torrent` folders**:

```bash
curator-cli publish-shard \
  --name "Latin American Classics" \
  --description "Spanish & Portuguese open classics" \
  --books-dir "/path/to/Calibre Library" \
  --catalog-file "./catalog-sources/books.sample.csv" \
  --torrents-dir "./torrents" \
  --mirror-url "https://my-shard.pages.dev/catalog" \
  --key "./curator.key.json" \
  --output-dir "./site"
```

Then deploy the generated `./site` folder anywhere static files can live:
- **Netlify Drop**: drag-and-drop `./site` onto `https://app.netlify.com/drop` (zero account needed to test).
- **Cloudflare Pages**: `npx wrangler pages deploy ./site --project-name my-shard`.
- **IPFS**: `ipfs add -r ./site` (share the gateway URL or CID).
- **Tor Onion v3**: point `nginx` / `caddy` at `./site` behind a hidden service and pass `--mirror-url "http://<your-onion>.onion/catalog"`.

Re-running the exact same command later reuses `./curator.key.json` and automatically increments `sequence` (`#1 → #2 → #3`), so every subscribed Raivo Archive reader updates seamlessly without rollback warnings.

---

## Supported CSV / TSV / JSON Columns

All columns except `title` are optional and auto-normalized:

| Column | Aliases | Notes |
| --- | --- | --- |
| `title` | `book_title`, `name` | Required |
| `author` | `authors`, `creator` | Multiple authors supported |
| `year` | `pub_year`, `date` | 4-digit year (`1400–2100`) |
| `language` | `lang` | ISO 639-1/2 (`en`, `es`, `zh`, `ru`, `ar`, `ja`, …) |
| `format` | `ext`, `extension` | `epub`, `pdf`, `fb2`, `cbz`, `djvu`, `mobi`, `azw3`, `txt` |
| `isbn13` | `isbn`, `isbn-13` | Auto-converts ISBN-10 → ISBN-13 |
| `doi` | — | Strips `https://doi.org/` and `doi:` prefixes |
| `url` | `download_url`, `web_seed` | Direct HTTPS/HTTP WebSeed / open-access URL(s), separated by `\|` |
| `bt_v2` | `infohash_v2`, `btmh` | 64-hex BitTorrent v2 infohash |
| `bt_v1` | `infohash_v1`, `btih` | 40-hex BitTorrent v1 infohash |
| `magnet` | `magnet_uri` | Full `magnet:?xt=...` URI (auto-extracts infohashes, trackers & web seeds) |
| `filesize` | `size_bytes`, `size` | Bytes or human units (`1.5MB`, `850KB`) |
