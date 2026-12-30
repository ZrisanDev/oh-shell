#!/usr/bin/env bash
# Headless tests for scripts/oh-shell-setup — the managed sway include.
#
# Contract under test (run entirely inside temp HOME/XDG_CONFIG_HOME
# homes under /tmp; never touches the real ~/.config, installs nothing,
# needs no compositor):
#
#   1. Every bindsym/bindcode flag in the generated
#      ~/.config/oh-shell/sway.conf is inside sway's valid flag set —
#      upstream sway/commands/bind.c (identical in 1.10, 1.11 and 1.12)
#      accepts exactly: --release --locked --inhibited --whole-window
#      --border --to-code --exclude-titlebar --input-device=<dev>
#      --no-warn --no-repeat. There is NO --repeat: sway.5.scd says
#      "Unless the flag --no-repeat is set, the command will be run
#      repeatedly when the key is held", i.e. key repeat is the DEFAULT
#      and only --no-repeat disables it. An unknown flag falls through
#      the option loop to the key parser and sway rejects the config
#      with `Unknown key or button '<flag>'` (sway -C included).
#      Beyond being valid, EVERY generated binding must carry --no-warn:
#      the include is sourced after the user's config, distro defaults
#      often already bind Mod4+d, Print and the media/volume keys, and
#      sway would otherwise raise a swaynag "overwriting binding"
#      warning for each re-bound key on reload (sway-bind(5):
#      --no-warn = don't warn when the binding is overwritten).
#   2. A strict sway (a fake binary on PATH implementing the same flag
#      scan and include following) accepts the whole config after the
#      run, and a second run is idempotent (no new backups).
#   3. When sway IS present and CAN run here, and `sway -C` fails on a
#      real config — whether the error is ours (fail-after-baseline
#      mode) or pre-existing (fail-config mode) — the run stops with
#      exit 2, reports sway's errors, rolls its sway changes back (user
#      config byte-identical, files it created removed, seeded copy
#      dropped, no setup-state record) and says so on stderr.
#   3b. When sway is present but the ENVIRONMENT cannot run it — every
#      invocation fails even for a known-good empty config, the laptop's
#      "[libseat] No backend was able to open a seat" shape (always-fail
#      mode) — that environment failure is NOT an invalid config: the
#      run skips validation with a clear note, KEEPS its edits and exits
#      0. (The probe runs sway -C on /dev/null, so the fake sees an
#      empty config there.)
#   4. --dry-run writes nothing.
#   5. With sway absent, validation is skipped and the run still exits 0.
#      (Soft-skipped on machines that really do have sway on PATH.)
#   6. The wallpapers folder ~/oh-shell/wallpapers: created by apply (the
#      default folder the >wallpaper carousel scans, S26), not created by
#      --dry-run, and never removed — not even by --revert when it holds
#      the user's images.
#
# Run: bash tests/sway_setup_test.sh

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
SETUP="$ROOT/scripts/oh-shell-setup"
PRESET="$ROOT/src/caelestia_ink.toml"   # the packaged preset's repo copy

WORK="$(mktemp -d /tmp/oh-shell-setup-test.XXXXXX)"
ETC="$WORK/etc"                          # fake /etc/sway/config
SHIM="$WORK/bin"                         # fake sway lives here
FAILURES=0
mkdir -p "$ETC" "$SHIM"

pass() { printf 'ok  - %s\n' "$*"; }
fail() { printf 'FAIL - %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
scenario() { printf '\n== %s\n' "$*"; }

cleanup() { rm -rf -- "$WORK"; }
trap cleanup EXIT

# ---------------------------------------------------------------------------
# The valid bindsym flag set — from upstream sway/commands/bind.c
# (sway 1.10/1.11/1.12 are identical; --repeat is absent in all of them).
# ---------------------------------------------------------------------------
# check_bindsym_flags FILE... — reject any bindsym/bindcode/(un)bindsym
# flag outside sway's valid set. Independent of the fake sway: the test
# owns the contract, the fake sway mirrors it.
check_bindsym_flags() {
  local violations="" file line flag ok
  for file in "$@"; do
    while IFS= read -r line; do
      case $line in \#*) continue ;; esac
      case $line in *bindsym*|*bindcode*) ;; *) continue ;; esac
      set -f; set -- $line; set +f
      case ${1:-} in
        bindsym|bindcode|unbindsym|unbindcode) ;;
        *) continue ;;
      esac
      shift
      for flag in "$@"; do
        case $flag in --*) ;; *) break ;; esac   # key combo reached
        case $flag in
          --release|--locked|--inhibited|--whole-window|--border|\
          --to-code|--exclude-titlebar|--no-warn|--no-repeat|\
          --input-device=*) ok=1 ;;
          *) ok=0 ;;
        esac
        [ "$ok" = 1 ] || violations="$violations
  $file: $flag"
      done
    done < "$file"
  done
  if [ -n "$violations" ]; then
    printf 'bindsym flags outside sway%s valid set (sway/commands/bind.c):\n%s\n' \
      "'s" "$violations" >&2
    return 1
  fi
  return 0
}

