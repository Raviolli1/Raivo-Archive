#!/usr/bin/env bash
# Builds a self-contained single-file `.flatpak` bundle for Raivo Archive
# targeting `org.gnome.Platform//49`, bundles `libtorrent-rasterbar.so.2.0`,
# and verifies inside the real Flatpak runtime that zero shared libraries are missing.
#
# Usage:
#   scripts/build-linux-flatpak.sh <path/to/reader-tauri> <output.flatpak> [arch]

set -euo pipefail

if [[ $# -lt 2 ]]; then
  echo "Usage: $0 <reader-tauri-binary> <output.flatpak> [arch]" >&2
  exit 2
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY_PATH="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
OUTPUT_FLATPAK="$2"
ARCH="${3:-$(uname -m)}"

if [[ ! -x "$BINARY_PATH" ]]; then
  echo "ERROR: executable binary not found at: $BINARY_PATH" >&2
  exit 1
fi

OUTPUT_DIR="$(mkdir -p "$(dirname "$OUTPUT_FLATPAK")" && cd "$(dirname "$OUTPUT_FLATPAK")" && pwd)"
OUTPUT_FLATPAK="${OUTPUT_DIR}/$(basename "$OUTPUT_FLATPAK")"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

STAGE_DIR="$WORK_DIR/stage"
BUILD_DIR="$WORK_DIR/build-dir"
OSTREE_REPO="$WORK_DIR/repo"
mkdir -p "$STAGE_DIR/libs" "$STAGE_DIR/icons"

echo "==> Staging Flatpak payload for $ARCH"
cp "$BINARY_PATH" "$STAGE_DIR/reader-tauri"
chmod 755 "$STAGE_DIR/reader-tauri"

if command -v patchelf >/dev/null 2>&1; then
  patchelf --set-rpath '$ORIGIN/../lib' "$STAGE_DIR/reader-tauri"
fi

# Locate and bundle libtorrent-rasterbar (and any non-standard SONAME target it resolves to)
LT_SO_PATH="$(ldd "$BINARY_PATH" | awk '/libtorrent-rasterbar\.so/ { print $3; exit }')"
if [[ -z "$LT_SO_PATH" || ! -e "$LT_SO_PATH" ]]; then
  echo "ERROR: Could not locate libtorrent-rasterbar.so via ldd on $BINARY_PATH" >&2
  ldd "$BINARY_PATH" >&2
  exit 1
fi
LT_SONAME="$(basename "$LT_SO_PATH")"
LT_REAL="$(readlink -f "$LT_SO_PATH")"
cp -L "$LT_REAL" "$STAGE_DIR/libs/$LT_SONAME"
chmod 755 "$STAGE_DIR/libs/$LT_SONAME"
echo "  + Bundled $LT_SONAME <- $LT_REAL"

# Also copy any Boost shared libraries if the host libtorrent links them dynamically
while IFS= read -r boost_path; do
  [[ -n "$boost_path" && -e "$boost_path" ]] || continue
  bname="$(basename "$boost_path")"
  cp -L "$(readlink -f "$boost_path")" "$STAGE_DIR/libs/$bname"
  chmod 755 "$STAGE_DIR/libs/$bname"
  echo "  + Bundled $bname <- $(readlink -f "$boost_path")"
done < <(ldd "$LT_REAL" | awk '/libboost_.*\.so/ { print $3 }')

cp "$REPO_ROOT/packaging/flatpak/org.raivoarchive.reader.yml" "$STAGE_DIR/"
cp "$REPO_ROOT/packaging/flatpak/org.raivoarchive.reader.desktop" "$STAGE_DIR/"
cp "$REPO_ROOT/packaging/flatpak/org.raivoarchive.reader.xml" "$STAGE_DIR/"
cp "$REPO_ROOT/packaging/flatpak/org.raivoarchive.reader.metainfo.xml" "$STAGE_DIR/"
cp "$REPO_ROOT/apps/reader-tauri/src-tauri/icons/32x32.png" "$STAGE_DIR/icons/"
cp "$REPO_ROOT/apps/reader-tauri/src-tauri/icons/128x128.png" "$STAGE_DIR/icons/"
cp "$REPO_ROOT/apps/reader-tauri/src-tauri/icons/128x128@2x.png" "$STAGE_DIR/icons/"
cp "$REPO_ROOT/apps/reader-tauri/src-tauri/icons/512x512.png" "$STAGE_DIR/icons/"

# Validate AppStream metadata if appstreamcli is installed
if command -v appstreamcli >/dev/null 2>&1; then
  echo "==> Validating AppStream metainfo XML"
  appstreamcli validate --no-net "$STAGE_DIR/org.raivoarchive.reader.metainfo.xml"
fi

echo "==> Building Flatpak with flatpak-builder (org.gnome.Platform//49)"
flatpak-builder \
  --user \
  --arch="$ARCH" \
  --force-clean \
  --disable-rofiles-fuse \
  --repo="$OSTREE_REPO" \
  "$BUILD_DIR" \
  "$STAGE_DIR/org.raivoarchive.reader.yml"

echo "==> Verifying dynamic linking inside the real org.gnome.Platform//49 runtime"
LDD_OUT="$(flatpak-builder --run "$BUILD_DIR" "$STAGE_DIR/org.raivoarchive.reader.yml" ldd /app/bin/reader-tauri)"
echo "$LDD_OUT"
if echo "$LDD_OUT" | grep -q "not found"; then
  echo "ERROR: Missing shared libraries detected inside Flatpak runtime!" >&2
  exit 1
fi

echo "==> Exporting single-file Flatpak bundle: $OUTPUT_FLATPAK"
flatpak build-bundle \
  --arch="$ARCH" \
  "$OSTREE_REPO" \
  "$OUTPUT_FLATPAK" \
  org.raivoarchive.reader \
  --runtime-repo=https://flathub.org/repo/flathub.flatpakrepo

ls -lh "$OUTPUT_FLATPAK"
