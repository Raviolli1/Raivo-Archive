# Decentralized Digital Library — Complete Architecture (Phases 1–6)

Production implementation of the zero-chokepoint decentralized digital library architecture:
- **Zero central servers, zero DNS dependency, near-\$0 ongoing burn rate**
- **Pure native Desktop & Mobile client first** — Tauri v2 + Svelte 5 + Rust + C++ (`libtorrent-rasterbar` 2.0)

## Repository Layout

```text
decentralized-library/
├── Cargo.toml                         # Rust workspace root (Phases 1–6 including Tauri v2 shell)
├── Makefile                           # Unified frontend + Rust + DuckDB build & test targets
├── crates/
│   ├── archive-schema/                # Phase 1: ContainerOffsetRecord, MultiHasher, streaming O(log N) BEP 52 Merkle roots
│   ├── container-index/               # Phase 1: Raw-span bencode, BitTorrent v1/v2/hybrid parser, TAR & ZIP/ZIP64 scanners, Parquet I/O, piece-slice verifier
│   ├── libtorrent-bridge/             # Phase 2, 4 & 5: Safe cxx C++17/Rust FFI bridge over libtorrent-rasterbar 2.0 (v2/hybrid, BEP 19 WebSeeds, selective pieces, BEP 44 DHT, BEP 33 DHT scrape, proxy/WireGuard/I2P SAM, pause kill-switch)
│   ├── bt-slicer/                     # Phase 2: Crash-consistent CasStore, zero-metadata BEP 3 wire piece slicer, Cold-to-Hot HybridArchiveClient
│   ├── tantivy-p2p-vfs/               # Phase 3: Read-only 128 KiB chunked Tantivy Directory (verified LRU + disk cache), local/HTTP/live P2P libtorrent fetchers, multi-shard delta search, offline SQLite FTS5 searcher
│   ├── index-compiler/                # Phase 3: Parquet -> 128 KiB chunked Tantivy base & delta compiler (with BitTorrent v2/hybrid shards) + trained zstd dictionary SQLite FTS5 builder
│   ├── manifest/                      # Phase 4: Ed25519 + M-of-N quorum signed root manifests, PKARR z-base-32, <1000B BEP 44 DHT pointers, Nostr (NIP-01/33 WS) & Tor SOCKS5h `.onion` mirrors, anti-rollback watermarks, federated deduplicated search
│   ├── pin-daemon/                    # Phase 5: Library@Home headless auto-pinning engine, BEP 33 Bloom cardinality estimator, anti-stampede weighted swarm balancer, native I2P SAM v3.1 client, SOCKS5/WireGuard probes, fail-closed kill-switch
│   └── reader-core/                   # Phase 6: Unified pure-native reader backend (federated search, 1-click Cold-to-Hot downloads, 10 GiB rolling Hot-tier seeder, pure-Rust EPUB parser + XSS sanitizer, KOReader/OPDS 1.2 local Wi-Fi Sync server)
├── tools/
│   ├── container-indexer/             # Phase 1 CLI (`index`, `inspect-torrent`, `verify-slice`)
│   ├── core-distiller/                # Phase 2 CLI (`distill-v2`, `fetch`, `seed`)
│   ├── search-index/                  # Phase 3 CLI (`compile`, `compile-delta`, `build-offline-sqlite`, `query`, `query-offline`)
│   ├── curator-cli/                   # Phase 4 CLI (`keygen`, `init-policy`, `init-manifest`, `co-sign`, `verify`, `publish`, `resolve`, `subscribe`, `list-subscriptions`, `search-federated`)
│   └── library-pin/                   # Phase 5 CLI (`library-pin --disk-budget 500GB --transport i2p`)
├── apps/
│   └── reader-tauri/                  # Phase 6: Native Desktop & Mobile Tauri v2 + Svelte 5 + pdfjs-dist app (`Alexandria Reader`)
│       ├── src/                       # Svelte 5 UI (faceted search, 1-click downloads, built-in EPUB/PDF reader, KOReader QR Wi-Fi Sync, curator & seeding controls)
│       └── src-tauri/                 # Native Tauri v2 desktop + mobile (`#[tauri::mobile_entry_point]`) shell with 20 typed IPC commands
├── deploy/
│   ├── Dockerfile.library-pin         # Phase 5 multi-stage non-root container image for `library-pin`
│   └── docker-compose.library-pin.yml # Phase 5 1-command volunteer stack (`i2pd` SAM v3.1 sidecar + `library-pin`)
└── pipeline/
    ├── pyproject.toml                 # Phase 1 Python/DuckDB package (`distill-catalog`)
    ├── config/default_curation.toml   # Tunable 20 TB Core Library weights, filters, out-of-core settings
    ├── sql/                           # Pure DuckDB SQL macros, normalization, multi-key clustering, prose/STEM scoring, budget capping
    ├── src/curation_pipeline/         # Out-of-core DuckDB orchestrator & `distill-catalog` CLI
    └── tests/                         # Unit + full cross-phase (Phase 1 -> 2 -> 3 -> 4 -> 5) integration tests