# check_no_warn FILE... — every generated binding must carry --no-warn
# as its first flag, so keys the user's config already binds (Mod4+d,
# Print, media/volume on distro configs) are overridden silently instead
# of raising sway's swaynag "overwriting binding" warning on reload.
check_no_warn() {
  local violations="" file line
  for file in "$@"; do
    while IFS= read -r line; do
      case $line in \#*) continue ;; esac
      set -f; set -- $line; set +f
      case ${1:-} in
        bindsym|bindcode) ;;
        *) continue ;;
      esac
      shift
      [ "${1:-}" = --no-warn ] || violations="$violations
  $file: $line"
    done < "$file"
  done
  if [ -n "$violations" ]; then
    printf 'bindings missing --no-warn (would trigger sway overwriting-binding warnings):\n%s\n' \
      "$violations" >&2
    return 1
  fi
  return 0
}

# ---------------------------------------------------------------------------
# Fake /etc/sway/config and a fake sway binary implementing `sway -C`.
# OH_FAKE_SWAY_MODE: strict | always-fail | fail-after-baseline.
# ---------------------------------------------------------------------------
make_system_sway_config() {
  cat > "$ETC/sway-config" <<'EOF'
# system default sway config (test fixture)
set $mod Mod4
exec dunst
bar {
    position top
}
EOF
}

make_fake_sway() {
  cat > "$SHIM/sway" <<'EOF'
#!/bin/sh
# Test double for sway(1): implements `sway -C -c <file>` only. Scans
# bindsym/bindcode flags against sway's real accepted option set
# (upstream sway/commands/bind.c), follows `include` lines with ~
# expansion, and can be forced to fail via OH_FAKE_SWAY_MODE.
set -u
mode=${OH_FAKE_SWAY_MODE:-strict}
seen="$(mktemp /tmp/fake-sway-seen.XXXXXX)"
trap 'rm -f "$seen"' EXIT

scan() {
  f=$1
  case ":$(cat "$seen"):" in *":$f:"*) return 0 ;; esac
  printf '%s\n' "$f" >> "$seen"
  if ! awk '
    $1 !~ /^#$/ && ($1 == "bindsym" || $1 == "bindcode" ||
                    $1 == "unbindsym" || $1 == "unbindcode") {
      for (i = 2; i <= NF; i++) {
        if ($i !~ /^-/) break
        ok = ($i == "--release" || $i == "--locked" || $i == "--inhibited" ||
              $i == "--whole-window" || $i == "--border" || $i == "--to-code" ||
              $i == "--exclude-titlebar" || $i == "--no-warn" ||
              $i == "--no-repeat" || index($i, "--input-device=") == 1)
        if (!ok) {
          printf "%s:%d: Error: Unknown key or button `%s`\n", FILENAME, NR, $i
          bad = 1
        }
      }
    }
    END { exit (bad ? 1 : 0) }
  ' "$f"; then
    return 1
  fi
  incs="$(mktemp /tmp/fake-sway-inc.XXXXXX)"
  awk -v home="${HOME:?HOME must be set}" '
    $1 == "include" { p = $2; if (index(p, "~/") == 1) p = home substr(p, 2); print p }
  ' "$f" > "$incs"
  while IFS= read -r inc; do
    if [ ! -f "$inc" ]; then
      printf 'fake-sway: include target missing: %s\n' "$inc" >&2
      rm -f "$incs"; return 1
    fi
    if ! scan "$inc"; then rm -f "$incs"; return 1; fi
  done < "$incs"
  rm -f "$incs"
  return 0
}

