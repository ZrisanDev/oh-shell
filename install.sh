#!/bin/sh
# oh-shell installer — Arch package install from the GitHub releases.
#
#   curl -fsSL https://raw.githubusercontent.com/ZrisanDev/oh-shell/main/install.sh | sh
#
# POSIX sh with `set -eu`. The whole body lives in oh_shell_install()
# and is called on the last line: a truncated download either fails to
# parse or defines the function without ever calling it, so it never
# half-runs.
#
# What it does: refuses root and non-pacman/non-x86_64 systems, downloads
# oh-shell-x86_64.pkg.tar.zst and its .sha256 from the latest GitHub
# release into a mktemp dir (removed on exit), verifies the checksum and
# aborts on mismatch, installs with `sudo pacman -U` (pacman's
# confirmation prompt reads the terminal, never the pipe), then runs
# `oh-shell-setup` as the invoking user.
#
# Environment overrides:
#   OH_SHELL_VERSION   release version to install (tag "v$VALUE" instead
#                      of latest), e.g. OH_SHELL_VERSION=0.1.0
#   OH_SHELL_NO_SETUP  set to 1 to skip the per-user oh-shell-setup step
set -eu

OH_SHELL_REPO_SLUG="ZrisanDev/oh-shell"
OH_SHELL_ASSET="oh-shell-x86_64.pkg.tar.zst"
OH_SHELL_SUM_ASSET="oh-shell-x86_64.pkg.tar.zst.sha256"

oh_shell_err() {
  printf 'oh-shell-install: error: %s\n' "$*" >&2
}

oh_shell_fetch() {
  # oh_shell_fetch URL DEST
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 --retry-delay 2 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$2" "$1"
  else
    oh_shell_err "need curl or wget to download the release assets"
    return 1
  fi
}

oh_shell_install() {
  # Never as root: pacman runs under sudo, oh-shell-setup must run as
  # the desktop user.
  if [ "$(id -u)" -eq 0 ]; then
    oh_shell_err "do not run this installer as root; run it as the desktop user (it uses sudo only for pacman -U)"
    exit 1
  fi

  # Arch-based systems with pacman only.
  if ! command -v pacman >/dev/null 2>&1; then
    oh_shell_err "pacman not found: this installer only supports Arch-based systems"
    exit 1
  fi
  if ! command -v sudo >/dev/null 2>&1; then
    oh_shell_err "sudo not found: the installer needs it to run pacman -U"
    exit 1
  fi
  if ! command -v sha256sum >/dev/null 2>&1 || ! command -v mktemp >/dev/null 2>&1; then
    oh_shell_err "coreutils (sha256sum, mktemp) not found in PATH"
    exit 1
  fi

  # x86_64 only: the release assets are built for that architecture.
  oh_shell_arch="$(uname -m)"
  if [ "$oh_shell_arch" != "x86_64" ]; then
    oh_shell_err "unsupported architecture '$oh_shell_arch': the release assets are x86_64-only"
    exit 1
  fi

  # Resolve the release base URL: latest by default, v$OH_SHELL_VERSION
  # when the override is set.
  oh_shell_base="https://github.com/$OH_SHELL_REPO_SLUG/releases/latest/download"
  if [ "${OH_SHELL_VERSION:-}" != "" ]; then
    oh_shell_ver="$OH_SHELL_VERSION"
    case "$oh_shell_ver" in
      v*) oh_shell_ver="${oh_shell_ver#v}" ;;
    esac
    case "$oh_shell_ver" in
      *[!A-Za-z0-9._-]*)
        oh_shell_err "OH_SHELL_VERSION may only contain letters, digits, '.', '_' and '-' (got '$OH_SHELL_VERSION')"
        exit 1
        ;;
    esac
    oh_shell_base="https://github.com/$OH_SHELL_REPO_SLUG/releases/download/v$oh_shell_ver"
    printf 'oh-shell-install: version override %s\n' "v$oh_shell_ver"
  fi

  # Work dir; any mktemp location is acceptable, removed on exit.
  oh_shell_workdir="$(mktemp -d "${TMPDIR:-/tmp}/oh-shell-install.XXXXXX")"
  trap 'rm -rf "$oh_shell_workdir"' EXIT INT TERM HUP

  printf 'oh-shell-install: downloading release assets\n'
  oh_shell_fetch "$oh_shell_base/$OH_SHELL_ASSET" "$oh_shell_workdir/$OH_SHELL_ASSET"
  oh_shell_fetch "$oh_shell_base/$OH_SHELL_SUM_ASSET" "$oh_shell_workdir/$OH_SHELL_SUM_ASSET"

  printf 'oh-shell-install: verifying sha256\n'
  (cd "$oh_shell_workdir" && sha256sum -c "$OH_SHELL_SUM_ASSET")

  # Install the package. When the script is piped (stdin is the script
  # itself), pacman's confirmation prompt must read the terminal, not
  # the pipe.
  printf 'oh-shell-install: installing %s (pacman will ask for confirmation)\n' "$OH_SHELL_ASSET"
  if [ -t 0 ]; then
    sudo pacman -U --needed "$oh_shell_workdir/$OH_SHELL_ASSET"
  elif [ -r /dev/tty ]; then
    sudo pacman -U --needed "$oh_shell_workdir/$OH_SHELL_ASSET" < /dev/tty
  else
    oh_shell_err "no terminal available for pacman's confirmation prompt; run this installer from a terminal"
    exit 1
  fi

  # Per-user setup, skippable.
  if [ "${OH_SHELL_NO_SETUP:-0}" = "1" ]; then
    printf 'oh-shell-install: OH_SHELL_NO_SETUP=1, skipping oh-shell-setup\n'
  elif command -v oh-shell-setup >/dev/null 2>&1; then
    printf 'oh-shell-install: running oh-shell-setup as user %s\n' "$(id -un)"
    oh-shell-setup
  else
    oh_shell_err "oh-shell-setup not found after the package install; run it manually as your desktop user"
    exit 1
  fi

  printf 'oh-shell-install: done\n'
}

oh_shell_install
