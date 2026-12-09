#!/usr/bin/env bash
# Linux interaction evidence for the M0.1 trial window, in a disposable X session.
#
# 1. HiDPI: sets Xft.dpi (the setting desktops publish for scaling) to 96, 144
#    and 192, runs a short qualification in the real window at each, and
#    captures a screenshot of the window mid-run.
# 2. Orca: starts the AT-SPI bus and Orca with its debug log, drives the
#    history-to-detail path with X keystrokes (xdotool, XTEST), and extracts
#    the SPEECH OUTPUT lines Orca generated.
#
# Usage: linux-orca-hidpi.sh <exe> <out-dir>   (expects DISPLAY to be unset)
set -u
EXE=$(realpath "$1")
OUT=$(realpath -m "$2")
mkdir -p "$OUT"
log() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$OUT/steps.log"; }

export DISPLAY=:99
Xvfb :99 -screen 0 1920x1080x24 -nolisten tcp >"$OUT/xvfb.log" 2>&1 &
XVFB=$!
sleep 2
openbox >"$OUT/openbox.log" 2>&1 &
sleep 1

window_id() {
  for _ in $(seq 1 60); do
    wid=$(xdotool search --name "M0.1 trial" 2>/dev/null | head -1)
    [ -n "$wid" ] && { echo "$wid"; return 0; }
    sleep 0.5
  done
  return 1
}

# ---- HiDPI -------------------------------------------------------------------
for dpi in 96 144 192; do
  echo "Xft.dpi: $dpi" | xrdb -merge
  log "hidpi: Xft.dpi=$(xrdb -query | grep Xft.dpi)"
  "$EXE" --qualify 40 --out "$OUT/hidpi-$dpi" >"$OUT/hidpi-$dpi.log" 2>&1 &
  pid=$!
  if wid=$(window_id); then
    sleep 12
    xwininfo -id "$wid" >"$OUT/hidpi-$dpi-xwininfo.txt" 2>&1
    import -window root "$OUT/hidpi-$dpi.png" 2>>"$OUT/steps.log"
    log "hidpi $dpi: screenshot taken, $(grep -E 'Width|Height' "$OUT/hidpi-$dpi-xwininfo.txt" | tr -s ' ' | tr '\n' ' ')"
  else
    log "hidpi $dpi: window did not appear"
  fi
  wait "$pid"; log "hidpi $dpi: exit $?"
  grep -E '"display_scale_factor"|"window_size_logical"|"gpu"' "$OUT/hidpi-$dpi/qualification.json" 2>/dev/null | tee -a "$OUT/steps.log"
done
echo "Xft.dpi: 96" | xrdb -merge

# ---- Orca --------------------------------------------------------------------
cat >"$OUT/orca-session.sh" <<'EOS'
#!/usr/bin/env bash
set -u
OUT=$1; EXE=$2
log() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$OUT/steps.log"; }
/usr/libexec/at-spi-bus-launcher --launch-immediately >"$OUT/atspi.log" 2>&1 &
sleep 2
gsettings set org.gnome.desktop.a11y.applications screen-reader-enabled true 2>>"$OUT/steps.log"
gsettings set org.gnome.desktop.interface toolkit-accessibility true 2>>"$OUT/steps.log"
orca --version | tee -a "$OUT/steps.log"
orca --replace --debug-file="$OUT/orca-debug.log" >"$OUT/orca-stdout.log" 2>&1 &
ORCA=$!
sleep 8
log "orca running: $(kill -0 $ORCA 2>/dev/null && echo yes || echo no)"
"$EXE" >"$OUT/app-orca.log" 2>&1 &
APP=$!
wid=""
for _ in $(seq 1 60); do wid=$(xdotool search --name "M0.1 trial" | head -1); [ -n "$wid" ] && break; sleep 0.5; done
log "app window: ${wid:-none}"
xdotool windowactivate --sync "$wid" 2>>"$OUT/steps.log" || xdotool windowfocus --sync "$wid"
sleep 3
k() { log "key: $*"; xdotool key --clearmodifiers "$@"; sleep 1.5; }
echo "=== MARK start" >>"$OUT/orca-debug.log"
k ctrl+l
log "type: status:404"; xdotool type --delay 60 "status:404"; sleep 1
k Return
k Tab
k Down; k Down; k Down
k ctrl+2
k shift+Down
k ctrl+c
log "clipboard: $(xclip -o -selection clipboard 2>&1 | head -c 200)"
k ctrl+t
k shift+Tab
sleep 2
kill $APP; sleep 1; kill $ORCA 2>/dev/null
EOS
chmod +x "$OUT/orca-session.sh"
dbus-run-session -- "$OUT/orca-session.sh" "$OUT" "$EXE"
grep -E "SPEECH OUTPUT|BRAILLE LINE" "$OUT/orca-debug.log" >"$OUT/orca-speech.txt" 2>/dev/null
log "orca speech lines: $(wc -l <"$OUT/orca-speech.txt")"
grep -c "workbench\|Exchange\|History filter" "$OUT/orca-speech.txt" | xargs -I{} echo "lines naming the app: {}" | tee -a "$OUT/steps.log"
kill $XVFB 2>/dev/null
exit 0
