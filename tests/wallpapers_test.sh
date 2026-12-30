#!/usr/bin/env bash
# Headless tests for the installer's wallpaper pack step — install.sh.
#
# Contract under test (run entirely inside temp homes and fixture dirs
# under /tmp; never touches the real network, pacman, sudo or $HOME —
# curl, pacman, sudo and oh-shell-setup are fakes on PATH, the release
# assets are local fixture files the fake curl serves). Each installer
# run executes under script(1)'s pty (util-linux, core on Arch): the
# installer wants a terminal for pacman's confirmation prompt and a
# test harness has no controlling tty — the pty is exactly the
# terminal a real user runs the installer from. script -e propagates
# the installer's exit code.
#
#   1. Fresh install: after the package install and oh-shell-setup, when
#      ~/oh-shell/wallpapers holds no image, the installer downloads
#      wallpapers-laptop.tar plus its .tar.sha256 from the
#      wallpapers-v1 release tag (its own tag, not the versioned
#      release), verifies the checksum, and extracts the flat JPG tar
#      into ~/oh-shell/wallpapers.
#   2. Existing images win: any *.png/*.jpg/*.jpeg already in the folder
#      means no download and no extraction; the user's files are
#      untouched.
#   3. OH_SHELL_NO_WALLPAPERS=1 skips the whole step.
#   4. A checksum mismatch warns on stderr, extracts nothing, and never
#      fails the install (exit status still follows oh-shell-setup).
#   5. A wallpaper download failure warns and never fails the install;
#      oh-shell-setup still ran.
#   6. When oh-shell-setup FAILS (an existing install whose sway check
#      aborts — the laptop's shape, exit 2) the wallpaper step still
#      runs, and the installer's exit status is exactly oh-shell-setup's:
#      unchanged semantics, never a pass.
#   7. A tar member that escapes the folder (".." components) refuses
#      extraction with a warning: nothing lands outside
#      ~/oh-shell/wallpapers and the exit status is unchanged.
#   8. OH_SHELL_NO_SETUP=1 does not skip wallpapers: the step creates
#      the folder itself and fills it.
#   9. oh-shell-setup missing after the package install still exits 1
#      (unchanged semantics).
#
# Soft-skipped on non-x86_64 machines: the installer refuses those
# before ever reaching the step under test.
#
# Run: bash tests/wallpapers_test.sh

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL="$ROOT/install.sh"

WORK="$(mktemp -d /tmp/oh-shell-wallpapers-test.XXXXXX)"
SHIM="$WORK/bin"            # fake curl/pacman/sudo/oh-shell-setup
FIXTURES="$WORK/fixtures"   # files named after the release asset basenames
FAILURES=0