[ "${1:-}" = "-C" ] || { printf 'fake-sway: only sway -C is implemented\n' >&2; exit 64; }
shift
[ "${1:-}" = "-c" ] || { printf 'fake-sway: expected -c <file>\n' >&2; exit 64; }
shift
cfg=${1:?fake-sway: missing config path}

# An empty config is the probe's known-good input: modes use it to
# distinguish "the environment cannot run sway -C at all" (fails even
# here) from "the config is invalid" (only real configs fail).
probe_input() { [ ! -s "$cfg" ]; }

if [ "$mode" = always-fail ]; then
  # The laptop's environment failure: sway -C cannot run here at all —
  # it dies opening a seat/backend before ever judging the config.
  printf '%s\n' '[libseat] No backend was able to open a seat' >&2
  printf '%s\n' 'Unable to create backend' >&2
  exit 1
fi
if [ "$mode" = fail-config ]; then
  # The environment is fine (the empty probe passes) but every REAL
  # config is invalid: a pre-existing invalid config, never ours.
  if probe_input; then exit 0; fi
  printf '%s\n' 'fake-sway: injected config rejection (OH_FAKE_SWAY_MODE=fail-config)' >&2
  exit 1
fi
if [ "$mode" = fail-after-baseline ]; then
  # First REAL-config invocation (the setup script's baseline check)
  # passes; every later real-config invocation fails, simulating an
  # edit-introduced error. The empty probe always passes.
  if probe_input; then exit 0; fi
  if [ -e "${OH_FAKE_SWAY_COUNT:?OH_FAKE_SWAY_COUNT must be set}" ]; then
    printf '%s\n' 'fake-sway: injected post-edit validation failure (OH_FAKE_SWAY_MODE=fail-after-baseline)' >&2
    exit 1
  fi
  printf 'baseline\n' > "${OH_FAKE_SWAY_COUNT}"
fi

if scan "$cfg"; then exit 0; fi
printf 'fake-sway: config invalid\n' >&2
exit 1
EOF
  chmod +x "$SHIM/sway"
}

# ---------------------------------------------------------------------------
# Fixtures and drivers
# ---------------------------------------------------------------------------
make_user_sway_config() {   # $1 = home
  mkdir -p "$1/.config/sway"
  cat > "$1/.config/sway/config" <<'EOF'
# user sway config (test fixture)
set $mod Mod4
exec mako
bar {
    position top
    colors {
        background #000000
        statusline #ffffff
    }
}
bindsym $mod+Return exec alacritty
EOF
}

new_home() {  # prints a fresh home path with an empty .config
  local h
  h="$(mktemp -d "$WORK/home.XXXXXX")"
  mkdir -p "$h/.config"
  printf '%s\n' "$h"
}

setup_env() {  # $1 = home
  HOME="$1"
  XDG_CONFIG_HOME="$1/.config"
  export HOME XDG_CONFIG_HOME
  export OH_SHELL_PRESET="$PRESET"
  export OH_SHELL_SYSTEM_SWAY_CONFIG="$ETC/sway-config"
  case ":$PATH:" in *":$SHIM:"*) ;; *) export PATH="$SHIM:$PATH" ;; esac
  unset OH_FAKE_SWAY_MODE
}

run_setup() {  # run_setup LOGPREFIX [args...] — never let its exit kill us
  local logp=$1; shift
  set +e
  "$SETUP" "$@" > "$logp.out" 2> "$logp.err"
  printf '%s\n' "$?" > "$logp.rc"
  set -e
}

assert_rc() {  # assert_rc LOGPREFIX WANT DESC
  local got want=$2
  got="$(cat "$1.rc")"
  if [ "$got" = "$want" ]; then pass "$3 (exit $got)"; else
    fail "$3 — expected exit $want, got $got"; sed 's/^/       /' "$1.err" >&2
  fi
}

assert_no_file() { [ ! -e "$1" ] && pass "$2" || fail "$2 ($1 exists)"; }
assert_has()    { grep -qF -- "$2" "$1" && pass "$3" || fail "$3"; }
assert_lacks()  { ! grep -qF -- "$2" "$1" && pass "$3" || fail "$3"; }
assert_lacks_line() { ! grep -q -- "$2" "$1" && pass "$3" || fail "$3"; }

