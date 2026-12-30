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
# `oh-shell-setup` as the invoking user. Afterwards, when the user's
# ~/oh-shell/wallpapers holds no image, it downloads the wallpaper pack
# (the wallpapers-v1 release, a flat tar of JPGs), verifies its sha256
# and extracts it there — never overwriting an existing file, refusing
# any member whose path would escape the folder, and never failing the
# install: any problem only warns. An oh-shell-setup failure is
# remembered, the wallpaper step still runs, and the setup's exit
# status is re-raised at the end — the installer's exit semantics stay
# exactly what they were.
#
# Environment overrides:
#   OH_SHELL_VERSION     release version to install (tag "v$VALUE" instead
#                        of latest), e.g. OH_SHELL_VERSION=0.1.0
#   OH_SHELL_NO_SETUP    set to 1 to skip the per-user oh-shell-setup step
#   OH_SHELL_NO_WALLPAPERS
#                        set to 1 to skip the wallpaper pack download and
#                        extraction
set -eu

OH_SHELL_REPO_SLUG="ZrisanDev/oh-shell"
OH_SHELL_ASSET="oh-shell-x86_64.pkg.tar.zst"
OH_SHELL_SUM_ASSET="oh-shell-x86_64.pkg.tar.zst.sha256"
OH_SHELL_WALLPAPER_TAG="wallpapers-v1"
OH_SHELL_WALLPAPER_ASSET="wallpapers-laptop.tar"
OH_SHELL_WALLPAPER_SUM_ASSET="wallpapers-laptop.tar.sha256"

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