pass() { printf 'ok  - %s\n' "$*"; }
fail() { printf 'FAIL - %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
scenario() { printf '\n== %s\n' "$*"; }

cleanup() { rm -rf -- "$WORK"; }
trap cleanup EXIT

# ---------------------------------------------------------------------------
# Fixtures — the release assets as local files, served by the fake curl
# by URL basename.
# ---------------------------------------------------------------------------
make_fixtures() {
  mkdir -p "$FIXTURES" "$FIXTURES/wp-src"
  printf 'fake package bytes\n' > "$FIXTURES/oh-shell-x86_64.pkg.tar.zst"
  (cd "$FIXTURES" && sha256sum oh-shell-x86_64.pkg.tar.zst) \
    > "$FIXTURES/oh-shell-x86_64.pkg.tar.zst.sha256"

  # The wallpapers-v1 asset shape: a flat tar of JPGs.
  printf 'fake-jpeg-one\n' > "$FIXTURES/wp-src/laptop-01.jpg"
  printf 'fake-jpeg-two\n' > "$FIXTURES/wp-src/laptop-02.jpg"
  tar -cf "$FIXTURES/wallpapers-laptop.tar" -C "$FIXTURES/wp-src" \
    laptop-01.jpg laptop-02.jpg
  (cd "$FIXTURES" && sha256sum wallpapers-laptop.tar) \
    > "$FIXTURES/wallpapers-laptop.tar.sha256"
}

# A fixtures dir whose wallpaper checksum names the tar but does not
# match its bytes — the corrupted/intercepted download shape.
make_wrong_sum_fixtures() {
  local d="$WORK/fixtures-wrongsum"
  mkdir -p "$d"
  cp "$FIXTURES/oh-shell-x86_64.pkg.tar.zst" \
     "$FIXTURES/oh-shell-x86_64.pkg.tar.zst.sha256" "$d/"
  cp "$FIXTURES/wallpapers-laptop.tar" "$d/"
  printf 'not-the-tar\n' > "$d/.wrong"
  (cd "$d" && sha256sum .wrong) | sed 's/  \.wrong$/  wallpapers-laptop.tar/' \
    > "$d/wallpapers-laptop.tar.sha256"
}

# A fixtures dir without the wallpaper assets — every wallpaper URL
# 404s (the network-down shape).
make_no_wp_fixtures() {
  local d="$WORK/fixtures-nowp"
  mkdir -p "$d"
  cp "$FIXTURES/oh-shell-x86_64.pkg.tar.zst" \
     "$FIXTURES/oh-shell-x86_64.pkg.tar.zst.sha256" "$d/"
}

# A fixtures dir whose tar carries a member escaping the folder: the
# stored name "../evil-escape" extracted into ~/oh-shell/wallpapers
# would land at ~/oh-shell/evil-escape. GNU tar sanitises "../" names
# at CREATE time, so — exactly like a crafted/malicious archive would —
# the name is patched into the ustar header afterwards and the header
# checksum recomputed so tar still accepts the archive.
fix_ustar_checksum() {  # FILE — recompute the first header's checksum
                        # in place; the checksum field itself counts as
                        # spaces (ustar's rule)
  local sum
  sum="$(dd if="$1" bs=512 count=1 2>/dev/null | od -An -tu1 -v | awk '
    { for (i = 1; i <= NF; i++) {
        p = (NR - 1) * 16 + i - 1
        s += (p >= 148 && p < 156) ? 32 : $i
      } }
    END { printf "%06o", s }')"
  printf '%s\0 ' "$sum" | dd of="$1" bs=1 seek=148 conv=notrunc 2>/dev/null
}
make_escape_fixtures() {
  local d="$WORK/fixtures-escape"
  mkdir -p "$d/src"
  cp "$FIXTURES/oh-shell-x86_64.pkg.tar.zst" \
     "$FIXTURES/oh-shell-x86_64.pkg.tar.zst.sha256" "$d/"
  printf 'evil bytes\n' > "$d/src/evil-escape"
  tar -cf "$d/wallpapers-laptop.tar" -C "$d/src" evil-escape
  printf '../evil-escape' | dd of="$d/wallpapers-laptop.tar" bs=1 seek=0 conv=notrunc 2>/dev/null
  fix_ustar_checksum "$d/wallpapers-laptop.tar"
  (cd "$d" && sha256sum wallpapers-laptop.tar) \
    > "$d/wallpapers-laptop.tar.sha256"
}

# ---------------------------------------------------------------------------
# Fakes — curl, sudo, pacman, oh-shell-setup.
# ---------------------------------------------------------------------------
make_fakes() {
  cat > "$SHIM/curl" <<'EOF'
#!/bin/sh
# Test double for curl(1): serves the installer's URLs from
# OH_FAKE_CURL_FIXTURES (files named after the URL basename), logs every
# call to OH_FAKE_CURL_LOG, and exits 22 (curl -f's HTTP-failure code)
# for a URL with no fixture — the 404/network-down shape. Never touches
# the network.
set -u
log=${OH_FAKE_CURL_LOG:?OH_FAKE_CURL_LOG must be set}
fixtures=${OH_FAKE_CURL_FIXTURES:?OH_FAKE_CURL_FIXTURES must be set}
dest=""
url=""
while [ $# -gt 0 ]; do
  case $1 in
    -o) dest=$2; shift 2 ;;
    -*) shift ;;
    *) url=$1; shift ;;
  esac
