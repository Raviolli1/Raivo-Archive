# Raivo Archive

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

**Raivo Archive** is a zero-chokepoint, local-first decentralized digital library and native reader built in Rust, C++ (`libtorrent-rasterbar` 2.0), DuckDB, Tantivy, and Tauri v2 + Svelte 5.

It is engineered from the ground up with **zero central servers, zero DNS dependency, and near-$0 ongoing operational cost**—allowing independent curators to publish cryptographically signed catalogs, volunteers to automatically balance swarm redundancy over anonymous transports, and everyday readers to search, download, read, and sync books to eReaders with one click.

---

### Wait — Can't I Just Drop `.torrent` Files into qBittorrent or rTorrent?

**Yes.** Raivo Archive uses standard **BitTorrent (`BEP 3` v1, `BEP 52` v2/hybrid, and Mainline DHT)**—not a closed network. The ecosystem splits into **two independent layers**:

| Layer | What It Does | How You Participate |
| :--- | :--- | :--- |
| **1. Seeding Bytes** *(Storage)* | Keeps book and archive pieces alive on BitTorrent so Raivo readers (including surgical piece slicers) can download them. | Drop `.torrent` files or magnets into **your existing seedbox** (`qBittorrent`, `rTorrent`, `Transmission`, `Deluge`) with **DHT enabled**, use the **Raivo desktop app** (automatic 10 GiB cache), *or* run the optional **`library-pin`** daemon for hands-free rarity balancing and a built-in I2P/VPN kill-switch. |
| **2. Indexing / Curating** *(Discovery)* | Makes the books inside those torrents **searchable** in Raivo Archive by mapping titles, authors, ISBNs, infohashes, and inner `.tar`/`.zip`/`.rpk` file tables. | Publish a signed **Curator Shard** (5-minute in-app studio, `curator-cli`, or `$0/mo` GitHub Pages template), announce torrents over **Nostr `NIP-35`**, or share a **Swarm Tracker** feed. |

> **The key distinction:** Seeding an already-indexed `.torrent` in qBittorrent/rTorrent with DHT enabled **already feeds bytes directly to Raivo Archive peers** with zero extra software. Conversely, seeding a `.torrent` that *no* Raivo curator shard, Nostr `NIP-35` feed, or imported tracker feed indexes keeps the swarm alive on BitTorrent, **but stays invisible in Raivo search** until someone indexes it. You can seed without curating, or curate without hosting payload bytes yourself.

---

