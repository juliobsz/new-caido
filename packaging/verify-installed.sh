#!/usr/bin/env bash
# Installs an internal test package into fresh directories and runs the
# shipped smoke entry points against the installed binary only.
#
#   packaging/verify-installed.sh <package-archive> <results-dir>
#
# Needs no source checkout, Rust toolchain or build directory: only the
# archive, the platform's own unpack tool (Expand-Archive, ditto or tar),
# python3 for checksums, and on Linux an X server (Xvfb via xvfb-run) with
# the runtime libraries listed in packaging/README.md.
#
# Every launch uses an in-memory credential store (--smoke-trust-memory), a
# fresh HOME/XDG profile and disposable projects, so no OS keychain entry,
# browser profile or real project is touched. The install is removed and
# reinstalled to a second location before reopening the projects.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
archive=${1:?usage: verify-installed.sh <package-archive> <results-dir>}
results=${2:?usage: verify-installed.sh <package-archive> <results-dir>}
archive=$(cd "$(dirname "$archive")" && pwd)/$(basename "$archive")
mkdir -p "$results"
results=$(cd "$results" && pwd)
logs="$results/logs"
mkdir -p "$logs"
summary="$results/summary.txt"
: > "$summary"

py=python3
command -v "$py" >/dev/null 2>&1 || py=python
record() { printf '%s: %s\n' "$1" "$2" | tee -a "$summary"; }
fail() { record result "FAILED: $*"; exit 1; }

case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) platform=windows ;;
  Darwin) platform=macos ;;
  Linux) platform=linux ;;
  *) echo "unsupported OS $(uname -s)" >&2; exit 1 ;;
esac

# --- fresh, disposable profile ---------------------------------------------
base=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/wb-install-XXXXXX")
profile="$base/profile"
work="$base/work"
projects="$base/projects"
mkdir -p "$profile" "$work" "$projects"
export HOME="$profile"
export XDG_CONFIG_HOME="$profile/.config" XDG_DATA_HOME="$profile/.local/share"
export XDG_CACHE_HOME="$profile/.cache" XDG_STATE_HOME="$profile/.local/state"
if [ "$platform" = windows ]; then
  export USERPROFILE="$(cd "$profile" && pwd -W)"
  export APPDATA="$USERPROFILE\\AppData\\Roaming" LOCALAPPDATA="$USERPROFILE\\AppData\\Local"
fi
unset RUST_BACKTRACE CARGO_TARGET_DIR CARGO_BUILD_BUILD_DIR || true
cd "$work"

record package "$(basename "$archive")"
record package_sha256 "$("$py" -I -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$archive")"
record package_bytes "$(wc -c < "$archive" | tr -d ' ')"
record os "$(uname -s) $(uname -r)"
record machine "$(uname -m)"
if [ "$platform" = windows ]; then
  record os_detail "$(powershell -NoProfile -Command '(Get-CimInstance Win32_OperatingSystem).Caption + " " + (Get-CimInstance Win32_OperatingSystem).Version + " " + $env:PROCESSOR_ARCHITECTURE' | tr -d '\r')"
elif [ "$platform" = macos ]; then
  record os_detail "$(sw_vers -productName) $(sw_vers -productVersion) $(uname -m)"
else
  record os_detail "$(. /etc/os-release && echo "$PRETTY_NAME") $(uname -m)"
fi
record runner_image "${ImageOS:-local} ${ImageVersion:-}"

# --- install -----------------------------------------------------------------
install_to() {
  local dest=$1
  mkdir -p "$dest"
  case "$platform" in
    windows)
      powershell -NoProfile -Command "Expand-Archive -LiteralPath '$(cygpath -w "$archive")' -DestinationPath '$(cygpath -w "$dest")'"
      find "$dest" -name workbench-desktop.exe -type f | head -1
      ;;
    macos)
      ditto -x -k "$archive" "$dest"
      find "$dest" -path '*.app/Contents/MacOS/workbench-desktop' -type f | head -1
      ;;
    linux)
      tar -xzf "$archive" -C "$dest"
      find "$dest" -path '*/bin/workbench-desktop' -type f | head -1
      ;;
  esac
}