done
[ -n "$dest" ] && [ -n "$url" ] || { printf 'fake-curl: need -o DEST and URL\n' >&2; exit 64; }
name=${url##*/}
if [ ! -f "$fixtures/$name" ]; then
  printf 'fake-curl: could not fetch: 404 on %s\n' "$url" >&2
  exit 22
fi
printf '%s\n' "$url -> $dest" >> "$log"
cat "$fixtures/$name" > "$dest"
EOF

  cat > "$SHIM/sudo" <<'EOF'
#!/bin/sh
# Test double for sudo(1): runs the command directly — the test never
# touches real sudo or real root.
exec "$@"
EOF

  cat > "$SHIM/pacman" <<'EOF'
#!/bin/sh
# Test double for pacman(1): records `pacman -U` calls and succeeds.
set -u
printf 'pacman %s\n' "$*" >> "${OH_FAKE_PACMAN_LOG:?OH_FAKE_PACMAN_LOG must be set}"
exit 0
EOF

  cat > "$SHIM/oh-shell-setup" <<'EOF'
#!/bin/sh
# Test double for oh-shell-setup(1): records the call, mimics the real
# script's contract of creating ~/oh-shell/wallpapers, and can be
# forced to fail with exit 2 (OH_FAKE_SETUP_MODE=fail) — the shape of
# an existing install whose sway -C aborts.
set -u
printf 'setup %s\n' "$*" >> "${OH_FAKE_SETUP_LOG:?OH_FAKE_SETUP_LOG must be set}"
mkdir -p "${HOME:?HOME must be set}/oh-shell/wallpapers"
[ "${OH_FAKE_SETUP_MODE:-ok}" = ok ] || exit 2
exit 0
EOF

  chmod +x "$SHIM/curl" "$SHIM/sudo" "$SHIM/pacman" "$SHIM/oh-shell-setup"
}

# ---------------------------------------------------------------------------
# Drivers
# ---------------------------------------------------------------------------
new_home() {  # prints a fresh temp home
  mktemp -d "$WORK/home.XXXXXX"
}

setup_env() {  # setup_env HOME [FIXTURES_DIR]
  local h=$1 fdir=${2:-$FIXTURES}
  export HOME="$h"
  export OH_FAKE_CURL_FIXTURES="$fdir"
  export PATH="$SHIM:$PATH"
  unset OH_SHELL_NO_WALLPAPERS OH_SHELL_NO_SETUP OH_FAKE_SETUP_MODE
}

run_install() {  # run_install TAG — never let its exit kill us
  local tag=$1
  : > "$WORK/$tag.curl.log"
  : > "$WORK/$tag.pacman.log"
  : > "$WORK/$tag.setup.log"
  export OH_FAKE_CURL_LOG="$WORK/$tag.curl.log"
  export OH_FAKE_PACMAN_LOG="$WORK/$tag.pacman.log"
  export OH_FAKE_SETUP_LOG="$WORK/$tag.setup.log"
  set +e
  # script(1) gives the installer a pty (its pacman step wants a
  # terminal) and -e returns the installer's exit code; stdout+stderr
  # land merged in the typescript, which the asserts grep.
  script -q -e -c "sh \"$INSTALL\"" "$WORK/$tag.io" </dev/null >/dev/null 2>&1
  printf '%s\n' "$?" > "$WORK/$tag.rc"
  set -e
}

assert_rc() {  # assert_rc TAG WANT DESC
  local got want=$2
  got="$(cat "$WORK/$1.rc")"
  if [ "$got" = "$want" ]; then pass "$3 (exit $got)"; else
    fail "$3 — expected exit $want, got $got"; sed 's/^/       /' "$WORK/$1.io" >&2
  fi
}

