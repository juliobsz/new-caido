#!/usr/bin/env bash
# Builds one internal test package of the desktop app for the host platform.
#
#   packaging/build-package.sh <output-dir>
#
# Windows (Git Bash), macOS and Linux. Writes into <output-dir>:
#   workbench-desktop-<version>-<commit>-<target>.zip|.tar.gz
#   the same name + .sha256, and BUILD-INFO-<target>.txt
#
# The package is for internal installation testing only: it is unsigned,
# carries no license selection or dependency notices, and must not be
# published. See packaging/README.md.
set -euo pipefail

out=${1:?usage: packaging/build-package.sh <output-dir>}
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
mkdir -p "$out"
out=$(cd "$out" && pwd)

py=python3
command -v "$py" >/dev/null 2>&1 || py=python

host=$(rustc -vV | sed -n 's/^host: //p')
rustc_version=$(rustc -V)
commit=$(git rev-parse HEAD)
short=${commit:0:7}
epoch=$(git log -1 --format=%ct "$commit")
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
format=$(sed -n 's/^pub const PROJECT_FORMAT_VERSION: u32 = \([0-9]*\);/\1/p' \
  crates/workbench-core/src/project/mod.rs)
dirty=$(git status --porcelain --untracked-files=no -- crates Cargo.toml Cargo.lock rust-toolchain.toml)
[ -n "$host" ] && [ -n "$version" ] && [ -n "$format" ]

case "$host" in
  *-windows-*) platform=windows; ext=zip; exe_name=workbench-desktop.exe ;;
  *-apple-darwin) platform=macos; ext=zip; exe_name=workbench-desktop ;;
  *-linux-*) platform=linux; ext=tar.gz; exe_name=workbench-desktop ;;
  *) echo "unsupported host $host" >&2; exit 1 ;;
esac

# Source paths of this checkout and of the Cargo home, in every spelling
# rustc may see, are remapped so the binary refers to neither.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
remaps=("$root=/workbench" "$cargo_home=/cargo")
if [ "$platform" = windows ]; then
  win_root=$(cd "$root" && pwd -W)
  win_home=$(cd "$cargo_home" && pwd -W)
  remaps+=("$win_root=/workbench" "${win_root//\//\\}=/workbench"
           "$win_home=/cargo" "${win_home//\//\\}=/cargo")
fi
flags=${RUSTFLAGS:-}
for remap in "${remaps[@]}"; do
  flags="$flags --remap-path-prefix=$remap"
done

echo "Building $host release at $short (format v$format)"
RUSTFLAGS="$flags" CARGO_PROFILE_RELEASE_STRIP=symbols \
  cargo build --release --locked -p workbench-desktop

target_dir=$(cargo metadata --format-version 1 --no-deps --locked |
  "$py" -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
binary="$target_dir/release/$exe_name"
[ -f "$binary" ]

# The binary must not name the build machine's source or Cargo home paths.
"$py" -I - "$binary" "${remaps[@]%%=*}" <<'PY'
import sys
data = open(sys.argv[1], "rb").read()
leaks = [p for p in sys.argv[2:] if p and p.encode() in data]
if leaks:
    sys.exit(f"binary still names build paths: {leaks}")
print("binary names no build-machine source or Cargo home path")
PY

name="workbench-desktop-$version-$short-$host"
stage="$out/stage-$host"
rm -rf "$stage"
mkdir -p "$stage/$name"
pkg="$stage/$name"

case "$platform" in
  windows)
    cp "$binary" "$pkg/$exe_name"
    ;;
  linux)
    mkdir -p "$pkg/bin"
    cp "$binary" "$pkg/bin/$exe_name"
    chmod 0755 "$pkg/bin/$exe_name"
    ;;
  macos)
    app="$pkg/Workbench Internal Test.app"
    mkdir -p "$app/Contents/MacOS"
    cp "$binary" "$app/Contents/MacOS/$exe_name"
    chmod 0755 "$app/Contents/MacOS/$exe_name"
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleExecutable</key><string>$exe_name</string>
  <key>CFBundleIdentifier</key><string>invalid.workbench.internal-test</string>
  <key>CFBundleName</key><string>Workbench Internal Test</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version+$short</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
    ;;
esac

cat > "$pkg/INTERNAL-TEST-PACKAGE.txt" <<NOTE
Internal test package of the HTTP inspection workbench desktop app.

Not a release. It is unsigned and not notarized, no open-source license has
been selected, and dependency notices are not included. Do not publish or
redistribute it. Use it only for installation and smoke testing with
disposable projects; never with real captures, live credentials or personal
browser profiles.

Installation, removal and the checks run against this package are described
in packaging/README.md at commit $commit.
NOTE

cat > "$pkg/BUILD-INFO.txt" <<INFO
package: $name
version: $version
commit: $commit
source_head: ${PACKAGE_SOURCE_HEAD:-$commit}
source_tree_modified: $([ -n "$dirty" ] && echo yes || echo no)
commit_time_utc: $(date -u -d "@$epoch" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$epoch" +%Y-%m-%dT%H:%M:%SZ)
target: $host
platform: $platform
archive_format: $ext
toolchain: $rustc_version
profile: release, symbols stripped, source paths remapped
archiver: $("$py" -I -c 'import sys, zlib; print(f"python {sys.version.split()[0]}, zlib {zlib.ZLIB_RUNTIME_VERSION}")')
project_format_version: $format
binary: $(case $platform in windows) echo "$exe_name";; linux) echo "bin/$exe_name";; macos) echo "Workbench Internal Test.app/Contents/MacOS/$exe_name";; esac)
binary_bytes: $(wc -c < "$binary" | tr -d ' ')
signed: no
INFO

archive="$out/$name.$ext"
rm -f "$archive" "$archive.sha256"
"$py" -I packaging/make_archive.py "$ext" "$stage" "$archive" "$epoch"
digest=$("$py" -I -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$archive")
printf '%s  %s\n' "$digest" "$name.$ext" > "$archive.sha256"
cp "$pkg/BUILD-INFO.txt" "$out/BUILD-INFO-$host.txt"
rm -rf "$stage"

echo "package: $archive"
echo "sha256: $digest"
echo "bytes: $(wc -c < "$archive" | tr -d ' ')"