# ===========================================================================
make_system_sway_config
make_fake_sway

# --- 1. happy path: strict sway accepts the generated include -------------
scenario "1. strict sway accepts the generated include; no invalid bindsym flags"
h="$(new_home)"; setup_env "$h"
make_user_sway_config "$h"
run_setup "$WORK/s1"
assert_rc "$WORK/s1" 0 "setup exits 0 with strict fake sway"

SWAY_CONF="$XDG_CONFIG_HOME/oh-shell/sway.conf"
USER_CFG="$XDG_CONFIG_HOME/sway/config"

[ -f "$SWAY_CONF" ] && pass "managed sway.conf written" \
  || fail "managed sway.conf missing"
if check_bindsym_flags "$SWAY_CONF"; then
  pass "every bindsym flag is inside sway's valid set"
else
  fail "generated include carries bindsym flags sway rejects"
fi
if check_no_warn "$SWAY_CONF"; then
  pass "every generated binding carries --no-warn (no overwriting-binding warnings)"
else
  fail "generated bindings lack --no-warn"
fi
assert_has "$SWAY_CONF" "bindsym --no-warn \$mod+d exec oh-launcher" "launcher binding carries --no-warn"
assert_has "$SWAY_CONF" "bindsym --no-warn Print" "Print binding carries --no-warn"
if grep -q -- '--repeat' "$SWAY_CONF"; then
  fail "generated include contains the nonexistent --repeat flag"
else
  pass "no --repeat anywhere in the generated include"
fi
if "$SHIM/sway" -C -c "$USER_CFG" >/dev/null 2>&1; then
  pass "fake sway -C accepts the full user config incl. the include"
else
  fail "fake sway -C rejects the user config"
fi
assert_has "$USER_CFG" "include ~/.config/oh-shell/sway.conf" "include line appended"
assert_lacks_line "$USER_CFG" '^exec mako' "mako exec neutralised (commented)"
assert_has "$USER_CFG" "# oh-shell-neutralised: exec mako" "neutralise marker on mako"
assert_has "$USER_CFG" "# oh-shell-neutralised: bar {" "swaybar block commented"

n="$(grep -c '^bindsym' "$SWAY_CONF")"
if [ "$n" = 13 ]; then
  pass "13 bindings generated (launcher, 5 media, 2 volume, 2 mute, 2 brightness, Print)"
else
  fail "expected 13 bindings, found $n"
fi
assert_has "$SWAY_CONF" "bindsym --no-warn --locked XF86AudioRaiseVolume" "volume up carries --no-warn and keeps --locked (repeat stays default)"
if grep -q "validated=yes" "$XDG_CONFIG_HOME/oh-shell/setup-state"; then
  pass "state record marks validated=yes"
else
  fail "state record does not say validated=yes"
fi
[ -d "$h/oh-shell/wallpapers" ] && pass "setup created ~/oh-shell/wallpapers" \
  || fail "setup did not create ~/oh-shell/wallpapers"

# idempotent second run: exit 0, no new backup dirs
before="$(find "$XDG_CONFIG_HOME/oh-shell/backups" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | wc -l)"
run_setup "$WORK/s1b"
assert_rc "$WORK/s1b" 0 "second run exits 0"
after="$(find "$XDG_CONFIG_HOME/oh-shell/backups" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | wc -l)"
[ "$before" = "$after" ] && pass "second run takes no backups" \
  || fail "second run created backups ($before -> $after)"

# --- 2. sway present but the ENVIRONMENT cannot run it (L13) -------------
scenario "2. seat-less environment: sway -C fails even for an empty config → skip validation, keep edits, exit 0"
h="$(new_home)"; setup_env "$h"
make_user_sway_config "$h"
cp "$XDG_CONFIG_HOME/sway/config" "$WORK/user-config.before2"
export OH_FAKE_SWAY_MODE=always-fail
run_setup "$WORK/s2"
unset OH_FAKE_SWAY_MODE
assert_rc "$WORK/s2" 0 "setup exits 0 when sway -C cannot run in this environment"
if cmp -s "$WORK/user-config.before2" "$XDG_CONFIG_HOME/sway/config"; then
  fail "the run left the sway config untouched instead of applying the setup"