**Pick your path:**
- [For Everyday Readers (No Technical Experience Needed)](#for-everyday-readers-no-technical-experience-needed) — install in 30 seconds, search, read offline, send to your eReader, and help keep books alive automatically.
- [For Volunteer Hosters & Seeders (`Library@Home`)](#for-volunteer-hosters--seeders-libraryhome) — seed today in **qBittorrent / rTorrent / Transmission**, or run the optional **`library-pin`** daemon for automated rarity balancing over I2P, WireGuard VPN, or SOCKS5.
- [Publish Your Own Curator Shard in 5 Minutes ($0/month)](#publish-your-own-curator-shard-in-5-minutes-0month) — make existing `.torrent` folders, Calibre libraries, CSV/Parquet dumps, or swarm trackers searchable inside Raivo Archive.
- [Core Features](#core-features) & [System Architecture](#system-architecture) — how zero-chokepoint search, storage, and governance work under the hood.
- [Building from Source](#building-from-source) & [Operator & Curator CLI Workflows](#operator--curator-cli-workflows) — compile locally or run offline curation, remote harvesting, and VLM-OCR pipelines.

---

## For Everyday Readers (No Technical Experience Needed)

You do **not** need a terminal, Docker, or any technical knowledge to use Raivo Archive or help strengthen the library.

### 1. Install & Update the App (Windows, macOS & Linux)
Open [GitHub Releases](https://github.com/Raviolli1/Raivo-Archive/releases) and download the installer for your operating system *(optional: verify any download against the unified `SHA256SUMS.txt` on the same release page)*:

- **Windows (x64 — `.msi`)**:
  1. Download **`Raivo.Archive_<version>_x64_en-US.msi`** and double-click to install.
  2. If Windows SmartScreen displays a warning for an unsigned open-source installer, click **More info → Run anyway**.
  3. Required WebView2 components are installed automatically if missing, `raivo://` invite links are registered automatically, and future `.msi` releases upgrade cleanly in place.
- **macOS (Apple Silicon & Intel — `.dmg`)**:
  1. Download **`Raivo.Archive_<version>_aarch64.dmg`** (Apple Silicon M1/M2/M3/M4/M5) or **`Raivo.Archive_<version>_x64.dmg`** (Intel Mac).
  2. Open the `.dmg` and drag **Raivo Archive** into **Applications** (all native libraries including `libtorrent-rasterbar` and OpenSSL are bundled inside—no Homebrew required).
  3. On first launch, because community builds are ad-hoc signed rather than Apple-notarized, allow it in **System Settings → Privacy & Security → Open Anyway** (or run `xattr -cr "/Applications/Raivo Archive.app"` once in Terminal).
- **Linux (x86_64 — Flatpak, AppImage & `.deb`)**:
  - **Flatpak (recommended — works on any distro)**:
    ```bash
    flatpak install --user Raivo.Archive_<version>_x86_64.flatpak
    flatpak run org.raivoarchive.reader
    ```
  - **AppImage (portable, no install required)**:
    ```bash
    chmod +x Raivo.Archive_<version>_amd64.AppImage
    ./Raivo.Archive_<version>_amd64.AppImage
    ```
  - **Debian / Ubuntu 24.04+ / Linux Mint 22+ (`.deb`)**:
    ```bash
    sudo apt install ./Raivo.Archive_<version>_amd64.deb
    ```
- **Stay Up to Date In-App**: Hover or click the **version badge** (`v0.16.3`) next to the Raivo Archive title (or open **Settings → App Version & Updates**) to check the latest GitHub Release. When a newer version is available, click **Download & Install**—on Windows and macOS Raivo Archive downloads your architecture-matched installer, verifies its SHA-256 hash against `SHA256SUMS.txt`, and launches the `.msi` or mounts the `.dmg` automatically (on Linux it opens the GitHub Release page directly; in **I2P SAM** mode clearnet update checks are blocked fail-closed).

### 2. Try It Right Away (Expanded Multi-Source Public-Domain & Open-Access Catalog)
When you open Raivo Archive for the first time, click **Connect Public-Domain Starter Catalog** in the **Discover** tab:
- This subscribes (opt-in, **1-click removable** anytime in **Sources**) to our cryptographically signed static shard hosted on GitHub Pages ([`https://raviolli1.github.io/Raivo-Archive/`](https://raviolli1.github.io/Raivo-Archive/)) indexing **105,500+ works** across five open ecosystems plus a **real day-one canonical `.rpk` solid pack**:
  - **Day-One Canonical `.rpk` Solid Pack** (30 classic public-domain novels packed with pinned Stage A `raivo-dict-en-prose-v1.zdict` for instant 1-piece `256 KiB` HTTP Range / BitTorrent v2 streaming and `.rbk` reading)
  - **Project Gutenberg** (~78,500 public-domain EPUBs)
  - **Internet Archive Public-Domain Swarms** (~14,000 most-downloaded non-Gutenberg works carrying **live BitTorrent `btih` infohashes** + WebSeed fallbacks)
  - **OAPEN Library** (~9,650 peer-reviewed open-access academic books with ISBNs, DOIs, and direct PDF/EPUB bitstreams)
  - **arXiv STEM** (~3,300 curated open-access STEM PDFs)
  - **Standard Ebooks** (typeset public-domain EPUBs)
- Every search verifies the curator's Ed25519 signature (`pk:u1cpjn9r74oij38hfxq4jgqq8t6uumfmnp1qunrcormpax7imw5o`) and fetches only the needed `128 KiB` SHA-256-verified index chunks—cached permanently on disk so repeat searches work offline.
- When you click **1-Click Download**, Raivo resolves the fastest source (live BitTorrent swarm or direct open-access mirror) and **automatically promotes every downloaded book into a live Hot BitTorrent v2 swarm** for everyone else.
- Completely offline? Click **Load Offline 3-Book Demo** instead to test local federated search, Web-of-Trust recommendations, reading, and KOReader Wi-Fi Sync with zero internet access.

### 3. Connect External OPDS Libraries, Nostr Feeds, Swarm Trackers & Curators (`Sources` Tab)
Because Raivo Archive has **no central website to take down**, it unites **signed Raivo Curators**, **OPDS 1.2 / 2.0 digital libraries**, **Nostr relays (Community Directory + NIP-35 Torrent Feeds)**, and **third-party Swarm Tracker / Magnet Feeds** in one search bar:

- **Swarm Tracker / Magnet Feed Importer (JSON, NDJSON, CSV/TSV, Magnets)**: Open **Sources → Import Swarm Tracker / Magnet Feed** to paste any external torrent/swarm tracker URL (such as **ATor** JSON exports or Tor `.onion` feeds over SOCKS5), upload a local `.json`/`.csv`/`.txt` export, or paste raw magnet links/infohashes. Filter to endangered swarms (e.g., `Max Seeders: 3`), preview swarm health and total size, then click **Import to Discover Search** (compiles a local searchable shard with live `v1`/`v2` infohashes and trackers for 1-click download & Hot v2 promotion), **Download `.torrent` Pack (`.zip`)** for 10-second drag-and-drop into any seedbox WebUI, or **Export `library-pin` Catalog (`.json`)** for headless volunteer seeding.
- **Nostr Community Directory (`NIP-78`) & NIP-35 Torrent Feeds (`kind: 2003`)**: Open **Sources → Nostr Community Directory & NIP-35 Torrent Feeds** to connect public, self-hosted, or Tor `.onion` Nostr relays (`wss://` / `ws://`) with 1-click presets (**Ditto Search Relay** with live NIP-50 full-text search, **`nos.lol`**, **Primal Public Relay**, and **Snort Relay**):
  - Click **Browse Community Directory** to discover community-announced Raivo Curators (`kind: 30078`) with zero central server—every event is verified with **BIP-340 Schnorr signatures**, corroborated by distinct Nostr publisher keys, and reviewed in the confirmation modal before subscribing.
  - Click **Publish to Nostr** on any subscribed curator to share it to the decentralized directory, or click **Share NIP-35** on any Hot v2 book in your **Library** to announce it as a signed NIP-35 torrent event.
  - Matching NIP-35 book torrents merge automatically into Discover book cards (carrying their BitTorrent infohashes and trackers) and promote into your local Hot BitTorrent v2 swarm upon download.
- **External OPDS 1.2 / 2.0 Libraries (1-Click Presets + Self-Hosted Servers)**: Open **Sources → External OPDS 1.2 / 2.0 Libraries** to connect **ManyBooks Public Domain**, **Project Gutenberg Live OPDS**, **Open Library (OPDS 2.0)**, **Standard Ebooks (Patrons Basic Auth)**, or any personal **Calibre-Web**, **Kavita**, **Komga**, university repository, or Tor `.onion` OPDS feed. Raivo auto-discovers OpenSearch and RFC 6570 search templates, keeps optional Basic Auth credentials strictly local, and merges matching books into **unified multi-source work cards** with clickable mirror chips and automatic fallback downloads.
- **1-Click `raivo://` Invite Links**: Whenever a community posts a `raivo://subscribe?...` or `raivo://pack?...` link on a website, forum, blog, or chat, just **click the link** (the Windows `.msi` installer registers `raivo://` automatically) or paste it into **Sources → Add Curator by Invite Link or Pack** and click **Preview & Subscribe**.
- **OPML-Style Curator Packs (`.json` or URL)**: Paste a community Curator Pack URL (such as [`https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json`](https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json)) or click **Import Pack (.json)** to subscribe to an entire bundle of vetted curators at once (with checkboxes so you choose which ones to follow).
- **Web-of-Trust In-App Discovery**: Once you follow even *one* curator, open the **Sources** tab and check **Recommended by Your Curators**. Sibling curators cryptographically vouched for inside your curators' signed manifests appear automatically with a **1-Click Subscribe** button.
- **Sync & Share**: Click **Sync Curators** anytime to pull newly signed weekly catalog updates, or click **Copy Invite Link** / **Export My Pack (.json)** to share your curator list with friends.

> **Note:** Manual raw `pk:` / `M-of-N` quorum entry remains available under **Sources → Advanced** for power users.

### 4. Search, Inspect Editions, Download & Read Offline
1. Open the **Discover** tab and type in the search bar (or press `/` anywhere in the app). Narrow and sort results by **Format**, **Language** (via dynamic native-script pills), **Years**, **Sort** (`Relevance`, `Newest Year`, `Oldest Year`, `Smallest File`, `Largest File`, `Most Popular`), **Source**, **STEM / Vector PDF**, or expand **More Filters** for exact **ISBN-13**, **DOI**, **File Size (MB)** bounds, and **P2P Swarms Only**, with removable active filter chips and full multi-page **Pagination** (`20` / `40` / `80` per page).
2. Click any book title or **Details** to open the **Work Detail Drawer**, featuring a deterministic archival cover card, complete bibliographic metadata, live swarm / container-slice details, copyable cryptographic IDs (`ISBN-13`, `DOI`, `SHA-256`, `MD5`, `BT v2`, `BT v1`, and synthesized **BitTorrent Magnet URI**), and **all available editions & mirrors side-by-side** with individual 1-click downloads.
3. Click **1-Click Download** (or pick any mirror) to cascade automatically across **Local Cache → Hot BT v2 → Cold Legacy v1 Slice (including 1-piece `.rpk` Range / P2P streaming) → Legacy BT v1 Swarm → Open-Access / OPDS Mirrors**, auto-fetching pinned codecs when needed and promoting every downloaded book into your local rolling Hot v2 seeder. Monitor active downloads, peers, upload/download rates, and piece progress in the live **Download Queue** with per-job **Pause / Resume / Cancel / Clear** controls.
4. Read right inside the app across canonical and international formats—or **drag and drop** / **double-click** any `.rbk`, `.rpk`, `.epub`, `.pdf`, `.fb2`, `.cbz`, `.zdict`, or `.rnlm` file directly from your OS file manager to open, browse, or install it immediately:
   - **Canonical Books & Solid Packs (`.rbk`/`.rbook`, `.rpk`)**: Instant local or 1-piece remote reading, **offline KaTeX typesetting** for LaTeX & Typst STEM formulas (zero network calls), 1-click **on-demand Tier 2 figure** and **Tier 3 low-OCR scan facsimile** hydration, and on-the-fly **EPUB 3.3 / HTML5** export.
   - **Reflowable Books (`EPUB`, `FB2`, `FB2.ZIP` with legacy Windows-1251 Cyrillic support, `TXT`)**: Table-of-contents drawer, **Light Paper / Warm Sepia / Night Ink** themes, custom **font family, line height, margins, and two-page spread**, keyboard shortcuts, **offline SpeechSynthesis read-aloud (TTS)**, inline illustrations, persisted bookmarks, **in-book full-text search (`Ctrl/Cmd+F`)** with diacritic-insensitive matching, and **4-color passage highlights & notes** exportable as **Markdown (`.md`)** or **JSON (`.json`)**.
   - **PDF (`PDF`)**: Bundled lazy-loaded offline `pdfjs-dist` canvas renderer with selectable **TextLayer full-text search**, **page-anchored highlights & notes**, zoom, and saved page position.
   - **Comics, Manga & Scanned Archives (`CBZ`)**: Natural numeric page sorting, zoom/fit modes, page prefetching, and saved page bookmarks.
   - **External Formats (`DJVU`, `MOBI`, `AZW3`, `CBR`)**: 1-click **Open in System Reader** (SumatraPDF, Calibre, Okular, Evince, Preview) or direct **Send to KOReader / eReader** over Wi-Fi Sync with proper OPDS MIME types.
5. Open the **Library** tab to browse your downloaded books with live **reading-progress bars**, **note count badges**, **custom shelves, tags, reading statuses** (`unread` / `reading` / `finished` / `want_to_read`), a **book metadata editor**, and **batch shelf assignment**:
   - Click **Pin** on favorites so they are never evicted when your cache fills up.
   - Click **System Reader** on any book to launch it in your preferred OS viewer, or **Share NIP-35** on any Hot v2 book to announce it to your connected Nostr relays.
   - Use **Import Local Book** (or drag and drop onto the window) for individual files, or **Calibre (`metadata.db` + folder) bulk import** to bring in an entire collection with authors, series, and tags intact.
   - Back up and sync reading state across devices via plain or **encrypted `.json` export/import** (stripping OPDS passwords automatically) or encrypted **Nostr `NIP-78` (`kind: 30078`)** sync in **Settings**.

### 5. Send Books to Your eReader (KOReader, Kindle, Kobo, or Phone)
No USB cables or cloud accounts needed—Raivo Archive includes a local Wi-Fi shelf that stays strictly inside your home network.

1. Make sure your computer and your eReader/phone are on the **same Wi-Fi network**.
2. Click **Send to eReader** in the top-right corner and start local Wi-Fi Sync.
3. Connect from your device:
   - **KOReader / Moon+ Reader / PocketBook**: Open **Search → OPDS catalog → Add catalog** on your eReader and enter the **OPDS Catalog URL** displayed in the window (along with the 6-digit PIN if enabled). Canonical `.rbk` books are synthesized **on the fly into EPUB 3.3 / HTML5** (with raw `.rbk` also available).
   - **Kindle / Kobo / Phone**: Scan the on-screen **QR code** or open the **Browser Shelf** URL in your eReader's web browser, then tap any book to download it straight onto your device.

### 6. Customize Storage, Updates & How You Contribute Back
Simply keeping Raivo Archive open helps keep popular books fast and available for everyone else:
- By default, every book you read is gently shared back to the peer-to-peer swarm within a polite **10 GiB rolling cache** and a **256 KiB/s upload cap** so it never clogs your home internet or fills your drive.
- Open the **Settings** tab at any time to customize storage, seeding, privacy, and updates:
  - **Choose where books are saved**: Under **Downloaded Books Storage Location**, click **Browse…** to pick any local folder, external drive, or synced directory, optionally check **Move existing downloaded books** to migrate your library and re-attach Hot v2 seeds automatically (including across drives), click **Open Folder** to view your books in Explorer/Finder, or **Reset to Default** anytime.
  - **Give more (or less) space**: Drag **Rolling Cache Budget** anywhere from `1 GiB` to `200 GiB`.
  - **Control bandwidth**: Set **Upload Rate Limit** (`0` = unlimited) or uncheck **Auto-seed cached Hot v2 books in background** when on a metered/mobile connection.
  - **Connect your Seedbox with zero SSH**: Under **Zero-SSH Seedbox Mode**, plug in your existing **qBittorrent WebUI** or **Transmission RPC** URL + login, set a disk budget (e.g., `500 GiB`), and click **Push to Seedbox** (tagged `raivo-archive` with live ratio & swarm stats right inside Raivo)—or click **Download `.torrent` Pack (`.zip`)** to drag-and-drop into any seedbox WebUI in 10 seconds.
  - **Shrink the swarm organically (opt-in)**: Enable **Canonicalize reflowable downloads to `.rbk` on promote** (`canonicalize_on_promote`) to transcode downloaded `EPUB`/`FB2`/`TXT`/`MD` books into compact `.rbk` files before seeding them to the Hot v2 swarm.
  - **Use a VPN, Tor, or I2P**: Under **Swarm Privacy Transport**, switch from Direct Clearnet to **I2P SAM v3 Bridge**, **SOCKS5 Proxy**, or **WireGuard / VPN Interface Bind**, then click **Apply Seeding & Privacy Policy**.
- **Other non-technical ways to help**: Share `raivo://` invite links or exported Curator Packs with friends, seed your favorite public-domain or open-access books by importing and pinning them, or report bugs and usability issues on [GitHub Issues](https://github.com/Raviolli1/Raivo-Archive/issues).

---

## For Volunteer Hosters & Seeders (`Library@Home`)

Everyday readers keep popular books alive; **volunteer hosters protect the rare, long-tail, and endangered books** so no part of the archive ever goes extinct.

### Have a Seedbox? Help in 2 Minutes

You do **not** need SSH, Docker, root access, I2P, or a second BitTorrent daemon. Pick whichever of these two goals matches what you have:

1. **You have spare space and want to help keep existing Raivo swarms alive *(Seeding only)*:**
   - **Fastest (1 click):** Open the Raivo desktop app → **Settings → Zero-SSH Seedbox Mode**, connect your **qBittorrent WebUI** or **Transmission RPC** login (or click **Download `.torrent` Pack (`.zip`)**), pick a disk budget, and push the rarest swarms tagged `raivo-archive`.
   - **Manual:** Load `.torrent` files or magnets from any Raivo curator (e.g., the [Starter Catalog](https://raviolli1.github.io/Raivo-Archive/)) or swarm tracker feed straight into **qBittorrent / rTorrent / Transmission / Deluge** with **DHT enabled** — **done.** Your seedbox immediately feeds pieces directly to Raivo readers.
2. **You already host a pile of `.torrent` files and want Raivo users to find them *(Making them searchable)*:**
   - **Seeding alone keeps those torrents alive on BitTorrent, but they stay invisible in Raivo Search until a catalog indexes them** (mapping book titles, authors, ISBNs, infohashes, and any inner `.tar`/`.zip`/`.rpk` file tables).
   - Keep your files seeding right where they are, then open the Raivo desktop app → **Sources → Publish a Shard** and point it at your `.torrent` folder to publish a signed **Curator Shard** in 5 minutes (see [Publish Your Own Curator Shard in 5 Minutes](#publish-your-own-curator-shard-in-5-minutes-0month))—or announce individual books over **Nostr `NIP-35`** (**Share NIP-35** in your Library) or import a **Swarm Tracker** feed. Raivo readers will immediately discover and download directly from the swarms your seedbox is already seeding, without moving a single payload byte.

| Your Environment | Recommended Path | Requirements |
| :--- | :--- | :--- |
| **Any seedbox already running `qBittorrent` / `rTorrent` / `Transmission` / `Deluge`** *(shared or dedicated)* | **[Option A — Zero-SSH Seedbox Mode](#option-a-zero-ssh-seedbox-mode-seed-with-your-existing-seedbox-qbittorrent--rtorrent--transmission--deluge)** *(or headless `library-pin --qbittorrent-url` / `--watch-dir`)* | Zero SSH, Docker, or root access—connect **qBittorrent WebUI / Transmission RPC** directly in the Raivo desktop app (or download a 1-click `.torrent` `.zip` pack). Reuses your existing open ports, web UI, disk quotas, and files. |
| **Desktop / laptop** *(Windows, macOS, Linux)* | **[Raivo Archive desktop app](#for-everyday-readers-no-technical-experience-needed)** or **Option A** | Prebuilt installers on [GitHub Releases](https://github.com/Raviolli1/Raivo-Archive/releases); seeds cached books automatically. |
| **Linux VPS, Raspberry Pi / ARM64, or non-root shell box** | **[Option B — Prebuilt Portable Linux Binary](#option-b-prebuilt-portable-linux-binary-x86_64--aarch64-no-sudo-docker-or-rust-required)** (`library-pin`) | Download `library-pin_<ver>_linux_x86_64.tar.gz` or `aarch64.tar.gz` from [GitHub Releases](https://github.com/Raviolli1/Raivo-Archive/releases). Bundles `libtorrent-rasterbar` in `./lib/`—**zero `sudo`, Docker, or Rust required**. |
| **Docker host / VPS / Unraid / TrueNAS / Synology NAS** | **[Option C — Prebuilt Docker Image (`ghcr.io`) & Seedbox/VPN Compose](#option-c-prebuilt-docker-image-ghcrio--clearnet-seedbox-vpn-or-i2p-compose)** | Pulls prebuilt multi-arch `ghcr.io/raviolli1/library-pin:latest` (`linux/amd64` + `linux/arm64`)—**zero Rust compilation**, works on low-RAM boxes with built-in `:8787` status Web UI. |

### Option A (Zero-SSH Seedbox Mode): Seed with Your Existing Seedbox (`qBittorrent` / `rTorrent` / `Transmission` / `Deluge`)
Already run a seedbox or BitTorrent client with pre-configured open incoming ports, disk quotas, a web UI, and/or existing book torrents? **Keep using it**—you can supply bytes to Raivo Archive readers immediately with **zero SSH, zero Docker, zero root, and zero second BitTorrent daemon**:

#### Fastest Way — Directly Inside the Raivo Desktop App (`Settings → Zero-SSH Seedbox Mode`)
1. **Connect via Web API (qBittorrent WebUI v2 or Transmission RPC)**:
   - Open **Settings → Zero-SSH Seedbox Mode** in the Raivo desktop app.
   - Enter your seedbox **WebUI URL**, **username**, and **password** (stored strictly locally with `0600` permissions—never exported in backups or Nostr sync), pick a **Disk Budget** (e.g., `500 GiB`), and click **Save & Test Connection**.
   - Choose your sources (**Subscribed Curators**, **Local Library Hot BT v2 books**, and/or any **Swarm Tracker URL / JSON / CSV / Magnet feed**), click **Preview Rarest Swarms** to inspect the lowest-seeder swarms that fit inside your remaining budget (automatically skipping hashes already on your seedbox), and click **Push to Seedbox**.
   - Raivo uploads `.torrent` files (or magnet URIs) tagged **`raivo-archive`** straight into your seedbox and displays a live green connection badge, active Raivo swarm count, total uploaded bytes, live upload speed, and **upload ratio** right inside Raivo.
2. **Or 1-Click "Download `.torrent` Pack (`.zip`)" (works with rTorrent, Deluge, Flood, or any client)**:
   - No API login needed—click **Download `.torrent` Pack (`.zip`)** in **Settings → Zero-SSH Seedbox Mode** or directly inside **Sources → Import Swarm Tracker / Magnet Feed**.
   - Raivo packages `torrents/*.torrent`, `magnets.txt`, `seedbox_manifest.json`, and 10-second `README_SEEDBOX.txt` instructions into a single `.zip` you can unzip and drag-and-drop straight into qBittorrent / Flood / Deluge WebUI.

#### Manual / Bring-Your-Own-Torrents Tips
1. **Enable Mainline DHT** (and PEX if allowed). Raivo Archive discovers peers over Mainline DHT (plus any public trackers present in the `.torrent` or magnet URI).
2. **Drop in indexed `.torrent` files or magnets**:
   - **Already-indexed community & archival swarms**: Any `.torrent` whose infohash is listed in a Raivo Curator shard (such as the Starter Catalog's Internet Archive swarms, `shard.torrent`, or `catalog/packs/*.torrent`), a Nostr `NIP-35` feed, or a Swarm Tracker export (e.g., ATor) immediately serves Raivo readers—including multi-GB legacy `.tar`/`.zip` v1 containers (Raivo's surgical piece slicer pulls just the 1–2 pieces of a single book straight from your seedbox).
   - **Individual books from the Raivo app**: Click **Details** on any book in Raivo Archive to copy its `BT v2` / `BT v1` infohash or synthesized **BitTorrent Magnet URI** and paste it straight into your seedbox.
3. **Check BitTorrent version & transport matching**:
   - **BitTorrent v1 (`BEP 3`)** swarms (legacy book torrents and `.tar`/`.zip` containers) work in **any** standard client (`qBittorrent`, `rTorrent`, `Transmission`, `Deluge`).
   - **BitTorrent v2 / hybrid (`BEP 52`)** swarms (Raivo Hot v2 books, `.rpk` solid packs, and `shard.torrent` search shards) require a `BEP 52`-capable client—such as **qBittorrent 4.4+ (`libtorrent 2.0`)** or **Transmission 4+**.
   - **Network matching**: Clearnet and VPN-backed seedboxes serve clearnet, WireGuard, and SOCKS5 Raivo peers; **I2P-only** Raivo peers (`--transport i2p`) exchange pieces strictly with other I2P peers (e.g., **qBittorrent 4.6+ with I2P SAM enabled**, or `library-pin --transport i2p`).
4. **Already seeding book torrents that aren't indexed by any Raivo curator yet?** Keep them right where they are—point **Sources → Publish a Shard**, `curator-cli publish-shard --torrents-dir ./torrents`, or `container-indexer index` / `harvest` (for multi-file `.tar`/`.zip` archives) at your `.torrent` directory to make your existing seedbox searchable in Raivo without moving a single payload byte.

---

### Automated 24/7 Seeding with `library-pin` (Standalone Daemon *or* External Seedbox Controller)

`library-pin` gives you **set-and-forget automated stewardship**—and works in **two ways**:
- **Drive your existing seedbox client (zero duplicate `libtorrent` instance!):** Pass **`--qbittorrent-url <url>`** (pushes tagged `raivo-archive` torrents directly via qBittorrent WebUI API v2, skips hashes you already seed, streams live upload bytes & ratio to `:8787`, and deletes surplus tagged swarms when reclaiming budget) or **`--watch-dir <dir>`** (atomically drops `.torrent` / `.magnet` files into rTorrent / Flood / Deluge / Transmission watch folders and cleans up evicted drop files).
- **Or run standalone** on a VPS, NAS, or home server without an existing BitTorrent client using its embedded privacy-hardened `libtorrent-rasterbar` engine:
  - **Zero-file curator onboarding (`--curator`)**: Pass any `raivo://subscribe?...` invite link, `pk:...` key, or Curator Pack URL once—`library-pin` automatically tracks cryptographically signed manifest updates over Mainline DHT (`BEP 44`), Nostr relays, and mirrors, caches verified manifests locally, and rejects rollbacks automatically.
  - **Direct Swarm Tracker Rescuing (`--swarm-tracker`)**: Point `library-pin` at any external swarm tracker feed (JSON, NDJSON, CSV/TSV, or plain magnet/infohash list—local file or HTTP/HTTPS/Tor `.onion` URL) with `--tracker-max-seeders 3 --tracker-max-shard-size 50GB` to automatically rescue endangered legacy swarms within your disk budget.
  - **Hard disk cap**: Give it `100GB`, `500GB`, or `4TB`—it never exceeds your budget.
  - **Automatic rarity balancing**: Inspects swarm health (`BEP 33` DHT scrapes in standalone mode, or tracker/seedbox seed counts in external mode), prioritizes under-replicated shards (`< 10` seeders by default) using anti-stampede randomized weighting, and evicts well-replicated surplus shards (`> 25` seeders) to rescue endangered ones.
  - **Fail-closed kill-switch**: In standalone `i2p`, `socks5`, and `wireguard` modes, `library-pin` refuses to start if the anonymous transport is down and immediately pauses `libtorrent` if the tunnel drops while running—never falling back to your home IP.
  - **Built-in read-only Web UI (`--web-ui 127.0.0.1:8787`)**: Lightweight zero-CDN status dashboard (`/`) + JSON API (`/api/status`) + health probe (`/healthz`) displaying a live health badge, rare swarms rescued, disk budget bar, connected peers, live speeds, and per-shard upload ratios.

#### Important: Choosing `--transport` (Standalone Embedded Engine Only)
When driving an external seedbox (`--qbittorrent-url` or `--watch-dir`), `library-pin` does not start an embedded BitTorrent engine and automatically uses `clearnet` for manifest/tracker HTTP fetches (still honoring `--manifest-proxy` or explicit `--transport socks5`). When running the **standalone embedded `libtorrent` engine**, the bare CLI defaults to **`--transport i2p`** as a fail-closed safety default—which **hard-disables clearnet Mainline DHT and mixed peers**. Because legacy book archive swarms live on **clearnet BitTorrent**, an I2P-only node cannot reach clearnet peers. (`deploy/docker-compose.seedbox.yml` and `deploy/docker-compose.library-pin.yml` default `LIBRARY_PIN_TRANSPORT` to `clearnet`.) Pick the transport that matches your host:

| `--transport` Flag | Connects to Clearnet BitTorrent Swarms & Mainline DHT? | Best For |
| :--- | :--- | :--- |
| **`clearnet`** *(Docker Compose default)* | **Yes** (direct Mainline DHT + public trackers) | **Rented VPS / dedicated seedbox** (where your home IP isn't involved, so you don't need `wg0` or `i2pd`), Gluetun VPN sidecars, or institutional mirrors. |
| **`wireguard`** | **Yes** (bound to your VPN interface `wg0`, fail-closed kill-switch) | **Home server / NAS / self-managed VPS** behind a WireGuard VPN that wants to seed or rescue **clearnet** legacy swarms safely. |
| **`socks5`** | **Via VPN SOCKS5 proxy** (fail-closed) | Hosts using a **VPN provider's SOCKS5 proxy** *(note: Tor SOCKS5 `127.0.0.1:9050` does not carry UDP Mainline DHT—use Tor via `--manifest-proxy` for `.onion`/HTTP feed fetches, not bulk seeding)*. |
| **`i2p`** *(standalone bare CLI default)* | **No** (strictly I2P-only; clearnet DHT & mixed peers hard-disabled) | **I2P-only swarms** where both seeders and readers run I2P SAM. **Will NOT connect to clearnet legacy book swarms.** |

#### Where Do I Get a Real Starting Point? (3 Concrete Inputs)
You don't need to hunt down a mysterious `pk:...` key to start seeding—pick whichever of these three real inputs fits what you already have:

1. **Start immediately with the live Public-Domain Starter Pack (`--curator` / `LIBRARY_PIN_CURATOR`)**:
   - Copy-paste this real, cryptographically signed Curator Pack URL (verified against `pk:u1cpjn9r74oij38hfxq4jgqq8t6uumfmnp1qunrcormpax7imw5o`):
     ```text
     https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json
     ```
   - Want more community curators later? Open the Raivo desktop app → **Sources → Nostr Community Directory (`Browse Community Directory`)** or **Recommended by Your Curators**, then click **Copy Invite Link** on any curator to get its `raivo://subscribe?...` URI (or grab it from any curator's landing page, such as [`https://raviolli1.github.io/Raivo-Archive/`](https://raviolli1.github.io/Raivo-Archive/)).
2. **Seed `.torrent` files you already have on disk (`--catalog` / `LIBRARY_PIN_CATALOG`)**:
   - **On a shared seedbox (Option A)**: Just drop your `.torrent` files into qBittorrent / rTorrent with DHT enabled. *(If no Raivo shard indexes them yet, run **Sources → Publish a Shard** or `curator-cli publish-shard --torrents-dir /path/to/torrents` to make them searchable.)*
   - **With `library-pin` (Options B / C)**: Point `--catalog /path/to/your_torrents/` (or in Docker, copy `*.torrent` files into `deploy/config/torrents/` and set `LIBRARY_PIN_CATALOG=/config/torrents`)—`library-pin` scans every `.torrent` file in the directory automatically and balances them inside your `--disk-budget`.
3. **Rescue endangered swarms from a Swarm Tracker or magnet list (`--swarm-tracker` / `LIBRARY_PIN_SWARM_TRACKER`)**:
   - Pass a community swarm tracker URL or downloaded JSON/NDJSON/CSV export (for example, exports from community trackers such as [ATor](https://project-elyx.github.io/ATor/)), **or** any plain-text file containing one `magnet:?xt=...` URI or 40/64-char infohash per line.
   - Prefer a visual filter? In the Raivo desktop app, open **Sources → Import Swarm Tracker / Magnet Feed**, filter by `Max Seeders` / keyword / size, and click **Download `.torrent` Pack (`.zip`)** or **Export `library-pin` Catalog (`.json`)**.

### Option B (Prebuilt Portable Linux Binary — `x86_64` & `aarch64`, No `sudo`, Docker, or Rust Required)
Download the prebuilt tarball for your CPU from [GitHub Releases](https://github.com/Raviolli1/Raivo-Archive/releases) (`library-pin_<version>_linux_x86_64.tar.gz` or `library-pin_<version>_linux_aarch64.tar.gz`). Each tarball bundles `libtorrent-rasterbar` inside `./lib/` with `$ORIGIN/lib` `RPATH`, so it runs directly on Ubuntu/Debian VPS hosts, Raspberry Pi / ARM64 servers, and non-root seedbox shells with **zero `sudo` and zero Rust compilation**:

```bash
# 1. Unpack the prebuilt tarball (replace <version> and x86_64/aarch64)
tar -xzf library-pin_<version>_linux_x86_64.tar.gz
cd library-pin_<version>_linux_x86_64

# 2a. Drive your existing qBittorrent seedbox (ZERO duplicate BitTorrent engine + live :8787 status UI):
./library-pin \
  --disk-budget 500GB \
  --qbittorrent-url "https://seedbox.example.com/qbittorrent" \
  --qbittorrent-user "admin" \
  --qbittorrent-pass "your-password" \
  --qbittorrent-tag "raivo-archive" \
  --curator "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json" \
  --web-ui 127.0.0.1:8787

# 2b. Or drop .torrent / .magnet files into an existing client's watch folder (rTorrent / Flood / Deluge):
./library-pin \
  --disk-budget 500GB \
  --watch-dir ~/watch \
  --curator "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json" \
  --web-ui 127.0.0.1:8787

# 2c. Standalone rented VPS / dedicated seedbox (embedded libtorrent on clearnet + :8787 status UI):
./library-pin \
  --disk-budget 500GB \
  --transport clearnet \
  --curator "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json" \
  --storage-dir ~/.local/share/library-pin \
  --upload-limit-kbps 2048 \
  --web-ui 127.0.0.1:8787

# 2d. Home server behind WireGuard VPN (`wg0`) — verify kill-switch first with --probe-only:
./library-pin --transport wireguard --wg-interface wg0 --probe-only
./library-pin \
  --disk-budget 500GB \
  --transport wireguard --wg-interface wg0 \
  --curator "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json" \
  --storage-dir /var/lib/library-pin \
  --web-ui 127.0.0.1:8787
```

Using a **VPN provider's SOCKS5 proxy** instead of WireGuard? Swap `--transport wireguard --wg-interface wg0` for `--transport socks5 --socks5-proxy <vpn-socks5-host>:<port>` (add `--socks5-user` / `--socks5-pass` if required). To keep manifest/tracker HTTP or `.onion` lookups anonymous separately from BitTorrent traffic, pass `--manifest-proxy 127.0.0.1:9050` (Tor `SOCKS5h`). *(Want to compile from source instead? Install `libtorrent-rasterbar-dev` and run `cargo build --release --bin library-pin`.)*

### Option C (Prebuilt Docker Image `ghcr.io` & Clearnet / Seedbox / VPN / I2P Compose)
For **VPS, Unraid, TrueNAS, Synology NAS, or Raspberry Pi / ARM64 Docker hosts**. Official releases publish a prebuilt multi-arch image (`linux/amd64` + `linux/arm64`) to **`ghcr.io/raviolli1/library-pin:latest`**—**no Rust compilation and no 4 GB build RAM required**:

- **[`deploy/docker-compose.seedbox.yml`](deploy/docker-compose.seedbox.yml)** *(recommended for VPS / NAS / Unraid / TrueNAS / Gluetun VPN)*: Zero-I2P clearnet/seedbox preset defaulting to the live signed Public-Domain Starter Pack and `:8787` read-only status UI, with drop-in env vars for standalone clearnet, **driving an existing qBittorrent container**, **dropping into a watch folder**, or routing through **Gluetun / VPN SOCKS5**.
- **[`deploy/docker-compose.library-pin.yml`](deploy/docker-compose.library-pin.yml)**: Full stack supporting clearnet, SOCKS5, external qBittorrent / watch-dir, and optional isolated I2P via `--profile i2p`.

```bash
# 1. Grab the single zero-build seedbox compose file (no git clone needed!)
curl -fsSLO https://raw.githubusercontent.com/Raviolli1/Raivo-Archive/main/deploy/docker-compose.seedbox.yml

# 2a. Standalone Clearnet VPS / NAS (works immediately with the live Public-Domain Starter Pack + :8787 Web UI):
LIBRARY_PIN_DISK_BUDGET=500GB \
  docker compose -f docker-compose.seedbox.yml up -d

# 2b. Drive an existing qBittorrent container / seedbox (ZERO duplicate BitTorrent engine!):
LIBRARY_PIN_DISK_BUDGET=500GB \
LIBRARY_PIN_QBITTORRENT_URL="https://seedbox.example.com/qbittorrent" \
LIBRARY_PIN_QBITTORRENT_USER="admin" \
LIBRARY_PIN_QBITTORRENT_PASS="your-password" \
  docker compose -f docker-compose.seedbox.yml up -d

# 2c. Drop .torrent / .magnet files into an existing watch folder (rTorrent / Flood / Deluge / Transmission):
LIBRARY_PIN_DISK_BUDGET=500GB \
LIBRARY_PIN_WATCH_DIR=/watch \
  docker compose -f docker-compose.seedbox.yml up -d

# 2d. VPN SOCKS5 mode (or attach to a Gluetun container via `network_mode: "service:gluetun"`):
LIBRARY_PIN_TRANSPORT=socks5 LIBRARY_PIN_SOCKS5_PROXY=vpn-socks5.example:1080 \
LIBRARY_PIN_DISK_BUDGET=500GB \
  docker compose -f docker-compose.seedbox.yml up -d

# 2e. Isolated I2P-only mode (uses docker-compose.library-pin.yml with optional i2pd sidecar):
LIBRARY_PIN_TRANSPORT=i2p LIBRARY_PIN_DISK_BUDGET=500GB \
LIBRARY_PIN_CATALOG=/config/i2p_torrents \
  docker compose -f deploy/docker-compose.library-pin.yml --profile i2p up -d

# 3. Inspect live logs or open http://127.0.0.1:8787/
docker compose -f docker-compose.seedbox.yml logs -f library-pin
```

To change your disk budget or bandwidth caps later, update `LIBRARY_PIN_DISK_BUDGET` (e.g. `2TB`) or `LIBRARY_PIN_UPLOAD_LIMIT_KBPS` and re-run `docker compose -f docker-compose.seedbox.yml up -d`. Pinned shards, verified manifests, and anti-rollback watermarks persist safely in the Docker volume.

#### Live Web Status Dashboard (`--web-ui`), JSON API & `pin_state.json`
Pass `--web-ui 127.0.0.1:8787` (enabled by default in Docker Compose and bound strictly to `127.0.0.1:8787` on the host; set `LIBRARY_PIN_WEB_UI=""` to disable) to launch `library-pin`'s lightweight, read-only status dashboard:
- **`http://127.0.0.1:8787/`**: Zero-CDN live dashboard auto-refreshing every 3 seconds with a green/red transport health badge, count of endangered/rare swarms you are keeping alive, overall upload ratio, live up/down transfer speed, disk budget bar, and filterable per-shard table.
- **`http://127.0.0.1:8787/api/status`**: Live JSON telemetry (for Homepage, Glance, Grafana, or scripts).
- **`http://127.0.0.1:8787/healthz`**: Returns `200 OK` when healthy or `503 Service Unavailable` if the privacy kill-switch trips.
- **Viewing remotely over SSH (without exposing any port publicly)**:
  ```bash
  ssh -L 8787:127.0.0.1:8787 user@your-vps
  # Then open http://127.0.0.1:8787/ in your local browser
  ```
- **Terminal-only inspection (`pin_state.json`)**: Even with `--web-ui` off, `library-pin` writes live per-shard state atomically to `<storage_dir>/pin_state.json`:
  ```bash
  jq '{
    pinned: (.pinned | length),
    seeding: ([.pinned[] | select(.is_seeding)] | length),
    rare_under_10_seeds: ([.pinned[] | select(.last_estimated_seeds < 10)] | length),
    uploaded_gib: ((([.pinned[].bytes_uploaded] | add // 0) / 1073741824) * 100 | round / 100),
    downloaded_gib: ((([.pinned[].bytes_downloaded] | add // 0) / 1073741824) * 100 | round / 100)
  }' /var/lib/library-pin/pin_state.json
  ```

### Option D: Institutional Mirrors, WebSeeds & Curators
Universities, libraries, and high-bandwidth public-domain mirrors can contribute even further:
- **High-Bandwidth Clearnet Pinning**: Seed public-domain/open-access torrents in any clearnet BitTorrent client or run `library-pin --transport clearnet --curator "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json"`.
- **Static HTTP Mirrors (`BEP 19` WebSeeds & Search Shards)**: Host static `128 KiB` Tantivy search chunks or open-access book files on any cheap object storage, CDN, or Tor `.onion` static server—zero backend code or database required.
- **Publish a Community Catalog**: Form an independent single-key or `M-of-N` quorum curator collective, publish signed root manifests over Mainline DHT (`BEP 44`), Nostr relays, and static mirrors, and generate clickable `raivo://subscribe?...` invite links using `curator-cli invite` in the [Operator & Curator CLI Workflows](#operator--curator-cli-workflows).

### Key Hoster Tuning Options (`library-pin`)

| Flag / Environment Variable | Default | What It Controls |
| :--- | :--- | :--- |
| `--disk-budget` / `LIBRARY_PIN_DISK_BUDGET` | `500GB` | Hard disk cap for auto-pinned shards (supports `GB`, `GiB`, `TB`, `TiB`, `MB`). |
| `--transport` / `LIBRARY_PIN_TRANSPORT` | `i2p` *(CLI)* / `clearnet` *(Docker)* | Transport mode: `clearnet` *(rented VPS/seedbox & clearnet legacy swarms)*, `wireguard` *(home VPN + clearnet swarms)*, `socks5` *(VPN SOCKS5 proxy)*, or `i2p` *(fail-closed I2P-only — **cannot** reach clearnet swarms)*. |
| `--web-ui` / `LIBRARY_PIN_WEB_UI` | *(off CLI)* / `0.0.0.0:8787` *(Docker, host `127.0.0.1:8787`)* | Optional read-only HTTP status dashboard (`/`), JSON API (`/api/status`), and health probe (`/healthz`). Example: `--web-ui 127.0.0.1:8787`. |
| `--curator` / `LIBRARY_PIN_CURATOR` | *(optional)* | Zero-file auto-resolving curator target: `pk:...`, `raivo://subscribe?...`, `raivo://pack?...`, Curator Pack URL, or `CuratorPack`/`GovernancePolicy` JSON path. |
| `--swarm-tracker` / `LIBRARY_PIN_SWARM_TRACKER` | *(optional)* | Repeatable swarm tracker feed URL or local file (JSON, NDJSON, CSV/TSV, magnets/infohashes). |
| `--tracker-max-seeders` / `--tracker-min-seeders` | *(none)* | Filter imported tracker swarms by seeder count (e.g. `--tracker-max-seeders 3 --tracker-min-seeders 1` to rescue endangered live swarms). |
| `--tracker-max-shard-size` / `--tracker-match` / `--tracker-limit` | *(none)* | Filter imported tracker swarms by max size (e.g. `50GB`), keyword/group (`--tracker-group`), or rarest-first count cap. |
| `--catalog` / `LIBRARY_PIN_CATALOG` | *(optional)* | Local path to a `SignedRootManifest` JSON, `PinCatalogFile` JSON, or `.torrent` folder (can be combined with `--curator` and `--swarm-tracker`). |
| `--nostr-relay` / `LIBRARY_PIN_NOSTR_RELAYS` | *(none)* | Extra Nostr WebSocket relays (`wss://...`) for `--curator` manifest resolution. |
| `--mirror-url` / `LIBRARY_PIN_MIRROR_URLS` | *(none)* | Extra HTTP/HTTPS/Tor `.onion` manifest mirrors for `--curator` resolution. |
| `--manifest-proxy` / `LIBRARY_PIN_MANIFEST_PROXY` | *(none)* | Optional `SOCKS5h` proxy (`host:port`) for anonymous manifest/pack/tracker resolution (auto-set in `--transport socks5`). |
| `--listen-port` / `LIBRARY_PIN_LISTEN_PORT` | `0` *(CLI)* / `6881` *(Docker)* | BitTorrent listen port (TCP + UDP) in `clearnet` and `wireguard` modes. |
| `--storage-dir` / `LIBRARY_PIN_STORAGE_DIR` | `./library_pin_data` | Directory for downloaded shards, cached verified manifests, anti-rollback watermarks, and `pin_state.json`. |
| `--target-redundancy` | `10` | Minimum desired seeders per shard; shards below this count are prioritized. |
| `--eviction-surplus` | `25` | Seeder count above which a shard may be evicted to rescue an endangered shard. |
| `--upload-limit-kbps` / `LIBRARY_PIN_UPLOAD_LIMIT_KBPS` | `0` *(unlimited)* | Optional upload bandwidth cap in KiB/s to keep host connections responsive. |
| `--download-limit-kbps` / `LIBRARY_PIN_DOWNLOAD_LIMIT_KBPS` | `0` *(unlimited)* | Optional download bandwidth cap in KiB/s. |
| `--interval-secs` | `300` | Seconds between manifest refreshes, health scrapes, rebalancing, and kill-switch checks. |
| `--probe-only` / `--once` | `false` | Test the privacy kill-switch only (`--probe-only`) or run one rebalance cycle (`--once`). |

---

## Publish Your Own Curator Shard in 5 Minutes ($0/month)

This is the **indexing / discovery layer**: if you already seed `.torrent` files on a seedbox—or have a Calibre library, a folder of public-domain/open-access books, or a CSV/JSON/Parquet metadata dump—publishing a Curator Shard is what makes those books **searchable inside Raivo Archive** (without needing a backend server, database, or moving your seeded payload files). Anyone can publish a cryptographically signed, censorship-resistant shard in three ways:

### 1. Inside the Raivo Archive App (No CLI Needed)
1. Open **Sources → Publish a Shard** (or **Library → Publish Shelf as Shard** to share your own local shelf).
2. Name your curator shard and optionally enter a public static mirror URL (e.g., `https://<you>.github.io/<repo>/catalog`).
3. Mix and match any sources:
   - **Calibre Library or Local Books Folder** (automatically reads Calibre's `metadata.db` for authors, languages, ISBN-13, DOI, and publication years, or extracts EPUB/FB2 metadata and hashes files on disk).
   - **Catalog Files or Pasted Text** (`.csv`, `.tsv`, `.json`, `.ndjson`, `.parquet`, or magnet/swarm tracker feeds).
   - **Existing `.torrent` Folders** (extracts v1/v2 infohashes, trackers, and `BEP 19` WebSeeds; for multi-file legacy `.tar`/`.zip` archive torrents, run [`container-indexer index` or `harvest`](#1-harvest-remote-swarms-bep-9--zip-tail-or-index-local-containers) so Raivo can surgically slice individual books inside them).
   - **Your Local Raivo Library** (all cached books or pinned favorites only).
4. Click **Preview Sources** to verify format/language counts and deduplication, then click **Build & Sign Curator Shard**.
5. Raivo generates and persists your Ed25519 keypair, optionally promotes local folder books into live Hot BitTorrent v2 swarms, compiles a `128 KiB` `multilingual_v1` Tantivy shard + `shard.torrent`, signs & verifies `root_manifest.json` (auto-incrementing `sequence` on every update), subscribes locally in Discover, and assembles a zero-CDN static site (`index.html`, `.nojekyll`, `catalog/*`, `curator-pack.json`, and a 1-click `raivo://subscribe?...` invite). Enable the opt-in **Distill local books into `.rpk` Solid Pack** toggle to also emit piece-aligned `catalog/packs/*.rpk`, deduplicate Tier 2 assets into `catalog/tier2_assets/`, and train/pin Stage A `raivo-dict-*.zdict` dictionaries in `root_manifest.json`. Drop the output folder onto **GitHub Pages**, **Cloudflare Pages**, **Netlify Drop**, **IPFS**, or a **Tor Onion** mirror!

### 2. One-Command CLI (`curator-cli publish-shard`)
```bash
# Auto-generates curator.key.json (0600) on first run and auto-increments sequence on repeat runs:
# Add --distill-rpk (or configure [rpk] in curator.toml) to emit .rpk solid packs & pinned Stage A .zdict codecs.
cargo run --release -p curator-cli -- publish-shard \
  --name "World Literature Collective" \
  --description "Multilingual public-domain classics" \
  --books-dir "/path/to/Calibre Library" \
  --catalog-file "./books.csv" \
  --torrents-dir "./torrents" \
  --mirror-url "https://alice.github.io/world-lit/catalog" \
  --key "./curator.key.json" \
  --output-dir "./site"
```

### 3. 1-Click GitHub Template Repository (`raivo-curator-template`)
Click **Use this template** on **[`Raviolli1/raivo-curator-template`](https://github.com/Raviolli1/raivo-curator-template)** (also bundled locally under [`templates/curator-pages-starter/`](templates/curator-pages-starter/README.md)), add your Ed25519 key as the repository secret `RAIVO_CURATOR_KEY_JSON`, drop any Parquet, CSV, `.torrent` directory, or Swarm Tracker JSON into `catalog-sources/` or `torrents/`, and push to `main`. The template includes the complete 5-minute guide and ready-to-run deploy scripts for **GitHub Pages ($0/month)**, **static S3 / Cloudflare R2**, **IPFS / IPNS**, **Tor v3 `.onion`**, and **DHT / Nostr** publishing.

---

## Core Features

### Native Desktop & Mobile Reader (`apps/reader-tauri`)
- **Turnkey In-App Curator Publishing ("Publish a Shard in 5 Minutes")**: Built-in **Publish a Shard** studio modal (accessible from **Sources** and **Library**) ingests Calibre libraries (`metadata.db`), local book folders (including `.rbk`/`.rbook` outputs from `raivo-ocr-worker`), bibliographic CSV/TSV/JSON/NDJSON/Parquet files, magnet/swarm lists, `.torrent` folders, and the user's local Raivo Library—compiling a `128 KiB` `multilingual_v1` Tantivy shard + optional `shard.torrent`, offline SQLite FTS5 bundle, and opt-in **`.rpk` Solid Pack + pinned Stage A `.zdict`**, managing persistent Ed25519 curator identities with automatic monotonic `sequence` increments, optionally seeding local books as live Hot BitTorrent v2 swarms, and exporting a ready-to-deploy zero-CDN static site (`index.html`, `curator-pack.json`, `raivo://subscribe?...`) alongside `curator-cli publish-shard` and the `templates/curator-pages-starter/` GitHub Pages kit.
- **Multilingual Search, Sorting, Pagination & Rich Filters**: Query across subscribed Raivo Curators, imported Swarm Tracker feeds, external OPDS 1.2/2.0 libraries, and Nostr NIP-35 torrent relays in parallel by full text, exact **ISBN-13** (auto-normalized), **DOI**, format, language, publication year range, **file size bounds (MB)**, **P2P Swarms Only**, source, and STEM/vector flag—with **6 sort modes** (`Relevance`, `Newest Year`, `Oldest Year`, `Smallest File`, `Largest File`, `Most Popular`), removable active filter chips, true multi-page **pagination** (`20`/`40`/`80` per page), the **`multilingual_v1`** analyzer (CJK bigrams, Latin diacritics, Arabic/Cyrillic/Greek normalization, and typo recovery), live disjunctive **Dynamic Language & Format Facets**, and 100% parity with air-gapped offline SQLite FTS5.
- **Work Detail Drawer & Side-by-Side Editions**: Click any Discover or Library title (or **Details**) to open an RTL-safe slide-over drawer with a deterministic archival cover card, complete bibliographic metadata, swarm/container-slice snapshot, copyable cryptographic & bibliographic IDs (`ISBN-13`, `DOI`, `SHA-256`, `MD5`, `BT v2`, `BT v1`, and synthesized **Magnet URI**), and all merged mirrors side-by-side with individual 1-click download controls.
- **Built-In UI Localization (`i18n`) & Arabic RTL Layout**: Switch instantly between **9 built-in interface languages** (**English**, **Español**, **简体中文**, **Français**, **Deutsch**, **Русский**, **Português**, **العربية** with full logical-CSS **RTL** layout mirroring, and **日本語**) or automatic OS locale detection from the topbar globe selector or **Settings → Interface Language & Localization** (persisted atomically in `reader_settings.json`), with native-script labels for 50+ ISO 639-1/639-2 catalog languages.
- **Swarm Tracker & Magnet Feed Importer**: Paste any third-party swarm tracker URL or JSON/NDJSON/CSV/magnet export in **Sources → Import Swarm Tracker / Magnet Feed**, filter by seeder count or keyword, preview endangered swarms, compile into a local searchable Discover shard (carrying live `v1`/`v2` infohashes and announce trackers for 1-click download & Hot v2 promotion), or export a ready-to-run `library-pin --catalog` JSON.
- **Nostr Community Directory (`NIP-78`) & NIP-35 Torrent Feeds (`kind: 2003`)**: Pure-Rust `wss://` / `ws://` (native TLS + `SOCKS5h` Tor proxy) Nostr client with strict **BIP-340 Schnorr** (`k256`) signature verification, NIP-11 capability probing, and NIP-50 search. Discover & publish signed Raivo Curators across decentralized relays with zero central directory, search live NIP-35 book torrents with tracker injection into `libtorrent-rasterbar`, and share local Hot v2 books back as signed NIP-35 events.
- **OPDS 1.2 & OPDS 2.0 Client**: Connect open digital libraries (ManyBooks, Project Gutenberg Live OPDS, Open Library OPDS 2.0, Standard Ebooks Patrons) or any self-hosted Calibre-Web, Kavita, Komga, or Tor `.onion` OPDS catalog with OpenSearch / RFC 6570 auto-discovery, optional local Basic Auth credentials, 1-hop acquisition link resolution (EPUB, PDF, FB2, CBZ, DJVU, MOBI, AZW3, TXT), and automatic fallback downloads into Hot BitTorrent v2 seeding.
- **1-Click Downloads, 1-Piece `.rpk` Streaming & Gentle Background Seeding**: Automatically resolves books from local cache, fast per-file BitTorrent v2 swarms, institutional open-access `BEP 19` WebSeeds, HTTP `Range:` (`206 Partial Content`) 1-piece `.rpk` streaming, or surgical legacy v1 container piece slices—auto-fetching missing pinned codecs on demand. Defaults to a polite **10 GiB rolling LRU cache** (user-pinned favorites are never evicted), a **256 KiB/s background upload cap**, and opt-in `canonicalize_on_promote` `.rbk` transcoding.
- **Configurable Books Storage Location**: Choose any custom local or external folder for downloaded books via a native OS folder picker (`Settings → Downloaded Books Storage Location`), with writability verification, one-click folder opening, Reset to Default, and optional safe cross-drive migration that detaches and re-attaches Hot v2 seeds cleanly.
- **In-App GitHub Release Updater & Version Tooltip**: Topbar version badge with hover tooltip and update popover checks official GitHub Releases (respecting `SOCKS5h` and fail-closed `I2P SAM` privacy modes), selects the matching OS/CPU architecture asset, verifies downloaded Windows `.msi` and macOS `.dmg` installers against unified `SHA256SUMS.txt`, and launches or mounts updates cleanly.
- **Built-In Multi-Format Offline Reader (`RBK`, `RPK`, `EPUB`, `FB2`/`FB2.ZIP`, `CBZ`, `TXT`, `PDF`), Offline KaTeX & Annotations**: Pure-Rust parsers with zero external C/C++ codecs—supporting canonical **`.rbk`/`.rbook`** & **`.rpk`** packs (with on-the-fly **EPUB 3.3 / HTML5** export and 1-click **on-demand Tier 2 figure / Tier 3 low-OCR scan facsimile** hydration), **offline WOFF2-only KaTeX math typesetting** for LaTeX & Typst STEM formulas (zero CDN calls, 1-click `TeX` copy, RTL isolation), **in-book Unicode diacritic-insensitive search (`Ctrl/Cmd+F`)**, **4-color passage highlights & annotations** persisted atomically with **Markdown/JSON export**, **Library card reading-progress bars & note badges**, EPUB 2/3, **FictionBook 2.0 (`.fb2` / `.fb2.zip`, including legacy Windows-1251 Cyrillic & inline images)**, chapter-chunked **TXT**, natural-sorted **CBZ** comic/manga archives with page prefetching and zoom, bundled offline `pdfjs-dist` PDF canvas rendering, strict XSS-safe HTML sanitization, **full-window drag-and-drop & cross-platform OS file associations** (`.rbk`, `.rpk`, `.epub`, `.pdf`, `.fb2`, `.cbz`, `.zdict`, `.rnlm`), and 1-click **Open in System Reader** for `.djvu`, `.mobi`, `.azw3`, and `.cbr`.
- **Send to eReader / KOReader Wi-Fi Sync**: One-click embedded local LAN server exposing a standard **OPDS 1.2 Acquisition Feed** (`/opds` for KOReader, Moon+ Reader, PocketBook, and Calibre, synthesizing **`.rbk` → EPUB 3.3 / HTML5 on the fly** and serving standard MIME types for `RBK`, `EPUB`, `PDF`, `FB2`, `DJVU`, `CBZ`, `CBR`, `MOBI`, `AZW3`, and `TXT`), a zero-JS E-Ink browser shelf (`/`) for Kindle and Kobo, an offline-generated SVG QR code, and an optional 6-digit pairing PIN.
- **Desktop & Mobile Ready**: Native Tauri v2 application with official GitHub Release installers for **Windows (`.msi`)**, **macOS (Apple Silicon & Intel `.dmg`)**, and **Linux (`.AppImage`, `.deb`, and sandboxed `.flatpak`)**, plus Android (SDK ≥ 24) and iOS (≥ 15.0) mobile targets.

### Canonical `.rbk` IR, Piece-Aligned `.rpk` Solid Packs, Stage A `ZstdDict` & GPU VLM-OCR (`canonical-ir`, `corpus-pack`, `tools/ocr-worker`)
- **Compact Streaming CBOR `.rbk` IR (`crates/canonical-ir`)**: Deconstructs `EPUB`, `FB2`, `TXT`, `MD`, born-digital `PDF`, and VLM-OCR outputs into integer-keyed streaming canonical CBOR ASTs (tagged array fast-path for prose paragraphs, raw 32-byte SHA-256 digests, strict decode validation) with MinHash/SimHash work clustering, structural `EditionDelta` diffs, allowlisted font stripping, and hardened PDF ingestion tracking per-font `/ToUnicode` CMaps plus PDF 1.5+ `/Type /ObjStm` compressed object streams.
- **Piece-Aligned `.rpk` Solid Packs & Stage A `ZstdDict` (`crates/corpus-pack`)**: Sorts books by `(language, domain, author, work_cluster_id, simhash)`, encodes sibling editions as intra-frame deltas, packs frames aligned to BitTorrent piece boundaries using **same-bucket lookahead backfill** and fast **level-1 fit probing** before flushing at full compression level, and supports content-addressed pinned Stage A `.zdict` dictionaries (plus extensible codec slots for future Stage B entropy coders).
- **2-Level Sharded SQLite `GlobalAssetPool`**: Deduplicates Tier 2 figures, diagrams, and covers under `assets/<ab>/<cd>/<sha256>.<ext>` backed by WAL-mode `asset_index.sqlite` with zero-index `O(1)` direct disk reads (and automatic legacy 1-level `asset_index.json` migration).
- **Turnkey GPU VLM-OCR Batch Worker (`tools/ocr-worker`)**: Pure-Rust, crash-safe resumable worker with parallel CPU triage (`scan` → `ocr_queue.jsonl`), GPU batching (`run` against local `vLLM`/`olmOCR`/`Qwen2.5-VL`/`SGLang`/`Ollama`, `MinerU`, or `Docling Serve` with token `logprobs` confidence calibration and hybrid born-digital page skipping), and offline OCR dump import (`import-ocr`)—emitting `books/<sha>.rbk`, `tier2_assets/`, and `tier3_facsimiles/` + optional v2 torrents.

#### Real-Corpus Project Gutenberg Benchmark (Stage A `ZstdDict`)
Measured via `python3 scripts/benchmark_rpk_corpus.py` across 30 real public-domain Project Gutenberg EPUBs (`256 KiB` piece size, Zstd level 6, `max_books_per_frame = 12`):

| Metric | Value |
| :--- | :--- |
| Books distilled (skipped) | 30 (0) |
| Raw EPUB total | 197.5 MiB (207,141,866 B) |
| Compact `.rbk` CBOR total | 19.8 MiB (20,788,443 B) |
| Stage A dictionary (`zdict`) | 112.0 KiB (114,688 B) |
| Solid compressed frames | 6.9 MiB (18 frames: 8×1p, 10×multi) |
| Frame alignment pad (excl. Piece 0) | 584.6 KiB (7.61% of frame pieces) |
| Piece 0 shard header pad | 255.9 KiB |
| Final `.rpk` text core | 7.7 MiB (8,068,550 B) |
| Tier 2 deduplicated assets | 188.3 MiB (1,152 unique blobs) |
| Ratio: `.rbk` / solid compressed | **2.86×** |
| Ratio: raw EPUB / solid compressed | **28.51×** |
| Ratio: raw EPUB / `.rpk` text core | **25.67×** |
| Ratio: raw EPUB / (`.rpk` + Tier 2) | **1.01×** |
| Dict training / distill + pack time | 9.60s / 16.22s (541 ms/book) |

> **Why `.rpk` text core is `25.67×` smaller while `.rpk + Tier 2` is `1.01×`:** Project Gutenberg's illustrated EPUBs are ~95% embedded raster plates (`188.3 MiB` of images in those 30 editions, notably *The Count of Monte Cristo* at 80.7 MiB and *Treasure Island* at 47.2 MiB). Separating prose/structure into Tier 1 (`.rpk`, **7.7 MiB**) and deduplicated media into Tier 2 lets readers stream and mirror the complete textual core at **~26× lower storage** while hydrating images strictly on demand.

### Zero-Backend Static Sharded Search (`crates/tantivy-p2p-vfs`, `crates/index-compiler`)
- Compiles multi-million-item catalogs into single-segment immutable Tantivy shards using the script-aware **`multilingual_v1`** Unicode/CJK/diacritic analyzer (backward-compatible with legacy `en_stem` shards) partitioned into content-addressed `128 KiB` SHA-256 chunks packaged in piece-aligned BitTorrent v2 / hybrid torrents.
- Implements Tantivy's `Directory` trait over an LRU memory + disk cache backed by live `libtorrent-rasterbar` selective piece fetching, static HTTP mirrors, or local disk—touching only a few `128 KiB` chunks per query with strict SHA-256 verification and zero-allocation fast-field `StrColumn` disjunctive language/format faceting.
- Supports lightweight incremental **delta shards** with tombstones (superseding or removing stale works without rebuilding the base index) plus an air-gapped **multilingual SQLite FTS5 + trained Zstandard dictionary** offline catalog bundle.

### Two-Tier Cold-to-Hot Hybrid Transport & Zero-Full-Download Harvester (`crates/libtorrent-bridge`, `crates/bt-slicer`)
- **Hot Tier (`BEP 52` BitTorrent v2 + `BEP 19` WebSeeds)**: High-demand works are distilled into thematic BitTorrent v2 collections whose 16 KiB Merkle roots allow collection seeders to seamlessly serve single-file downloaders, augmented by open-access HTTP WebSeeds.
- **Cold Tier (Zero-Metadata `BEP 3` Surgical Piece Slicing)**: Legacy multi-gigabyte BitTorrent v1 `.tar`, `.zip`, and ZIP64 archives remain directly usable without repacking. Clients fetch strictly the 1–2 pieces spanning the requested file's pre-indexed byte offset, auto-resolve variable-length ZIP Local File Headers at slice time when indexed remotely, verify piece SHA-1 hashes, inflate `DEFLATE` streams in memory when needed, verify `CRC-32`/`file_sha256`, and automatically promote the extracted file into the Hot BitTorrent v2 swarm.
- **Remote `BEP 9` + ZIP/ZIP64 Tail Harvester (`container-indexer harvest`)**: Joins existing swarms by magnet URI or tracker feed with `default_dont_download = true`, exports verbatim `.torrent` metadata via `BEP 9` (`ut_metadata`), and fetches **strictly** the trailing EOCD + ZIP64 + Central Directory pieces (`<0.1%` of multi-GB `.zip` containers) to emit surgical `container_offsets.parquet` rows and `library-pin` catalogs without downloading terabytes of legacy payloads.

### Serverless Naming & Multi-Curator Governance (`crates/manifest`, `tools/curator-cli`)
- Replaces DNS domains and centralized servers with **Ed25519** and **`M-of-N` threshold quorum** signed root manifests verified via strict canonical Ed25519 (`verify_strict`), blocking duplicate-signer ballot stuffing and tampered payloads.
- **Multi-Transport Resolution & Anti-Rollback**:
  - Primary: `<1,000`-byte canonical bencode pointers published directly to the BitTorrent Mainline DHT via **`BEP 44` / `PKARR`** (`pk:<z-base-32>`).
  - Fallbacks: **Nostr** (`NIP-01` / `NIP-33` `kind: 30078` over RFC 6455 WebSocket) and **Tor `.onion` / HTTP mirrors** routed strictly over RFC 1928 `SOCKS5h` (`ATYP=0x03`, preventing clearnet DNS leaks).
  - Persisted atomic anti-rollback watermarks reject stale sequence numbers across restarts and untrusted mirrors; signed key-rotation notices allow seamless curator key handoffs.
- **1-Click Discovery (`raivo://` Invites, Curator Packs & Web of Trust)**: Curators generate clickable `raivo://subscribe?...` links (registered automatically by the Windows `.msi`) and OPML-style JSON Curator Packs (`raivo://pack?...`), and can cryptographically vouch for sibling curators inside `recommended_curators`. Search merges locally across subscribed curators, deduplicates by `file_sha256`, tracks `curators_vouching`, and lets higher trust priority win metadata errata overrides.

### `Library@Home` Auto-Pinning Daemon & Privacy Layer (`crates/pin-daemon`, `tools/library-pin`)
- Headless daemon (`library-pin --disk-budget 500GB --transport i2p --curator <raivo://...|pk:...> --swarm-tracker <url_or_path>`) that automatically resolves verified curator manifests and external swarm tracker feeds, samples swarm health via iterative **`BEP 33` DHT Bloom-filter scrapes** (`BFsd` / `BFpe`), prioritizes under-replicated shards (`estimated_seeds < target_redundancy`) using **anti-stampede randomized weighted selection**, and can evict over-replicated surplus shards to rescue endangered works strictly within disk budget.
- **Fail-Closed Privacy Transports**: Native **I2P SAM v3.1** TCP client (`HELLO`, `DEST GENERATE`, `NAMING LOOKUP` with clearnet DHT and mixed peers hard-disabled), **SOCKS5** proxy probing (RFC 1928 / RFC 1929), and **WireGuard / VPN** interface binding (`listen_interfaces` + `outgoing_interfaces`) guarded by a live `KillSwitchSupervisor` that immediately pauses `libtorrent` if the anonymous tunnel drops.

### Offline Curation & Container Byte-Offset Indexing (`pipeline/`, `crates/container-index`, `tools/container-indexer`)
- Out-of-core **DuckDB** metadata pipeline normalizing ISBN-10/ISBN-13 (Mod-11 / Mod-10 checksums), DOIs, Unicode titles, and author keys; clustering editions across OpenLibrary, Open Syllabus, Wikidata, and OpenAlex signals; preferring crisp EPUBs for prose and born-digital vector PDFs for STEM; and capping output to a configurable Core Library byte budget.
- Parallel streaming Rust scanner indexing `.torrent` piece tables, uncompressed `.tar` headers (`ustar`, GNU LongName, base-256, PAX), and `.zip` / ZIP64 Central Directories (both locally and remotely via `harvest`) without unpacking payloads into ZSTD-compressed Parquet offset tables.

---

## System Architecture

```mermaid
flowchart TD
    subgraph Curation["1. Offline Curation & Indexing"]
        Catalogs["Catalog Metadata + Open Demand Datasets"] --> DuckDB["DuckDB Scoring, Clustering & Budget Cap"]
        Containers["Legacy .torrent / .tar / .zip Archives"] --> Scanner["Container Byte-Offset Scanner (Parquet)"]
        DuckDB --> CoreV2["Core Library BitTorrent v2 Packager"]
        DuckDB --> Indexer["128 KiB Tantivy Shard & SQLite FTS5 Compiler"]
        Scanner --> Indexer
    end

    subgraph Naming["2. Serverless Naming & Governance"]
        Keys["Ed25519 / M-of-N Curator Quorums"] --> Manifest["Signed Root Manifest + Anti-Rollback Watermark"]
        Manifest --> BEP44["Mainline DHT (BEP 44 / PKARR < 1000B)"]
        Manifest --> Mirrors["Nostr Relays (kind: 30078) & Tor .onion (SOCKS5h)"]
    end

    subgraph Transport["3. Two-Tier Storage & Auto-Pinning"]
        HotSwarm["Hot Tier: BitTorrent v2 Swarms (BEP 52) + WebSeeds (BEP 19)"]
        ColdSwarm["Cold Tier: Legacy v1 Containers (.tar / .zip)"]
        PinDaemon["Library@Home Daemon (BEP 33 Rarity + I2P SAM / WG Kill-Switch)"]
        ColdSwarm -->|"Cache Miss: BEP 3 Piece Slice & Promote"| HotSwarm
        PinDaemon -->|"Weighted Rebalance"| HotSwarm
    end

    subgraph Client["4. Native Desktop & Mobile Reader"]
        ReaderApp["Raivo Archive (Tauri v2 + Svelte 5 + Rust)"]
        KOReader["eReader / KOReader (OPDS 1.2 LAN Wi-Fi Sync)"]
    end

    Indexer --> Manifest
    CoreV2 --> HotSwarm
    ReaderApp -->|"Resolve Verified Root"| BEP44
    ReaderApp -->|"Fallback Resolve"| Mirrors
    ReaderApp -->|"Range-Fetch 128 KiB Index Chunks"| HotSwarm
    ReaderApp -->|"Fetch / Promote & Gently Seed (10 GiB)"| HotSwarm
    ReaderApp -->|"Local Wi-Fi OPDS / Portal"| KOReader
```

---

## Repository Structure

```text
Raivo-Archive/
├── Cargo.toml                             # Unified Rust workspace manifest
├── Makefile                               # Frontend, Rust, and DuckDB build & test targets
├── LICENSE                                # MITNC-1.0 (LicenseRef-MITNC-1.0)
├── .github/workflows/
│   ├── ci.yml                             # Automated Linux lint, frontend, Rust & DuckDB CI
│   ├── publish-starter-catalog.yml        # Weekly automated Public-Domain Starter Catalog signer & gh-pages publisher
│   └── release.yml                        # Unified Windows (.msi), macOS (Apple Silicon & Intel .dmg), and Linux (.AppImage/.deb/.flatpak) release pipeline
├── packaging/
│   └── flatpak/                           # Flatpak manifest (org.gnome.Platform//49), .desktop handler, and AppStream metadata
├── scripts/
│   ├── benchmark_rpk_corpus.py            # Repeatable 30-book Project Gutenberg .rbk/.rpk Stage A benchmark
│   ├── build-linux-flatpak.sh             # Single-file .flatpak bundler with in-runtime ldd verification
│   ├── build_starter_rpk_shard.py         # Starter Catalog .rpk solid pack & Stage A ZstdDict builder
│   ├── package-macos-dmg.sh               # Self-contained macOS .app dylib bundler, ad-hoc signer, and UDZO .dmg packager
│   └── publish_starter_pages.py           # Static GitHub Pages bundle & landing page assembler
├── templates/
│   └── curator-pages-starter/             # 1-click GitHub Pages curator template (5-minute publishing kit)
├── apps/
│   └── reader-tauri/                      # Native Desktop & Mobile reader (Tauri v2 + Svelte 5 + pdfjs-dist + KaTeX)
│       ├── src/                           # Faceted search UI, built-in RBK/RPK/EPUB/PDF/FB2/CBZ/TXT reader, notes & Wi-Fi Sync
│       └── src-tauri/                     # Desktop/mobile Rust shell, MSI/DMG/deb/AppImage config, file associations & IPC
├── crates/
│   ├── archive-schema/                    # Canonical ContainerOffsetRecord, MultiHasher, streaming O(log N) BEP 52 Merkle roots
│   ├── canonical-ir/                      # Compact streaming CBOR .rbk IR, MinHash/SimHash clustering, EditionDelta, hardened PDF/EPUB ingest
│   ├── container-index/                   # Zero-copy bencode, BitTorrent v1/v2/hybrid parser, TAR & ZIP/ZIP64 scanners, Parquet I/O
│   ├── corpus-pack/                       # Piece-aligned .rpk solid packs, backfill/probing, Stage A ZstdDict, 2-level SQLite GlobalAssetPool
│   ├── neural-codec/                      # Versioned pluggable entropy codec interface (Stage B placeholder / future work)
│   ├── libtorrent-bridge/                 # Safe cxx C++17/Rust FFI over libtorrent-rasterbar 2.0 (Unix pkg-config & Windows MSVC/vcpkg)
│   ├── bt-slicer/                         # Crash-consistent CasStore, zero-metadata BEP 3 wire piece slicer, Cold-to-Hot client
│   ├── tantivy-p2p-vfs/                   # 128 KiB chunked Tantivy VFS Directory (LRU + disk cache), HTTPS/Tor/P2P fetchers, SQLite FTS5
│   ├── index-compiler/                    # Parquet -> chunked Tantivy base/delta compiler + trained zstd dictionary SQLite FTS5 builder
│   ├── manifest/                          # Ed25519 & M-of-N manifests, PKARR z-base-32, BEP 44 DHT, Nostr WS, Tor SOCKS5h, federated search
│   ├── pin-daemon/                        # Library@Home auto-pinning engine, BEP 33 estimator, weighted balancer, I2P SAM/SOCKS5/WG kill-switch
│   └── reader-core/                       # Pure-native application backend, remote curator sync, .rpk Range streaming, annotations, EPUB/FB2/CBZ/OPDS
├── tools/
│   ├── container-indexer/                 # Legacy archive offset scanner & remote BEP 9 / ZIP-tail harvester (`index`, `harvest`, `inspect-torrent`, `verify-slice`)
│   ├── core-distiller/                    # Rolling BT v2 & .rpk packager (`distill-v2`, `distill-rpk`, `train-dict`, `fetch`, `seed`)
│   ├── ocr-worker/                        # Resumable GPU VLM-OCR batch worker (`scan`, `run`, `import-ocr`) -> .rbk + Tier 2/3
│   ├── search-index/                      # Search shard compiler & query CLI (`compile`, `compile-delta`, `build-offline-sqlite`, `query`)
│   ├── curator-cli/                       # Governance & publishing CLI (`keygen`, `init-policy`, `init-manifest`, `publish-shard`, `co-sign`, `invite`, `export-pack`, `publish`, `resolve`)
│   └── library-pin/                       # Headless volunteer auto-pinning CLI (`library-pin --disk-budget 500GB --transport i2p --curator ... --swarm-tracker ...`)
├── deploy/
│   ├── Dockerfile.library-pin             # Multi-stage non-root container image for `library-pin`
│   └── docker-compose.library-pin.yml     # Volunteer stack (`clearnet` default, optional `--profile i2p` `i2pd` sidecar)
└── pipeline/
    ├── config/default_curation.toml       # Tunable scoring weights, collection filters, and Core Library byte budget
    ├── sql/                               # Pure DuckDB SQL macros, normalization, work clustering, prose/STEM ranking
    ├── src/curation_pipeline/             # DuckDB orchestrator (`distill-catalog`) + Public-Domain & Torrent Importer (`build-starter-catalog`)
    └── tests/                             # Macro unit tests, starter/torrent importer tests, and cross-tool E2E suite
```

---

## Building from Source

Automated multi-platform installers (**Windows `.msi`**, **macOS Apple Silicon & Intel `.dmg`**, and **Linux `.AppImage`, `.deb`, `.flatpak`**) plus a single unified `SHA256SUMS.txt` are built automatically on GitHub Actions via [`.github/workflows/release.yml`](.github/workflows/release.yml) on any `v*` tag push or manual workflow dispatch.

### Windows (`.msi` Installer via MSVC + `vcpkg`)
Prerequisites: Visual Studio 2022 Build Tools (C++ desktop workload), Rust (`x86_64-pc-windows-msvc`), Node.js 22+, and `vcpkg`.

```powershell
# 1. Install release-only static-MD libtorrent-rasterbar (matches Rust's MSVC /MD CRT with zero extra DLLs)
vcpkg install "libtorrent[core]:x64-windows-static-md-rel" --overlay-triplets=".github/vcpkg-triplets"
$env:VCPKG_ROOT = "C:\vcpkg"
$env:VCPKG_DEFAULT_TRIPLET = "x64-windows-static-md-rel"

# 2. Build the frontend & package the WiX Windows `.msi` installer
cd apps\reader-tauri
npm ci
npx @tauri-apps/cli@2 build --bundles msi
# Output: target\release\bundle\msi\Raivo Archive_0.16.3_x64_en-US.msi
```

### macOS (Apple Silicon & Intel `.dmg` via Homebrew)
```bash
brew install libtorrent-rasterbar boost openssl@3 pkg-config
export PKG_CONFIG_PATH="$(brew --prefix libtorrent-rasterbar)/lib/pkgconfig:$(brew --prefix openssl@3)/lib/pkgconfig"

npm --prefix apps/reader-tauri ci
(cd apps/reader-tauri && npx @tauri-apps/cli@2 build --bundles app)

# Bundle Homebrew dylibs into Contents/Frameworks, ad-hoc sign, and build a self-contained .dmg
scripts/package-macos-dmg.sh \
  "target/release/bundle/macos/Raivo Archive.app" \
  "Raivo.Archive_0.16.3_$(uname -m).dmg"
```

### Linux (Ubuntu 24.04 / Debian — `.deb`, `.AppImage` & `.flatpak`)
```bash
sudo apt-get update && sudo apt-get install -y \
  libtorrent-rasterbar-dev libssl-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev \
  libayatana-appindicator3-dev libsoup-3.0-dev \
  patchelf flatpak flatpak-builder appstream

npm --prefix apps/reader-tauri ci
cargo clippy --workspace --all-targets -- -D warnings
make test

# Build .deb and .AppImage packages
(cd apps/reader-tauri && APPIMAGE_EXTRACT_AND_RUN=1 NO_STRIP=true npx @tauri-apps/cli@2 build --bundles deb,appimage)

# Build a sandboxed single-file .flatpak (requires Flathub org.gnome.Platform//49 & org.gnome.Sdk//49)
scripts/build-linux-flatpak.sh target/release/reader-tauri Raivo.Archive_0.16.3_x86_64.flatpak

# Or launch directly without packaging
cargo run --release -p reader-tauri
```

---

## Operator & Curator CLI Workflows

### 0. Build a Public-Domain Catalog & Connect Existing Torrents (1 Command)
Upstream archives (Project Gutenberg, arXiv) and existing BitTorrent collections do **not** need to publish Ed25519 keys. Any curator can combine open-access catalogs and existing torrents into a signed Raivo Archive shard in minutes:

```bash
# Combine Project Gutenberg (~78.5k books), curated arXiv STEM papers, AND any existing torrents:
#  - --torrents-dir: walks existing v1/v2 .torrent files (computes exact v1/v2 infohashes automatically)
#  - --magnets-csv: imports a CSV of existing magnet:? links / infohashes / open-access URLs
#  - --container-offsets: merges Cold-tier TAR/ZIP surgical piece slices from `container-indexer`
pipeline/.venv/bin/build-starter-catalog \
  --output /data/starter_manifest.parquet \
  --arxiv-per-category 350 \
  --torrents-dir /path/to/existing_torrents/ \
  --magnets-csv /path/to/community_magnets.csv \
  --container-offsets /data/container_offsets.parquet

# Compile to 128 KiB content-addressed static chunks (hostable at $0/mo on GitHub Pages, R2, IPFS, or Tor)
cargo run --release -p search-index -- compile \
  --manifest /data/starter_manifest.parquet \
  --shard-id starter-2026 --output-dir /data/starter_shard

# Sign with your Ed25519 curator key and generate a clickable 1-click raivo:// invite link
cargo run --release -p curator-cli -- init-manifest \
  --key /keys/curator.json --curator-name "My Open Library" --sequence 1 \
  --base-shard-manifest /data/starter_shard/index_manifest.json \
  --relay https://your-static-mirror.example/catalog \
  --output /data/starter_shard/root_manifest.json
```

### 1. Harvest Remote Swarms (`BEP 9` + ZIP-Tail) or Index Local Containers
Index existing multi-terabyte swarms **without downloading their full payloads** using `container-indexer harvest` (pulls `BEP 9` `.torrent` metadata + strictly the trailing `<0.1%` ZIP/ZIP64 Central Directory pieces), or index local payload directories directly:

```bash
# Option A: Remote zero-full-download harvest from a swarm tracker export (JSON/NDJSON/CSV/magnets)
cargo run --release -p container-indexer -- harvest \
  --tracker /path/to/swarm_tracker.json \
  --max-seeders 5 --rarest-first --limit 50 \
  --socks5-proxy 127.0.0.1:9050 \
  --save-torrents-dir /data/harvested_torrents \
  --output /data/container_offsets.parquet \
  --pin-catalog-output /data/endangered_pin_catalog.json \
  --skip-errors

# Option B: Local streaming scan over downloaded .torrent + .tar/.zip payload directories
cargo run --release -p container-indexer -- index \
  --torrents /path/to/torrents/ --data-dir /path/to/payloads/ \
  --output /data/container_offsets.parquet

pipeline/.venv/bin/distill-catalog \
  --catalog "/data/catalog/*.jsonl.zst" \
  --openlibrary "/data/openlibrary/*.parquet" \
  --opensyllabus "/data/opensyllabus/*.parquet" \
  --wikidata "/data/wikidata/*.parquet" \
  --openalex "/data/openalex/*.parquet" \
  --container-offsets /data/container_offsets.parquet \
  --config pipeline/config/default_curation.toml \
  --output-dir /data/core_manifest_out
```

### 2. Package Core Library BitTorrent v2 Collections & Search Shards
```bash
cargo run --release -p core-distiller -- distill-v2 \
  --manifest /data/core_manifest_out/core_manifest.parquet \
  --torrents-dir /path/to/torrents/ --data-dir /path/to/payloads/ \
  --output-dir /data/core_v2_collections --also-standalone-v2

cargo run --release -p search-index -- compile \
  --manifest /data/core_manifest_out/core_manifest.parquet \
  --v2-manifest /data/core_v2_collections/v2_collections_manifest.parquet \
  --shard-id core-base-2026 --output-dir /data/search_base_shard

cargo run --release -p search-index -- build-offline-sqlite \
  --manifest /data/core_manifest_out/core_manifest.parquet \
  --v2-manifest /data/core_v2_collections/v2_collections_manifest.parquet \
  --output-dir /data/offline_sqlite_bundle
```

### 3. Sign (`M-of-N` Quorum), Publish & Share `raivo://` Invite Links / Packs
```bash
cargo run --release -p curator-cli -- keygen --label alice --output /keys/alice.json
cargo run --release -p curator-cli -- keygen --label bob   --output /keys/bob.json
cargo run --release -p curator-cli -- keygen --label carol --output /keys/carol.json

cargo run --release -p curator-cli -- init-policy \
  --threshold 2 --signer /keys/alice.json --signer /keys/bob.json --signer /keys/carol.json \
  --output /data/quorum_2of3.json

# Generate a clickable 1-click raivo:// invite link for readers & hosters
cargo run --release -p curator-cli -- invite \
  --alias "My Community Catalog" --policy /data/quorum_2of3.json \
  --description "Verified open-access & public-domain books" \
  --nostr-relay wss://relay.example.invalid \
  --mirror-url https://mirror.example.invalid/manifest.json

# Build & sign root manifest (optionally vouching for peer curators via --recommend-invite)
cargo run --release -p curator-cli -- init-manifest \
  --key /keys/alice.json --policy /data/quorum_2of3.json \
  --curator-name "My Community Catalog" --sequence 1 \
  --base-shard-manifest /data/search_base_shard/index_manifest.json \
  --output /data/root_manifest_v1.json

cargo run --release -p curator-cli -- co-sign --manifest /data/root_manifest_v1.json --key /keys/bob.json

cargo run --release -p curator-cli -- publish \
  --manifest /data/root_manifest_v1.json --key /keys/alice.json --policy /data/quorum_2of3.json \
  --dht-bootstrap router.bittorrent.com:6881 \
  --nostr-relay ws://127.0.0.1:7777/ \
  --mirror-file /var/www/onion/manifest.json

# Bundle multiple raivo:// invites into a shareable OPML-style Curator Pack JSON
cargo run --release -p curator-cli -- export-pack \
  --pack-name "Community Starter Pack" \
  --invite "raivo://subscribe?alias=My+Community+Catalog&pk=pk:..." \
  --output /data/starter-pack.json
```

### 4. Run a `Library@Home` Volunteer Auto-Pinning Node
```bash
# Rented VPS / dedicated seedbox (clearnet BitTorrent swarms & Mainline DHT — no wg0/i2pd needed)
cargo run --release -p library-pin -- \
  --disk-budget 500GB --transport clearnet \
  --curator "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json" \
  --storage-dir /var/lib/library-pin

# Home server behind WireGuard VPN (clearnet BitTorrent swarms with fail-closed kill-switch)
cargo run --release -p library-pin -- \
  --disk-budget 500GB --transport wireguard --wg-interface wg0 \
  --curator "https://raviolli1.github.io/Raivo-Archive/catalog/starter-pack.json" \
  --storage-dir /var/lib/library-pin

# Fail-closed I2P SAM v3.1 (CLI default — I2P-only swarms; cannot connect to clearnet peers)
cargo run --release -p library-pin -- \
  --disk-budget 500GB --transport i2p --i2p-sam 127.0.0.1:7656 \
  --catalog /data/root_manifest_v1.json --storage-dir /var/lib/library-pin
```

### 5. Distill `.rpk` Solid Packs, Run GPU VLM-OCR & Benchmark Stage A
```bash
# Train an immutable Stage A Zstandard dictionary over canonical .rbk ASTs
cargo run --release -p core-distiller -- train-dict \
  --input-dir ./books --output-dir ./codecs \
  --language en --domain prose --dict-version 1 --codec-id raivo-dict-en-prose-v1

# Distill EPUB/PDF/FB2/TXT/MD/.rbk books into piece-aligned .rpk solid packs + 2-level SQLite Tier 2 pool
cargo run --release -p core-distiller -- distill-rpk \
  --input-dir ./books --output-dir ./rpk_out \
  --piece-size 262144 --dict-dir ./codecs

# Triage scanned vs born-digital PDFs and run resumable GPU VLM-OCR (see tools/ocr-worker/README.md)
cargo run --release -p ocr-worker -- scan --input-dir ./raw_pdfs --output-dir ./ocr_out --emit-born-digital
cargo run --release -p ocr-worker -- run --queue ./ocr_out/ocr_queue.jsonl --output-dir ./ocr_out \
  --backend openai-vision --endpoint http://127.0.0.1:8000/v1 --model allenai/olmOCR-7B-0225-preview
# Or convert existing olmOCR/MinerU/Docling dumps offline:
cargo run --release -p ocr-worker -- import-ocr --input-dir ./ocr_dumps --pdf-dir ./raw_pdfs --output-dir ./ocr_out

# Reproduce the 30-book Project Gutenberg Stage A benchmark table
python3 scripts/benchmark_rpk_corpus.py
```

---

## License

This project is licensed under the **MIT + NO CLAUDE License (`MITNC-1.0` / `LicenseRef-MITNC-1.0`)** — see [LICENSE](LICENSE) and [the-shop/mitnc](https://github.com/the-shop/mitnc) for full terms.