```

## Quick Start

### System Dependencies (Ubuntu / Debian)
```bash
sudo apt-get install -y \
  libtorrent-rasterbar-dev libssl-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev \
  libayatana-appindicator3-dev libsoup-3.0-dev
```

### Build, Lint & Verify All Phases (1–6)
```bash
npm --prefix apps/reader-tauri install
make test-frontend
cargo clippy --workspace --all-targets -- -D warnings
make test
```

### Phase 1: Index Legacy Containers & Distill `core_manifest.parquet`
```bash
cargo run --release -p container-indexer -- index \
  --torrents /path/to/torrents/ \
  --data-dir /path/to/payloads/ \
  --output /data/container_offsets.parquet

pipeline/.venv/bin/distill-catalog \
  --catalog "/data/catalog/*.jsonl.zst" \
  --openlibrary "/data/openlibrary/*.parquet" \
  --opensyllabus "/data/opensyllabus/*.parquet" \
  --wikidata "/data/wikidata/*.parquet" \
  --openalex "/data/openalex/*.parquet" \
  --container-offsets /data/container_offsets.parquet \
  --config pipeline/config/default_curation.toml \
  --temp-dir /nvme/duckdb_spill \
  --output-dir /data/core_manifest_out
```

### Phase 2: Rolling BitTorrent v2 Core Packaging & Cold-to-Hot Swarms
```bash
cargo run --release -p core-distiller -- distill-v2 \
  --manifest /data/core_manifest_out/core_manifest.parquet \
  --torrents-dir /path/to/torrents/ \
  --data-dir /path/to/payloads/ \
  --output-dir /data/core_v2_collections \
  --also-standalone-v2
```

### Phase 3: Zero-Backend Static Sharded Search & Offline SQLite FTS5
```bash
cargo run --release -p search-index -- compile \
  --manifest /data/core_manifest_out/core_manifest.parquet \
  --v2-manifest /data/core_v2_collections/v2_collections_manifest.parquet \
  --shard-id base-2026-12 \
  --output-dir /data/search_base_shard

cargo run --release -p search-index -- build-offline-sqlite \
  --manifest /data/core_manifest_out/core_manifest.parquet \
  --v2-manifest /data/core_v2_collections/v2_collections_manifest.parquet \
  --output-dir /data/offline_sqlite_bundle
```

### Phase 4: Serverless Naming, Multi-Curator Governance & Federated Search
```bash
cargo run --release -p curator-cli -- keygen --label alice --output /keys/alice.json
cargo run --release -p curator-cli -- init-policy \
  --threshold 2 --signer /keys/alice.json --signer /keys/bob.json --signer /keys/carol.json \
  --output /data/quorum_2of3.json

cargo run --release -p curator-cli -- init-manifest \
  --key /keys/alice.json --policy /data/quorum_2of3.json \
  --curator-name "Open Science Collective" --sequence 42 \
  --base-shard-manifest /data/search_base_shard/index_manifest.json \
  --output /data/root_manifest_v42.json
```

### Phase 5: `Library@Home` Auto-Pinning Daemon & Privacy Layer
```bash
cargo run --release -p library-pin -- \
  --disk-budget 500GB --transport i2p --i2p-sam 127.0.0.1:7656 \
  --catalog /data/root_manifest_v42.json --storage-dir /var/lib/library-pin

# Or deploy via Docker Compose with bundled `i2pd` SAM v3.1 sidecar:
LIBRARY_PIN_DISK_BUDGET=500GB docker compose -f deploy/docker-compose.library-pin.yml up -d
```

### Phase 6: Native Desktop & Mobile Reader (`apps/reader-tauri`)
Run the native desktop application (Linux / macOS / Windows):
```bash
npm --prefix apps/reader-tauri run build
cargo run --release -p reader-tauri
```

Features included out-of-the-box:
- **Instant Faceted Search**: Filter across subscribed curators by format (`EPUB`/`PDF`), language, publication year range, and STEM/vector flag, with local `file_sha256` deduplication and air-gapped offline SQLite FTS5 fallback.
- **1-Click Cold-to-Hot Downloads & Gentle Rolling Seeder**: Defaults to a **10 GiB rolling LRU cache** (user-pinned favorites never evicted) and **256 KiB/s background upload cap** promoting acquired works into the Hot BitTorrent v2 swarm.
- **Built-In Offline EPUB & PDF Reader**: Pure-Rust EPUB 2/3 chapter parser & XSS sanitizer with TOC drawer, Paper/Sepia/Night themes, font sizing, plus bundled `pdfjs-dist` canvas rendering and persisted reading bookmarks.
- **Send to eReader / KOReader Local Wi-Fi Sync**: 1-click local LAN OPDS 1.2 feed + zero-JS E-Ink browser portal with offline SVG QR code and optional 6-digit pairing PIN.
- **Mobile Ready**: Configured with Tauri v2 `#[cfg_attr(mobile, tauri::mobile_entry_point)]`, `android.minSdkVersion = 24`, and `iOS.minimumSystemVersion = 15.0` (`cargo tauri android init` / `cargo tauri ios init`).
