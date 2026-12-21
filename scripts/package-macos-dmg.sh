#!/usr/bin/env bash
# Self-contained macOS .app dylib bundler, ad-hoc code signer, and .dmg packager.
#
# Resolves and copies every non-system Mach-O shared library (e.g. Homebrew's
# libtorrent-rasterbar, OpenSSL 3, Boost) recursively into
# `<App>.app/Contents/Frameworks/`, rewrites all load commands to `@rpath/...`,
# verifies zero `/opt/homebrew` or `/usr/local` references remain via `otool -L`,
# ad-hoc signs the bundle (required on Apple Silicon), and packages a compressed
# UDZO `.dmg` with an `/Applications` drag-and-drop symlink.
#
# Usage:
#   scripts/package-macos-dmg.sh <path/to/Raivo Archive.app> <output.dmg> [Volume Name]

set -euo pipefail

if [[ $# -lt 2 ]]; then
  echo "Usage: $0 <app_bundle_path> <output_dmg_path> [volume_name]" >&2
  exit 2
fi

APP_BUNDLE="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
OUTPUT_DMG="$2"
VOLUME_NAME="${3:-Raivo Archive}"

if [[ ! -d "$APP_BUNDLE" ]]; then
  echo "ERROR: .app bundle not found at: $APP_BUNDLE" >&2
  exit 1
fi

OUTPUT_DIR="$(mkdir -p "$(dirname "$OUTPUT_DMG")" && cd "$(dirname "$OUTPUT_DMG")" && pwd)"
OUTPUT_DMG="${OUTPUT_DIR}/$(basename "$OUTPUT_DMG")"

echo "==> Bundling non-system dylibs into: $APP_BUNDLE/Contents/Frameworks"

python3 - "$APP_BUNDLE" <<'PYEOF'
import os
import plistlib
import shutil
import stat
import subprocess
import sys
from pathlib import Path

app_bundle = Path(sys.argv[1]).resolve()
info_plist = app_bundle / "Contents" / "Info.plist"
macos_dir = app_bundle / "Contents" / "MacOS"
frameworks_dir = app_bundle / "Contents" / "Frameworks"
frameworks_dir.mkdir(parents=True, exist_ok=True)

exe_name = None
if info_plist.is_file():
    with info_plist.open("rb") as f:
        plist = plistlib.load(f)
        exe_name = plist.get("CFBundleExecutable")

if exe_name and (macos_dir / exe_name).is_file():
    main_exe = macos_dir / exe_name
else:
    candidates = [p for p in macos_dir.iterdir() if p.is_file() and os.access(p, os.X_OK)]
    if not candidates:
        raise SystemExit(f"ERROR: No executable found under {macos_dir}")
    main_exe = candidates[0]

print(f"Main executable: {main_exe}")

def run(cmd, check=True):
    res = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if check and res.returncode != 0:
        raise RuntimeError(
            f"Command failed ({res.returncode}): {' '.join(cmd)}\nSTDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}"
        )
    return res

def otool_deps(macho_path: Path):
    res = run(["otool", "-L", str(macho_path)])
    deps = []
    for line in res.stdout.splitlines()[1:]:
        stripped = line.strip()
        if not stripped:
            continue
        dep = stripped.split(" (compatibility version", 1)[0].strip()
        if dep:
            deps.append(dep)
    return deps

def otool_rpaths(macho_path: Path):
    res = run(["otool", "-l", str(macho_path)])
    rpaths = []
    lines = res.stdout.splitlines()
    for i, line in enumerate(lines):
        if "cmd LC_RPATH" in line:
            for j in range(i + 1, min(i + 6, len(lines))):
                s = lines[j].strip()
                if s.startswith("path "):
                    rpaths.append(s[5:].split(" (offset", 1)[0].strip())
                    break
    return rpaths

def is_system_lib(dep: str) -> bool:
    return dep.startswith("/usr/lib/") or dep.startswith("/System/Library/")

def make_writable(path: Path):
    mode = path.stat().st_mode
    path.chmod(mode | stat.S_IWUSR | stat.S_IRUSR | stat.S_IXUSR)

brew_search_dirs = []
for prefix in ("/opt/homebrew", "/usr/local"):
    p = Path(prefix)
    if (p / "lib").is_dir():
        brew_search_dirs.append(p / "lib")
    opt_dir = p / "opt"
    if opt_dir.is_dir():
        for child in sorted(opt_dir.iterdir()):
            lib_dir = child / "lib"
            if lib_dir.is_dir():
                brew_search_dirs.append(lib_dir)

def resolve_dep_source(dep: str, referrer_orig_dir: Path | None) -> Path | None:
    if dep.startswith("/"):
        p = Path(dep)
        if p.exists():
            return p.resolve()
        # Fallback by basename in Homebrew dirs
        name = p.name
    elif dep.startswith("@loader_path/"):
        rel = dep[len("@loader_path/"):]
        if referrer_orig_dir is not None:
            cand = (referrer_orig_dir / rel).resolve()
            if cand.exists():
                return cand
        name = Path(rel).name
    elif dep.startswith("@rpath/"):
        name = Path(dep[len("@rpath/"):]).name
        if (frameworks_dir / name).is_file():
            return (frameworks_dir / name).resolve()
        if referrer_orig_dir is not None:
            cand = (referrer_orig_dir / name).resolve()
            if cand.exists():
                return cand
    elif dep.startswith("@executable_path/"):
        rel = dep[len("@executable_path/"):]
        cand = (macos_dir / rel).resolve()
        if cand.exists():
            return cand
        name = Path(rel).name
    else:
        name = Path(dep).name

    for d in brew_search_dirs:
        cand = d / name
        if cand.exists():
            return cand.resolve()
    return None

# Map bundled filename -> original directory (for resolving transitive @loader_path deps)
bundled_orig_dirs: dict[Path, Path] = {}
processed: set[Path] = set()
queue: list[tuple[Path, Path | None]] = [(main_exe, None)]

while queue:
    target, orig_dir = queue.pop(0)
    if target in processed:
        continue
    processed.add(target)

    make_writable(target)
    deps = otool_deps(target)

    # First line of a dylib's `otool -L` is its own install ID; skip self-ID matches
    self_basename = target.name if target.parent == frameworks_dir else None

    for dep in deps:
        if is_system_lib(dep):
            continue
        dep_basename = Path(dep).name
        if self_basename and dep_basename == self_basename and (
            dep == f"@rpath/{self_basename}" or dep == str(target)
        ):
            continue

        # Already pointing cleanly to our @rpath and bundled?
        dest = frameworks_dir / dep_basename
        if not dest.exists():
            src = resolve_dep_source(dep, orig_dir)
            if src is None:
                raise SystemExit(
                    f"ERROR: Could not locate non-system dylib '{dep}' referenced by {target}"
                )
            print(f"  + Bundling {dep_basename} <- {src}")
            shutil.copy2(src, dest)
            make_writable(dest)
            run(["install_name_tool", "-id", f"@rpath/{dep_basename}", str(dest)])
            if "@loader_path" not in otool_rpaths(dest):
                run(["install_name_tool", "-add_rpath", "@loader_path", str(dest)])
            bundled_orig_dirs[dest] = src.parent
            queue.append((dest, src.parent))

        desired = f"@rpath/{dep_basename}"
        if dep != desired:
            run(["install_name_tool", "-change", dep, desired, str(target)])

# Ensure main executable searches Contents/Frameworks via @rpath
exe_rpaths = otool_rpaths(main_exe)
if "@executable_path/../Frameworks" not in exe_rpaths:
    run(["install_name_tool", "-add_rpath", "@executable_path/../Frameworks", str(main_exe)])

# Strict portability audit: zero Homebrew/MacPorts/local absolute references allowed
audit_targets = [main_exe] + sorted(frameworks_dir.glob("*.dylib"))
bad_refs = []
print("==> Auditing Mach-O load commands:")
for macho in audit_targets:
    deps = otool_deps(macho)
    print(f"  {macho.relative_to(app_bundle)}:")
    for dep in deps:
        print(f"    - {dep}")
        if is_system_lib(dep):
            continue
        if dep.startswith("@rpath/"):
            expected = frameworks_dir / Path(dep[len("@rpath/"):]).name
            if not expected.is_file():
                bad_refs.append((str(macho), f"{dep} (missing from Contents/Frameworks)"))
            continue
        bad_refs.append((str(macho), dep))

if bad_refs:
    print("ERROR: Non-portable dylib references remain after bundling:", file=sys.stderr)
    for m, d in bad_refs:
        print(f"  {m} -> {d}", file=sys.stderr)
    raise SystemExit(1)

print(f"==> Portability check PASSED ({len(audit_targets) - 1} bundled framework dylibs).")
PYEOF

echo "==> Ad-hoc code signing bundled dylibs and .app bundle"
if compgen -G "$APP_BUNDLE/Contents/Frameworks/*.dylib" > /dev/null; then
  for dylib in "$APP_BUNDLE/Contents/Frameworks/"*.dylib; do
    codesign --force --sign - --timestamp=none "$dylib"
  done
fi
codesign --force --deep --sign - --timestamp=none "$APP_BUNDLE"
codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"

echo "==> Creating compressed DMG: $OUTPUT_DMG"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

cp -R "$APP_BUNDLE" "$STAGE_DIR/"
ln -s /Applications "$STAGE_DIR/Applications"
rm -f "$OUTPUT_DMG"

# Retry hdiutil up to 3 times to guard against transient macOS runner 'Resource busy' errors
attempt=1
while true; do
  if hdiutil create \
      -volname "$VOLUME_NAME" \
      -srcfolder "$STAGE_DIR" \
      -ov \
      -format UDZO \
      -imagekey zlib-level=9 \
      "$OUTPUT_DMG"; then
    break
  fi
  if [[ $attempt -ge 3 ]]; then
    echo "ERROR: hdiutil create failed after $attempt attempts" >&2
    exit 1
  fi
  echo "hdiutil create attempt $attempt failed; retrying in 5s..."
  sleep 5
  attempt=$((attempt + 1))
done

hdiutil verify "$OUTPUT_DMG"
ls -lh "$OUTPUT_DMG"