assert_has()     { grep -qF -- "$2" "$WORK/$1.io" && pass "$3" || fail "$3"; }
assert_lacks()   { ! grep -qF -- "$2" "$WORK/$1.io" && pass "$3" || fail "$3"; }
assert_no_file() { [ ! -e "$1" ] && pass "$2" || fail "$2 ($1 exists)"; }
assert_file()    { [ -f "$1" ] && pass "$2" || fail "$2 ($1 missing)"; }

wallpaper_downloaded() {  # TAG DESC — both wallpaper assets were fetched
  grep -q "releases/download/wallpapers-v1/wallpapers-laptop.tar ->" \
    "$WORK/$1.curl.log" && pass "$2" || fail "$2"
}
no_wallpaper_download() {  # TAG DESC — the wallpaper URLs were never fetched
  if grep -q wallpapers-laptop "$WORK/$1.curl.log"; then
    fail "$2"; sed 's/^/       /' "$WORK/$1.curl.log" >&2
  else
    pass "$2"
  fi
}

# ===========================================================================
if [ "$(uname -m)" != "x86_64" ]; then
  printf 'soft-skip: the installer is x86_64-only and this machine is %s\n' "$(uname -m)"
  exit 0
fi
if ! command -v script >/dev/null 2>&1; then
  printf 'soft-skip: script(1) not found — the installer runs need a pty\n'
  exit 0
fi

mkdir -p "$SHIM"
make_fixtures
make_wrong_sum_fixtures
make_no_wp_fixtures
make_escape_fixtures
make_fakes

# --- 1. fresh install: empty wallpapers folder gets the pack ---------------
scenario "1. fresh install downloads the pack, verifies it, extracts the JPGs"
h="$(new_home)"; setup_env "$h"
run_install s1
assert_rc s1 0 "installer exits 0"
wallpaper_downloaded s1 "wallpapers-laptop.tar fetched from the wallpapers-v1 tag"
grep -q "wallpapers-laptop.tar.sha256 ->" "$WORK/s1.curl.log" \
  && pass "the wallpaper checksum was fetched too" \
  || fail "the wallpaper checksum was not fetched"
assert_file "$h/oh-shell/wallpapers/laptop-01.jpg" "laptop-01.jpg extracted"
assert_file "$h/oh-shell/wallpapers/laptop-02.jpg" "laptop-02.jpg extracted"
[ "$(cat "$h/oh-shell/wallpapers/laptop-01.jpg")" = "fake-jpeg-one" ] \
  && pass "extracted bytes are the pack's bytes" \
  || fail "extracted laptop-01.jpg has wrong bytes"
grep -q "pacman -U" "$WORK/s1.pacman.log" && pass "the package was installed first" \
  || fail "the package was not installed"
grep -q "setup" "$WORK/s1.setup.log" && pass "oh-shell-setup ran" \
  || fail "oh-shell-setup did not run"

# --- 2. existing images win --------------------------------------------------
scenario "2. wallpapers folder already has an image: no download, no extraction"
h="$(new_home)"; setup_env "$h"
mkdir -p "$h/oh-shell/wallpapers"
printf 'user image bytes\n' > "$h/oh-shell/wallpapers/mine.png"
run_install s2
assert_rc s2 0 "installer exits 0"
no_wallpaper_download s2 "no wallpaper asset was fetched"
assert_no_file "$h/oh-shell/wallpapers/laptop-01.jpg" "the pack was not extracted"
[ "$(cat "$h/oh-shell/wallpapers/mine.png")" = "user image bytes" ] \
  && pass "the user's image is untouched" \
  || fail "the user's image was modified"

# --- 3. the opt-out ----------------------------------------------------------
scenario "3. OH_SHELL_NO_WALLPAPERS=1 skips the wallpaper step"
h="$(new_home)"; setup_env "$h"
export OH_SHELL_NO_WALLPAPERS=1
run_install s3
unset OH_SHELL_NO_WALLPAPERS
assert_rc s3 0 "installer exits 0"
no_wallpaper_download s3 "no wallpaper asset was fetched"
assert_no_file "$h/oh-shell/wallpapers/laptop-01.jpg" "the pack was not extracted"