else
  pass "the config edits are kept (no rollback on an environment failure)"
fi
assert_has "$XDG_CONFIG_HOME/sway/config" "include ~/.config/oh-shell/sway.conf" "include line kept"
assert_has "$XDG_CONFIG_HOME/sway/config" "oh-shell-neutralised" "neutralise markers kept"
[ -f "$XDG_CONFIG_HOME/oh-shell/sway.conf" ] && pass "managed sway.conf kept" \
  || fail "managed sway.conf was removed on an environment failure"
if grep -q "validated=skipped" "$XDG_CONFIG_HOME/oh-shell/setup-state" 2>/dev/null; then
  pass "state record marks validated=skipped"
else
  fail "state record does not say validated=skipped"
fi
grep -q "cannot run in this environment" "$WORK/s2.out" \
  && pass "the skip is reported with a clear note" \
  || fail "the skip note is missing from the output"
grep -q "rolled back" "$WORK/s2.err" \
  && fail "an environment failure must not roll back" \
  || pass "no rollback on an environment failure"
grep -q "aborted" "$WORK/s2.err" \
  && fail "an environment failure must not abort the run" \
  || pass "no abort on an environment failure"

# --- 2b. a REAL config error still aborts and rolls back ------------------
scenario "2b. real config error (pre-existing invalid): stop, report, roll back, exit 2"
h="$(new_home)"; setup_env "$h"
make_user_sway_config "$h"
cp "$XDG_CONFIG_HOME/sway/config" "$WORK/user-config.before2b"
export OH_FAKE_SWAY_MODE=fail-config
run_setup "$WORK/s2b"
unset OH_FAKE_SWAY_MODE
assert_rc "$WORK/s2b" 2 "setup exits 2 on a real config error"
if cmp -s "$WORK/user-config.before2b" "$XDG_CONFIG_HOME/sway/config"; then
  pass "user sway config restored byte-identical"
else
  fail "user sway config was left modified after the failed run"
fi
assert_lacks "$XDG_CONFIG_HOME/sway/config" "include ~/.config/oh-shell/sway.conf" "include line rolled back"
assert_lacks "$XDG_CONFIG_HOME/sway/config" "oh-shell-neutralised" "neutralise markers rolled back"
assert_no_file "$XDG_CONFIG_HOME/oh-shell/sway.conf" "managed sway.conf removed again"
assert_no_file "$XDG_CONFIG_HOME/oh-shell/setup-state" "no setup-state record left"
grep -q "injected config rejection" "$WORK/s2b.err" \
  && pass "sway's error output is reported" \
  || fail "sway's error output missing from stderr"
grep -q "rolled back" "$WORK/s2b.err" \
  && pass "rollback reported on stderr" \
  || fail "rollback not reported on stderr"

# --- 3. sway present, baseline OK, our edit breaks it (fail-after-baseline)
scenario "3. baseline valid + post-edit failure: errors reported AND reverted"
h="$(new_home)"; setup_env "$h"
make_user_sway_config "$h"
cp "$XDG_CONFIG_HOME/sway/config" "$WORK/user-config.before3"
export OH_FAKE_SWAY_MODE=fail-after-baseline
export OH_FAKE_SWAY_COUNT="$WORK/.fake-sway-calls3"
rm -f "$OH_FAKE_SWAY_COUNT"
run_setup "$WORK/s3"
unset OH_FAKE_SWAY_MODE OH_FAKE_SWAY_COUNT
assert_rc "$WORK/s3" 2 "setup exits 2 when our edit breaks validation"
if cmp -s "$WORK/user-config.before3" "$XDG_CONFIG_HOME/sway/config"; then
  pass "user sway config restored byte-identical"
else
  fail "user sway config was left modified after the failed run"
fi
assert_lacks "$XDG_CONFIG_HOME/sway/config" "include ~/.config/oh-shell/sway.conf" "include line rolled back"
assert_no_file "$XDG_CONFIG_HOME/oh-shell/sway.conf" "managed sway.conf removed again"
assert_no_file "$XDG_CONFIG_HOME/oh-shell/setup-state" "no setup-state record left"
grep -q "post-edit validation failure" "$WORK/s3.err" \
  && pass "sway's error output is reported" \
  || fail "sway's error output missing from stderr"