start=$(date +%s)
exe=$(install_to "$base/install-1")
[ -n "$exe" ] && [ -f "$exe" ] || fail "no binary after unpacking"
record install_seconds "$(( $(date +%s) - start ))"
record installed_binary "${exe#"$base"/}"
case "$exe" in
  */target/*|*/crates/*) fail "installed binary resolves inside a build tree: $exe" ;;
esac
[ -x "$exe" ] || [ "$platform" = windows ] || fail "installed binary is not executable"
pkgdir=$(dirname "$exe")
info=$(find "$base/install-1" -name BUILD-INFO.txt -type f | head -1)
[ -f "$info" ] || fail "BUILD-INFO.txt missing"
cp "$info" "$results/BUILD-INFO.txt"
record package_commit "$(sed -n 's/^commit: //p' "$info")"
record package_source_head "$(sed -n 's/^source_head: //p' "$info")"
record package_target "$(sed -n 's/^target: //p' "$info")"
record package_format_version "$(sed -n 's/^project_format_version: //p' "$info")"
find "$base/install-1" -type f | sed "s|^$base/install-1/||" | sort > "$results/package-contents.txt"
record package_files "$(wc -l < "$results/package-contents.txt" | tr -d ' ')"

case "$platform" in
  linux) ldd "$exe" > "$results/runtime-dependencies.txt" 2>&1 || true
         if grep -q 'not found' "$results/runtime-dependencies.txt"; then fail "missing shared libraries"; fi ;;
  macos) otool -L "$exe" > "$results/runtime-dependencies.txt" 2>&1 || true
         codesign -dv "$exe" > "$results/codesign.txt" 2>&1 || true ;;
  windows) "$py" -I "$here/pe_imports.py" "$exe" > "$results/runtime-dependencies.txt" ||
             fail "could not read the executable's DLL imports" ;;
esac
record runtime_dependencies "$(tr '\n' ' ' < "$results/runtime-dependencies.txt" | cut -c1-400)"

launch() {
  if [ "$platform" = linux ]; then
    xvfb-run -a -s "-screen 0 1920x1080x24" "$exe" "$@"
  else
    "$exe" "$@"
  fi
}

# Runs one smoke, keeps its log, and fails unless it exits 0 and every
# pattern matches.
check() {
  local name=$1; shift
  local args=() patterns=() seen_sep=0
  for a in "$@"; do
    if [ "$a" = "--" ]; then seen_sep=1; continue; fi
    if [ $seen_sep -eq 0 ]; then args+=("$a"); else patterns+=("$a"); fi
  done
  local t0 status=0
  t0=$(date +%s)
  launch "${args[@]}" > "$logs/$name.log" 2>&1 || status=$?
  [ "$status" -eq 0 ] || fail "$name exited $status (see logs/$name.log)"
  for p in "${patterns[@]}"; do
    grep -qE -- "$p" "$logs/$name.log" || fail "$name: missing /$p/"
  done
  if grep -qE 'CHECK FAILED|first hex row|00 01 02 03 04 05 06 07' "$logs/$name.log"; then
    fail "$name: failed check or leaked body bytes"
  fi
  record "check_$name" "passed in $(( $(date +%s) - t0 ))s"
}

mem=--smoke-trust-memory

# 1. Help and first window.
"$exe" --help > "$logs/help.log" 2>&1 || fail "--help exited non-zero"
grep -q '^Usage: workbench-desktop' "$logs/help.log" || fail "--help printed no usage"
record check_help passed
check launch --smoke-launch $mem -- 'window ready .*first_frame_painted=true'
record launch_diagnostics "$(grep -o 'window ready (.*)' "$logs/launch.log" | head -1)"

# 2. Create, reopen, refuse to overwrite.
p_new="$projects/created.wbproj"
check create --smoke-launch $mem --create "$p_new" -- 'project=open id=[0-9a-f]{32} format=v[0-9]+'
created=$(grep -oE 'project=open id=[0-9a-f]{32} format=v[0-9]+' "$logs/create.log" | head -1)
check reopen --smoke-launch $mem --open "$p_new" -- "$created"
before=$("$py" -I -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$p_new")
if launch --smoke-launch $mem --create "$p_new" > "$logs/create-over.log" 2>&1; then
  fail "create over an existing project succeeded"
fi
after=$("$py" -I -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$p_new")
[ "$before" = "$after" ] || fail "refused create changed the existing project"
record check_create_refuses_existing passed
record project_format "$created"

# 3. Loopback HTTP/1.1 capture, then reopen in a fresh process.
p_cap="$projects/capture.wbproj"
check capture --smoke-launch $mem --create "$p_cap" --smoke-capture -- \
  'capture: listening on http://127\.0\.0\.1:' \
  'capture: live history row=0 seq=1 .*status=201 .* bytes=256 history_body_chunks=0' \
  'capture: check: Stop while project open released 127\.0\.0\.1:'
check capture_reopen --smoke-launch $mem --open "$p_cap" --smoke-row 0 -- \
  'history paged: pages=1 rows=1 ' \
  'selected row=0 seq=1 .*status=201 state=complete' \
  'body window: offset=0x0 len=256 '

# 4. Stop mid-stream, then reopen without crash recovery.
p_int="$projects/interrupt.wbproj"
check interrupt --smoke-launch $mem --create "$p_int" --smoke-interrupt -- \
  'interrupt: stopped mid-stream: row=0 state=interrupted category=shutdown committed=4096 ' \
  'interrupt: check: Stop mid-stream released 127\.0\.0\.1:'
check interrupt_reopen --smoke-launch $mem --open "$p_int" --smoke-row 0 -- \
  'selected row=0 seq=1 .*status=200 state=interrupted' \
  'body window: offset=0x0 len=4096 '
if grep -q recovered "$logs/interrupt_reopen.log"; then fail "interrupt reopen needed recovery"; fi

# 5. Project CA create, public export and regenerate (in-memory key store).
p_ca="$projects/trust.wbproj"
ca="$projects/product-ca.crt"
check trust --smoke-launch $mem --create "$p_ca" --smoke-trust --smoke-export "$ca" -- \
  'trust: created gen=1 ' 'trust: exported gen=1 public PEM ' 'trust: regenerated gen=2 '
grep -q 'BEGIN CERTIFICATE' "$ca" || fail "exported CA is not a PEM certificate"
if grep -q 'PRIVATE KEY' "$ca"; then fail "exported CA contains a private key"; fi
record check_ca_export_public_only passed

# 6. Selected-host HTTPS inspection against owned loopback origins.
p_https="$projects/inspect.wbproj"
check inspect --smoke-launch $mem --create "$p_https" --smoke-inspect -- \
  'inspect: project CA #1 ready' \
  'inspect: unrelated roots -> client got 502 category=unknown_issuer' \
  'inspect: check: diagnostics carry no payload, secret header or key material' \
  'inspect: Stop released '

# 7. Remove the install, reinstall elsewhere, reopen the same evidence.
rm -rf "$base/install-1"
[ ! -e "$exe" ] || fail "uninstall left the binary"
record check_uninstall "install directory removed; projects kept"
exe=$(install_to "$base/install-2")
[ -n "$exe" ] && [ -f "$exe" ] || fail "reinstall produced no binary"
check reinstall_capture_reopen --smoke-launch $mem --open "$p_cap" --smoke-row 0 -- \
  'selected row=0 seq=1 .*status=201 state=complete' 'body window: offset=0x0 len=256 '
check reinstall_interrupt_reopen --smoke-launch $mem --open "$p_int" --smoke-row 0 -- \
  'selected row=0 seq=1 .*status=200 state=interrupted'

# What the runs left in the disposable profile (expected: nothing or caches).
(cd "$profile" && find . -mindepth 1 | sort) > "$results/profile-after.txt"
record profile_entries_after "$(wc -l < "$results/profile-after.txt" | tr -d ' ')"
rm -rf "$base/install-2"
record result passed