# --- 4. corrupted download: checksum mismatch -------------------------------
scenario "4. checksum mismatch: warns, extracts nothing, install still succeeds"
h="$(new_home)"; setup_env "$h" "$WORK/fixtures-wrongsum"
run_install s4
assert_rc s4 0 "installer exits 0 despite the mismatch"
assert_has s4 "warning" "a warning is printed on stderr"
assert_no_file "$h/oh-shell/wallpapers/laptop-01.jpg" "nothing was extracted"

# --- 5. wallpaper download fails ---------------------------------------------
scenario "5. wallpaper download failure: warns, install continues"
h="$(new_home)"; setup_env "$h" "$WORK/fixtures-nowp"
run_install s5
assert_rc s5 0 "installer exits 0 despite the failed download"
assert_has s5 "warning" "a warning is printed on stderr"
grep -q "setup" "$WORK/s5.setup.log" && pass "oh-shell-setup still ran" \
  || fail "oh-shell-setup did not run"

# --- 6. oh-shell-setup fails (existing install, the laptop's shape) ---------
scenario "6. setup fails with exit 2: wallpapers still installed, exit status unchanged"
h="$(new_home)"; setup_env "$h"
export OH_FAKE_SETUP_MODE=fail
run_install s6
unset OH_FAKE_SETUP_MODE
assert_rc s6 2 "installer exits with oh-shell-setup's status (2), unchanged"
assert_file "$h/oh-shell/wallpapers/laptop-01.jpg" "the pack was extracted after the setup failure"
assert_has s6 "warning" "the setup failure is reported on stderr"

# --- 7. tar member escaping the folder ---------------------------------------
scenario "7. escape member (wp/../../evil-escape): refused, nothing outside the folder"
h="$(new_home)"; setup_env "$h" "$WORK/fixtures-escape"
run_install s7
assert_rc s7 0 "installer exits 0 (a refused pack never fails the install)"
assert_has s7 "warning" "the refusal is reported on stderr"
assert_no_file "$h/oh-shell/evil-escape" "nothing landed outside ~/oh-shell/wallpapers"
if [ -n "$(find "$h" -name 'evil-escape' 2>/dev/null)" ]; then
  fail "the escape member was extracted somewhere under the home"
else
  pass "the escape member was extracted nowhere"
fi

# --- 8. OH_SHELL_NO_SETUP=1 does not skip wallpapers -------------------------
scenario "8. OH_SHELL_NO_SETUP=1: the wallpaper step still runs and creates the folder"
h="$(new_home)"; setup_env "$h"
export OH_SHELL_NO_SETUP=1
run_install s8
unset OH_SHELL_NO_SETUP
assert_rc s8 0 "installer exits 0"
wallpaper_downloaded s8 "wallpapers-laptop.tar fetched"
assert_file "$h/oh-shell/wallpapers/laptop-01.jpg" "the pack was extracted (folder created by the step)"
grep -q "setup" "$WORK/s8.setup.log" \
  && fail "oh-shell-setup ran despite OH_SHELL_NO_SETUP=1" \
  || pass "oh-shell-setup was skipped"

# --- 9. oh-shell-setup missing: unchanged failure semantics ------------------
scenario "9. oh-shell-setup not found: installer still exits 1"
h="$(new_home)"; setup_env "$h"
rm -f "$SHIM/oh-shell-setup"
run_install s9
assert_rc s9 1 "installer exits 1 when the setup binary is missing"

# ===========================================================================
printf '\n'
if [ "$FAILURES" -gt 0 ]; then
  printf '%d check(s) FAILED\n' "$FAILURES" >&2
  exit 1
fi
printf 'all checks passed\n'
