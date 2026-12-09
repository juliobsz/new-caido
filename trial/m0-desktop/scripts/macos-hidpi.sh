#!/usr/bin/env bash
# macOS HiDPI probe for the M0.1 trial window on a disposable session.
# Lists display modes with displayplacer, switches to a scaled (HiDPI) mode if
# the display offers one, runs a short qualification in the real window, and
# screenshots it. Records the blocker when no scaled mode exists.
#
# Usage: macos-hidpi.sh <exe> <out-dir>
set -u
EXE=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
OUT=$2
mkdir -p "$OUT"
log() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$OUT/steps.log"; }

run_at() {
  label=$1
  "$EXE" --qualify 40 --out "$OUT/$label" >"$OUT/$label.log" 2>&1 &
  pid=$!
  sleep 15
  screencapture -x "$OUT/$label.png" 2>>"$OUT/steps.log" && log "$label: screenshot $(sips -g pixelWidth -g pixelHeight "$OUT/$label.png" | tail -2 | tr -s ' ' | tr '\n' ' ')"
  wait $pid; log "$label: exit $?"
  grep -E '"display_scale_factor"|"window_size_logical"' "$OUT/$label/qualification.json" 2>/dev/null | tee -a "$OUT/steps.log"
}

system_profiler SPDisplaysDataType >"$OUT/displays-before.txt" 2>&1
displayplacer list >"$OUT/displayplacer-list.txt" 2>&1
log "displayplacer modes: $(grep -c 'mode [0-9]*:' "$OUT/displayplacer-list.txt"); scaled modes: $(grep -c 'scaling:on' "$OUT/displayplacer-list.txt")"
run_at scale-default

id=$(grep -m1 '^Persistent screen id:' "$OUT/displayplacer-list.txt" | awk '{print $4}')
current=$(grep -m1 '^displayplacer "id:' "$OUT/displayplacer-list.txt" | sed 's/^displayplacer //')
mode=$(grep -E 'mode [0-9]+:.*scaling:on' "$OUT/displayplacer-list.txt" | head -1 | sed -E 's/^ *mode ([0-9]+):.*/\1/')
if [ -n "$id" ] && [ -n "$mode" ]; then
  log "switching screen $id to scaled mode $mode: $(grep -E "mode $mode:" "$OUT/displayplacer-list.txt")"
  displayplacer "id:$id mode:$mode" 2>&1 | tee -a "$OUT/steps.log"
  sleep 4
  system_profiler SPDisplaysDataType >"$OUT/displays-scaled.txt" 2>&1
  run_at scale-hidpi
  [ -n "$current" ] && eval "displayplacer $current" 2>&1 | tee -a "$OUT/steps.log"
else
  log "blocker: no scaled (HiDPI) display mode available on this display (screen id '${id:-none}')"
fi
exit 0