oh_shell_dir_has_image() {
  # oh_shell_dir_has_image DIR — true when DIR holds at least one
  # regular png/jpg/jpeg file (the only image formats the shell reads).
  # Unmatched globs stay literal and fail the -f test, so an absent or
  # empty folder means "no image".
  oh_shell_wp_dir="$1"
  [ -d "$oh_shell_wp_dir" ] || return 1
  for oh_shell_f in \
    "$oh_shell_wp_dir"/*.png "$oh_shell_wp_dir"/*.PNG \
    "$oh_shell_wp_dir"/*.jpg "$oh_shell_wp_dir"/*.JPG \
    "$oh_shell_wp_dir"/*.jpeg "$oh_shell_wp_dir"/*.JPEG; do
    if [ -f "$oh_shell_f" ]; then
      return 0
    fi
  done
  return 1
}

oh_shell_tar_escapes() {
  # oh_shell_tar_escapes LIST — true when any member name in a
  # `tar -t` listing is absolute or contains a ".." path component,
  # i.e. would extract outside the target folder. Checked BEFORE tar
  # extracts anything.
  while IFS= read -r oh_shell_name; do
    case $oh_shell_name in
      ''|..|../*|*/..|*/../*|/*)
        oh_shell_err "warning: the wallpaper pack contains an unsafe path ('$oh_shell_name'); refusing to extract it"
        return 0
        ;;
    esac
  done < "$1"
  return 1
}

oh_shell_wallpapers() {
  # Install the wallpaper pack (the flat JPG tar published as the
  # wallpapers-v1 release) into the invoking user's
  # ~/oh-shell/wallpapers when that folder holds no image yet. The
  # step is best-effort: every failure warns on stderr and never
  # fails the install. Images already in the folder always win.
  if [ "${OH_SHELL_NO_WALLPAPERS:-0}" = "1" ]; then
    printf 'oh-shell-install: OH_SHELL_NO_WALLPAPERS=1, skipping the wallpaper pack\n'
    return 0
  fi
  if [ "${HOME:-}" = "" ]; then
    oh_shell_err "warning: HOME is not set; skipping the wallpaper pack"
    return 0
  fi
  if ! command -v tar >/dev/null 2>&1; then
    oh_shell_err "warning: tar not found; skipping the wallpaper pack"
    return 0
  fi
  if oh_shell_dir_has_image "$HOME/oh-shell/wallpapers"; then
    printf 'oh-shell-install: %s already has images, keeping them\n' "$HOME/oh-shell/wallpapers"
    return 0
  fi
  oh_shell_wp_base="https://github.com/$OH_SHELL_REPO_SLUG/releases/download/$OH_SHELL_WALLPAPER_TAG"
  printf 'oh-shell-install: downloading the wallpaper pack\n'
  if ! oh_shell_fetch "$oh_shell_wp_base/$OH_SHELL_WALLPAPER_ASSET" "$oh_shell_workdir/$OH_SHELL_WALLPAPER_ASSET" \
     || ! oh_shell_fetch "$oh_shell_wp_base/$OH_SHELL_WALLPAPER_SUM_ASSET" "$oh_shell_workdir/$OH_SHELL_WALLPAPER_SUM_ASSET"; then
    oh_shell_err "warning: downloading the wallpaper pack failed; continuing without wallpapers"
    return 0
  fi
  printf 'oh-shell-install: verifying the wallpaper pack sha256\n'
  if ! (cd "$oh_shell_workdir" && sha256sum -c "$OH_SHELL_WALLPAPER_SUM_ASSET"); then
    oh_shell_err "warning: the wallpaper pack checksum does not match; continuing without wallpapers"
    return 0
  fi
  if ! tar -tf "$oh_shell_workdir/$OH_SHELL_WALLPAPER_ASSET" > "$oh_shell_workdir/wallpaper-members.txt" 2>/dev/null; then
    oh_shell_err "warning: the wallpaper pack cannot be read as a tar archive; continuing without wallpapers"
    return 0
  fi
  # Never extract outside ~/oh-shell/wallpapers: reject absolute paths
  # and any ".." component before tar runs at all.
  if oh_shell_tar_escapes "$oh_shell_workdir/wallpaper-members.txt"; then
    return 0
  fi
  if ! mkdir -p "$HOME/oh-shell/wallpapers"; then
    oh_shell_err "warning: cannot create $HOME/oh-shell/wallpapers; continuing without wallpapers"
    return 0
  fi
  # --skip-old-files: never overwrite an existing file; anything
  # already there (the user's or a previous run's) is kept.
  if ! tar -x --skip-old-files -f "$oh_shell_workdir/$OH_SHELL_WALLPAPER_ASSET" -C "$HOME/oh-shell/wallpapers"; then
    oh_shell_err "warning: extracting the wallpaper pack failed; continuing without wallpapers"
    return 0
  fi
  printf 'oh-shell-install: wallpapers installed in %s\n' "$HOME/oh-shell/wallpapers"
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

  # Per-user setup, skippable. A setup failure is remembered, not
  # fatal-yet: the wallpaper step below still runs (an existing install
  # whose sway check aborts — e.g. a seat-less laptop — still gets
  # wallpapers), and the original status is re-raised afterwards, so
  # the installer's exit status stays exactly what it was.
  oh_shell_setup_status=0
  if [ "${OH_SHELL_NO_SETUP:-0}" = "1" ]; then
    printf 'oh-shell-install: OH_SHELL_NO_SETUP=1, skipping oh-shell-setup\n'
  elif command -v oh-shell-setup >/dev/null 2>&1; then
    printf 'oh-shell-install: running oh-shell-setup as user %s\n' "$(id -un)"
    oh-shell-setup || {
      oh_shell_setup_status=$?
      oh_shell_err "warning: oh-shell-setup failed (exit $oh_shell_setup_status); the wallpaper step still runs"
    }
  else
    oh_shell_err "oh-shell-setup not found after the package install; run it manually as your desktop user"
    exit 1
  fi

  # The wallpaper pack, best-effort: warns and continues, never fails.
  oh_shell_wallpapers

  if [ "$oh_shell_setup_status" -ne 0 ]; then
    exit "$oh_shell_setup_status"
  fi

  printf 'oh-shell-install: done\n'
}

oh_shell_install
