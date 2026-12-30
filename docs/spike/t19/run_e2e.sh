#!/usr/bin/env bash
# F17 T19 S24 headless E2E harness (measurement only).
#
# Runs one oh-shell release binary inside a fully private session, exactly
# like the F13 benchmark recipe: private HOME, a private dbus-run-session
# bus, a virtual KWin compositor, no real outputs, no screenshots, and no
# contact with the user's live session (its oh-shell, pactl or config are
# never touched).
#
# Usage: run_e2e.sh <shell-binary> <mode> <seconds> [results-dir]
#   mode idle   — the shell alone (no MPRIS players, no self-drive).
#   mode media  — two browser-like players `Playing`, emitting the 1 Hz
#                 PropertiesChanged cadence (tests/mpris_load.rs).
#   mode drawer — media players PLUS the OH_SHELL_TEST_DRAWER dashboard
#                 open/close cycles (memory after use).
#
# Outputs, in $4 (default: a directory next to the script):
#   samples.csv  — 1 Hz rows: uptime,rss_kb,pss_kb,threads,utime_ticks,ctx
#   shell.err    — the shell's stderr
#   summary.txt  — aggregate numbers (idle median PSS, peak, CPU %).
set -u

BIN=${1:?shell binary}; MODE=${2:?mode}; SECS=${3:?seconds}
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${4:-$HERE/results-$(basename "$BIN")-$MODE}
SANDBOX=$(mktemp -d /tmp/oh-t19-e2e.XXXXXX)
mkdir -p "$SANDBOX/home/.config" "$OUT"
cp "$HERE/config.toml" "$SANDBOX/home/.config/config.toml" 2>/dev/null || \
  cp "$(dirname "$HERE")/config.toml" "$SANDBOX/home/.config/config.toml"

SHELL_PID=""
cleanup() {
  [ -n "$SHELL_PID" ] && kill "$SHELL_PID" 2>/dev/null
  pkill -f "kwin_wayland.*wayland-t19" 2>/dev/null
  pkill -f "mpris_load" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

inner() {
  export HOME="$SANDBOX/home"
  # The fake players build/run through rustup, whose toolchain lives under
  # the REAL home; pin them before the sandboxed HOME hides it.
  export RUSTUP_HOME="${REAL_RUSTUP_HOME:?}"
  export CARGO_HOME="${REAL_CARGO_HOME:?}"
  export XDG_CONFIG_HOME="$HOME/.config"
  export XDG_DATA_HOME="$HOME/.local/share"
  export XDG_CACHE_HOME="$HOME/.cache"
  export OH_SHELL_CONFIG="$SANDBOX/home/.config/config.toml"
  export WAYLAND_DISPLAY=wayland-t19
  mkdir -p "$XDG_DATA_HOME" "$XDG_CACHE_HOME"

  kwin_wayland --virtual --socket wayland-t19 >/dev/null 2>"$OUT/kwin.err" &
  for _ in $(seq 1 50); do
    [ -S "$XDG_RUNTIME_DIR/wayland-t19" ] && break; sleep 0.2
  done

  if [ "$MODE" != idle ]; then
    OH_T19_SECONDS=$((SECS + 20)) \
      cargo test --test mpris_load -- --ignored --nocapture serve_two_brave_like_players \
      >"$OUT/players.log" 2>&1 &
  fi
  sleep 1

  if [ -n "${WAYLAND_DEBUG:-}" ]; then
    WAYLAND_DEBUG=1 "$BIN" 2>"$OUT/shell-wldbg.log" &
  else
    "$BIN" 2>"$OUT/shell.err" &
  fi
  SHELL_PID=$!
  sleep 1.5

  # 1 Hz sampler: RSS, PSS, threads, CPU ticks, context switches.
  echo "t,rss_kb,pss_kb,threads,utime_ticks,ctx" > "$OUT/samples.csv"
  T0=$(date +%s.%N)
  C0=$(awk '{print $14+$15}' "/proc/$SHELL_PID/stat")
  K0=$(grep ctxt "/proc/$SHELL_PID/status" | head -1 | awk '{print $2}')
  for i in $(seq 0 "$SECS"); do
    NOW=$(date +%s.%N)
    T=$(echo "$NOW $T0" | awk '{printf "%.0f", $1-$2}')
    RSS=$(awk '/VmRSS/{print $2}' "/proc/$SHELL_PID/status")
    PSS=$(awk '/^Pss:/{print $2}' "/proc/$SHELL_PID/smaps_rollup")
    THR=$(awk '/Threads/{print $2}' "/proc/$SHELL_PID/status")
    C=$(awk '{print $14+$15}' "/proc/$SHELL_PID/stat")
    K=$(grep ctxt "/proc/$SHELL_PID/status" | head -1 | awk '{print $2}')
    echo "$T,$RSS,$PSS,$THR,$((C-C0)),$((K-K0))" >> "$OUT/samples.csv"
    C0=$C; K0=$K
    sleep 1
  done

  # End-state maps: what stays resident after the final close.
  pmap -x "$SHELL_PID" > "$OUT/pmap.txt" 2>/dev/null || cat "$SHELL_PID"/smaps > /dev/null 2>&1

  kill "$SHELL_PID" 2>/dev/null
  wait "$SHELL_PID" 2>/dev/null
}

dbus-run-session -- bash -c "$(declare -f inner cleanup); SANDBOX=$SANDBOX OUT=$OUT MODE=$MODE SECS=$SECS BIN=$BIN REAL_RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup} REAL_CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}; inner"
rc=$?

# Summary: idle median PSS (rows after settle), peak PSS/RSS, mean CPU %.
python3 - "$OUT" "$SECS" <<'PY' > "$OUT/summary.txt"
import sys, statistics, csv
out, secs = sys.argv[1], int(sys.argv[2])
rows = list(csv.DictReader(open(out + "/samples.csv")))
nums = lambda k: [float(r[k]) for r in rows if r[k]]
pss, rss, thr = nums("pss_kb"), nums("rss_kb"), nums("threads")
cpu = [float(r["utime_ticks"]) for r in rows]
ctx = [float(r["ctx"]) for r in rows]
settle = rows[min(10, len(rows)-1):]
print(f"rows            : {len(rows)} (1 Hz over {secs}s)")
print(f"PSS idle median : {statistics.median(nums_pss) if (nums_pss:=nums('pss_kb')[10:]) else 0:.0f} kB")
print(f"PSS min/median/max: {min(pss):.0f} / {statistics.median(pss):.0f} / {max(pss):.0f} kB")
print(f"RSS min/median/max: {min(rss):.0f} / {statistics.median(rss):.0f} / {max(rss):.0f} kB")
print(f"threads min/max : {min(thr):.0f} / {max(thr):.0f}")
print(f"CPU total       : {sum(cpu)} ticks = {sum(cpu)*10/ (secs+1):.1f}%-core-equivalent over {secs+1}s wall")
print(f"CPU mean/window : {statistics.mean(cpu)*10:.1f}% per 1s window (max {max(cpu)*10:.0f}%)")
print(f"wakeups/s (ctx) : {statistics.mean(ctx):.1f}")
PY
cat "$OUT/summary.txt"
exit $rc
