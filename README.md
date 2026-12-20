# Raivo Archive

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

**Raivo Archive** is a zero-chokepoint, local-first decentralized digital library and native reader built in Rust, C++ (`libtorrent-rasterbar` 2.0), DuckDB, Tantivy, and Tauri v2 + Svelte 5.

It is engineered from the ground up with **zero central servers, zero DNS dependency, and near-$0 ongoing operational cost**—allowing independent curators to publish cryptographically signed catalogs, volunteers to automatically balance swarm redundancy over anonymous transports, and everyday readers to search, download, read, and sync books to eReaders with one click.

---

## Quick Install

### Windows (`.msi` Installer)
1. Download the latest **`Raivo Archive_<version>_x64_en-US.msi`** installer from [GitHub Releases](https://github.com/Raviolli1/Raivo-Archive/releases) (verify integrity against `SHA256SUMS.txt`).
2. Double-click the `.msi` to install **Raivo Archive** (includes automatic WebView2 bootstrapping and clean in-place upgrades).
3. Launch **Raivo Archive** from the Start Menu—no terminal, Docker, or WSL setup required.

### Volunteer Auto-Pinning Node (`Library@Home` via Docker + I2P)
Run a headless privacy-preserving seeder paired with an isolated `i2pd` SAM v3.1 sidecar:
```bash
LIBRARY_PIN_DISK_BUDGET=500GB docker compose -f deploy/docker-compose.library-pin.yml up -d
```

---

## Core Features

### Native Desktop & Mobile Reader (`apps/reader-tauri`)
- **Instant Faceted Search**: Query across subscribed curators by full text, ISBN-13, DOI, format (`EPUB` / `PDF`), language, publication year range, and STEM/vector flag—or operate 100% air-gapped using a compressed offline SQLite FTS5 catalog.
- **1-Click Downloads & Gentle Background Seeding**: Automatically resolves books from local cache, fast per-file BitTorrent v2 swarms, institutional open-access `BEP 19` WebSeeds, or surgical legacy v1 container piece slices. Defaults to a polite **10 GiB rolling LRU cache** (user-pinned favorites are never evicted) and a **256 KiB/s background upload cap**.
- **Built-In Offline EPUB & PDF Reader**: Pure-Rust EPUB 2/3 parser with strict XSS-safe XHTML sanitization (table of contents drawer, Light Paper / Warm Sepia / Night Ink reading themes, font scaling), bundled offline `pdfjs-dist` canvas rendering, and persisted reading bookmarks.
- **Send to eReader / KOReader Wi-Fi Sync**: One-click embedded local LAN server exposing a standard **OPDS 1.2 Acquisition Feed** (`/opds` for KOReader, Moon+ Reader, PocketBook, and Calibre), a zero-JS E-Ink browser shelf (`/`) for Kindle and Kobo, an offline-generated SVG QR code, and an optional 6-digit pairing PIN.
- **Desktop & Mobile Ready**: Native Tauri v2 application targeting Windows (`.msi`), Linux, macOS, Android (SDK ≥ 24), and iOS (≥ 15.0).

### Zero-Backend Static Sharded Search (`crates/tantivy-p2p-vfs`, `crates/index-compiler`)
- Compiles multi-million-item catalogs into single-segment immutable Tantivy shards partitioned into content-addressed `128 KiB` SHA-256 chunks packaged in piece-aligned BitTorrent v2 / hybrid torrents.
- Implements Tantivy's `Directory` trait over an LRU memory + disk cache backed by live `libtorrent-rasterbar` selective piece fetching, static HTTP mirrors, or local disk—touching only a few `128 KiB` chunks per query with strict SHA-256 verification.
- Supports lightweight incremental **delta shards** with tombstones (superseding or removing stale works without rebuilding the base index) plus an air-gapped **SQLite FTS5 + trained Zstandard dictionary** offline catalog bundle.

### Two-Tier Cold-to-Hot Hybrid Transport (`crates/libtorrent-bridge`, `crates/bt-slicer`)
- **Hot Tier (`BEP 52` BitTorrent v2 + `BEP 19` WebSeeds)**: High-demand works are distilled into thematic BitTorrent v2 collections whose 16 KiB Merkle roots allow collection seeders to seamlessly serve single-file downloaders, augmented by open-access HTTP WebSeeds.
- **Cold Tier (Zero-Metadata `BEP 3` Surgical Piece Slicing)**: Legacy multi-gigabyte BitTorrent v1 `.tar`, `.zip`, and ZIP64 archives remain directly usable without repacking. Clients fetch strictly the 1–2 pieces spanning the requested file's pre-indexed byte offset, verify piece SHA-1 hashes, inflate `DEFLATE` streams in memory when needed, verify `file_sha256`, and automatically promote the extracted file into the Hot BitTorrent v2 swarm.

### Serverless Naming & Multi-Curator Governance (`crates/manifest`, `tools/curator-cli`)
- Replaces DNS domains and centralized servers with **Ed25519** and **`M-of-N` threshold quorum** signed root manifests verified via strict canonical Ed25519 (`verify_strict`), blocking duplicate-signer ballot stuffing and tampered payloads.
- **Multi-Transport Resolution & Anti-Rollback**:
  - Primary: `<1,000`-byte canonical bencode pointers published directly to the BitTorrent Mainline DHT via **`BEP 44` / `PKARR`** (`pk:<z-base-32>`).
  - Fallbacks: **Nostr** (`NIP-01` / `NIP-33` `kind: 30078` over RFC 6455 WebSocket) and **Tor `.onion` / HTTP mirrors** routed strictly over RFC 1928 `SOCKS5h` (`ATYP=0x03`, preventing clearnet DNS leaks).
  - Persisted atomic anti-rollback watermarks reject stale sequence numbers across restarts and untrusted mirrors; signed key-rotation notices allow seamless curator key handoffs.
- **Federated Subscriptions**: Subscribe to any number of independent curators (e.g., *Open Science Collective*, *Public Domain Classics*, *Community Metadata Errata*). Search merges locally, deduplicates by `file_sha256`, tracks `curators_vouching`, and lets higher trust priority win metadata errata overrides.

### `Library@Home` Auto-Pinning Daemon & Privacy Layer (`crates/pin-daemon`, `tools/library-pin`)
- Headless daemon (`library-pin --disk-budget 500GB --transport i2p`) that samples swarm health via iterative **`BEP 33` DHT Bloom-filter scrapes** (`BFsd` / `BFpe`), prioritizes under-replicated shards (`estimated_seeds < target_redundancy`) using **anti-stampede randomized weighted selection**, and can evict over-replicated surplus shards to rescue endangered works strictly within disk budget.
- **Fail-Closed Privacy Transports**: Native **I2P SAM v3.1** TCP client (`HELLO`, `DEST GENERATE`, `NAMING LOOKUP` with clearnet DHT and mixed peers hard-disabled), **SOCKS5** proxy probing (RFC 1928 / RFC 1929), and **WireGuard / VPN** interface binding (`listen_interfaces` + `outgoing_interfaces`) guarded by a live `KillSwitchSupervisor` that immediately pauses `libtorrent` if the anonymous tunnel drops.

### Offline Curation & Container Byte-Offset Indexing (`pipeline/`, `crates/container-index`, `tools/container-indexer`)
- Out-of-core **DuckDB** metadata pipeline normalizing ISBN-10/ISBN-13 (Mod-11 / Mod-10 checksums), DOIs, Unicode titles, and author keys; clustering editions across OpenLibrary, Open Syllabus, Wikidata, and OpenAlex signals; preferring crisp EPUBs for prose and born-digital vector PDFs for STEM; and capping output to a configurable Core Library byte budget.
- Parallel streaming Rust scanner indexing `.torrent` piece tables, uncompressed `.tar` headers (`ustar`, GNU LongName, base-256, PAX), and `.zip` / ZIP64 Central Directories without unpacking payloads into ZSTD-compressed Parquet offset tables.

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
│   └── release-windows-msi.yml            # Automated Windows x64 MSVC + vcpkg + WiX `.msi` release build
├── apps/
│   └── reader-tauri/                      # Native Desktop & Mobile reader (Tauri v2 + Svelte 5 + pdfjs-dist)
│       ├── src/                           # Faceted search UI, built-in EPUB/PDF reader, KOReader QR Wi-Fi Sync
│       └── src-tauri/                     # Desktop/mobile Rust shell, WiX MSI config, 20 typed IPC commands
├── crates/
│   ├── archive-schema/                    # Canonical ContainerOffsetRecord, MultiHasher, streaming O(log N) BEP 52 Merkle roots
│   ├── container-index/                   # Zero-copy bencode, BitTorrent v1/v2/hybrid parser, TAR & ZIP/ZIP64 scanners, Parquet I/O
│   ├── libtorrent-bridge/                 # Safe cxx C++17/Rust FFI over libtorrent-rasterbar 2.0 (Unix pkg-config & Windows MSVC/vcpkg)
│   ├── bt-slicer/                         # Crash-consistent CasStore, zero-metadata BEP 3 wire piece slicer, Cold-to-Hot client
│   ├── tantivy-p2p-vfs/                   # 128 KiB chunked Tantivy VFS Directory (LRU + disk cache), P2P/HTTP fetchers, SQLite FTS5 searcher
│   ├── index-compiler/                    # Parquet -> chunked Tantivy base/delta compiler + trained zstd dictionary SQLite FTS5 builder
│   ├── manifest/                          # Ed25519 & M-of-N manifests, PKARR z-base-32, BEP 44 DHT, Nostr WS, Tor SOCKS5h, federated search
│   ├── pin-daemon/                        # Library@Home auto-pinning engine, BEP 33 estimator, weighted balancer, I2P SAM/SOCKS5/WG kill-switch
│   └── reader-core/                       # Pure-native application backend, 10 GiB rolling seeder, EPUB parser/sanitizer, OPDS Wi-Fi Sync
├── tools/
│   ├── container-indexer/                 # Legacy archive offset scanner CLI (`index`, `inspect-torrent`, `verify-slice`)
│   ├── core-distiller/                    # Rolling BitTorrent v2 core packager & Cold-to-Hot CLI (`distill-v2`, `fetch`, `seed`)
│   ├── search-index/                      # Search shard compiler & query CLI (`compile`, `compile-delta`, `build-offline-sqlite`, `query`)
│   ├── curator-cli/                       # Governance & publishing CLI (`keygen`, `init-policy`, `init-manifest`, `co-sign`, `publish`, `resolve`, `search-federated`)
│   └── library-pin/                       # Headless volunteer auto-pinning CLI (`library-pin --disk-budget 500GB --transport i2p`)
├── deploy/
│   ├── Dockerfile.library-pin             # Multi-stage non-root container image for `library-pin`
│   └── docker-compose.library-pin.yml     # Volunteer stack pairing `i2pd` SAM v3.1 sidecar with `library-pin`
└── pipeline/
    ├── config/default_curation.toml       # Tunable scoring weights, collection filters, and Core Library byte budget
    ├── sql/                               # Pure DuckDB SQL macros, normalization, work clustering, prose/STEM ranking
    ├── src/curation_pipeline/             # Out-of-core DuckDB orchestrator (`distill-catalog` CLI)
    └── tests/                             # Macro unit tests and full end-to-end cross-tool integration suite
```

---

## Building from Source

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
# Output: target\release\bundle\msi\Raivo Archive_0.1.0_x64_en-US.msi
```

Automated Windows `.msi` releases are also built directly on GitHub Actions via [`.github/workflows/release-windows-msi.yml`](.github/workflows/release-windows-msi.yml) on any `v*` tag push or manual workflow dispatch.

### Linux (Ubuntu 24.04 / Debian)
```bash
sudo apt-get update && sudo apt-get install -y \
  libtorrent-rasterbar-dev libssl-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev \
  libayatana-appindicator3-dev libsoup-3.0-dev

npm --prefix apps/reader-tauri ci
cargo clippy --workspace --all-targets -- -D warnings
make test

# Launch the native desktop reader
cargo run --release -p reader-tauri
```

---

## Operator & Curator CLI Workflows

### 1. Index Legacy Containers & Distill Core Manifest
```bash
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

### 3. Sign (`M-of-N` Quorum), Publish & Resolve Serverless Manifests
```bash
cargo run --release -p curator-cli -- keygen --label alice --output /keys/alice.json
cargo run --release -p curator-cli -- keygen --label bob   --output /keys/bob.json
cargo run --release -p curator-cli -- keygen --label carol --output /keys/carol.json

cargo run --release -p curator-cli -- init-policy \
  --threshold 2 --signer /keys/alice.json --signer /keys/bob.json --signer /keys/carol.json \
  --output /data/quorum_2of3.json

cargo run --release -p curator-cli -- init-manifest \
  --key /keys/alice.json --policy /data/quorum_2of3.json \
  --curator-name "Open Science Collective" --sequence 1 \
  --base-shard-manifest /data/search_base_shard/index_manifest.json \
  --output /data/root_manifest_v1.json

cargo run --release -p curator-cli -- co-sign --manifest /data/root_manifest_v1.json --key /keys/bob.json

cargo run --release -p curator-cli -- publish \
  --manifest /data/root_manifest_v1.json --key /keys/alice.json --policy /data/quorum_2of3.json \
  --dht-bootstrap router.bittorrent.com:6881 \
  --nostr-relay ws://127.0.0.1:7777/ \
  --mirror-file /var/www/onion/manifest.json
```

### 4. Run a `Library@Home` Volunteer Auto-Pinning Node
```bash
# Fail-closed I2P SAM v3.1 (default)
cargo run --release -p library-pin -- \
  --disk-budget 500GB --transport i2p --i2p-sam 127.0.0.1:7656 \
  --catalog /data/root_manifest_v1.json --storage-dir /var/lib/library-pin

# Or bind strictly to a WireGuard interface with live kill-switch supervision
cargo run --release -p library-pin -- \
  --disk-budget 500GB --transport wireguard --wg-interface wg0 \
  --catalog /data/torrents_catalog/ --storage-dir /var/lib/library-pin
```

---

## License

This project is licensed under the **MIT + NO CLAUDE License (`MITNC-1.0` / `LicenseRef-MITNC-1.0`)** — see [LICENSE](LICENSE) and [the-shop/mitnc](https://github.com/the-shop/mitnc) for full terms.