grep -q "rolled back" "$WORK/s3.err" \
  && pass "rollback reported on stderr" \
  || fail "rollback not reported on stderr"

# --- 4. same, but the setup had to SEED the user config first -------------
scenario "4. post-edit failure with a freshly seeded config: seed rolled back"
h="$(new_home)"; setup_env "$h"
export OH_FAKE_SWAY_MODE=fail-after-baseline
export OH_FAKE_SWAY_COUNT="$WORK/.fake-sway-calls4"
rm -f "$OH_FAKE_SWAY_COUNT"
run_setup "$WORK/s4"
unset OH_FAKE_SWAY_MODE OH_FAKE_SWAY_COUNT
assert_rc "$WORK/s4" 2 "setup exits 2"
assert_no_file "$XDG_CONFIG_HOME/sway/config" "seeded config removed again"
assert_no_file "$XDG_CONFIG_HOME/oh-shell/sway.conf" "managed sway.conf removed again"
assert_no_file "$XDG_CONFIG_HOME/oh-shell/setup-state" "no setup-state record left"

# --- 5. --dry-run writes nothing -------------------------------------------
scenario "5. --dry-run writes nothing"
h="$(new_home)"; setup_env "$h"
make_user_sway_config "$h"
cp "$XDG_CONFIG_HOME/sway/config" "$WORK/user-config.before5"
run_setup "$WORK/s5" --dry-run
assert_rc "$WORK/s5" 0 "dry run exits 0"
if cmp -s "$WORK/user-config.before5" "$XDG_CONFIG_HOME/sway/config"; then
  pass "sway config untouched"
else
  fail "dry run modified the sway config"
fi
assert_no_file "$XDG_CONFIG_HOME/oh-shell/sway.conf" "no managed sway.conf"
assert_no_file "$XDG_CONFIG_HOME/oh-shell/config.toml" "no config.toml"
assert_no_file "$XDG_CONFIG_HOME/oh-shell/setup-state" "no setup-state record"
assert_no_file "$h/oh-shell/wallpapers" "dry run creates no wallpapers folder"
grep -q "dry-run" "$WORK/s5.out" && pass "dry run prints what it would do" \
  || fail "dry run printed no [dry-run] lines"

# --- 6. sway absent: validation skipped, still succeeds --------------------
scenario "6. sway absent: 'sway -C' skipped"
h="$(new_home)"; setup_env "$h"
export PATH="${PATH#"$SHIM:"}"   # drop the fake sway again: machine without sway
if command -v sway >/dev/null 2>&1; then
  printf 'ok  - soft-skip: this machine has a real sway on PATH\n'
else
  make_user_sway_config "$h"
  run_setup "$WORK/s6"
  assert_rc "$WORK/s6" 0 "setup exits 0 without sway"
  if grep -q "validated=skipped" "$XDG_CONFIG_HOME/oh-shell/setup-state"; then
    pass "state record marks validated=skipped"
  else
    fail "state record does not say validated=skipped"
  fi
  grep -q "skipped 'sway -C' validation" "$WORK/s6.out" \
    && pass "skip reported" || fail "skip not reported"
fi

# ===========================================================================
# --- 7. the wallpapers folder: created on apply, kept on revert -------------
scenario "7. wallpapers folder: apply creates it, revert keeps it and its files"
h="$(new_home)"; setup_env "$h"
make_user_sway_config "$h"
run_setup "$WORK/s7"
assert_rc "$WORK/s7" 0 "setup exits 0"
[ -d "$h/oh-shell/wallpapers" ] && pass "apply created ~/oh-shell/wallpapers" \
  || fail "apply did not create ~/oh-shell/wallpapers"
printf 'user image bytes\n' > "$h/oh-shell/wallpapers/mine.png"
run_setup "$WORK/s7r" --revert
assert_rc "$WORK/s7r" 0 "revert exits 0"
if [ -f "$h/oh-shell/wallpapers/mine.png" ] && [ -d "$h/oh-shell/wallpapers" ]; then
  pass "revert keeps the wallpapers folder and the user's files"
else
  fail "revert removed the wallpapers folder or its files"
fi

# ===========================================================================
printf '\n'
if [ "$FAILURES" -gt 0 ]; then
  printf '%d check(s) FAILED\n' "$FAILURES" >&2
  exit 1
fi
printf 'all checks passed\n'
