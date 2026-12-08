#!/bin/sh
# get-directdrop.sh: install DirectDrop from GitHub Releases.
#
#   curl -fsSL https://raw.githubusercontent.com/DeveloperMatt02/DirectDrop/main/get-directdrop.sh | bash
#
# Installs the matching build from the latest DeveloperMatt02/DirectDrop release (x86_64 only for
# now):
#   GUI (default): .rpm via dnf/yum on Fedora/RHEL, .deb via apt-get on Debian/Ubuntu, .AppImage
#     into ~/.local/bin everywhere else. Then, if you accept (default no), the Wi-Fi Direct helpers from the
#     CLI tarball (`make install-helpers`: two root helpers started on demand, their polkit rule,
#     a NetworkManager drop-in and a unit that keeps Bluetooth connectable). Without them the GUI
#     still works, over Bluetooth (slow) or the Wi-Fi network both devices are on.
#   CLI: the headless quickshare-direct daemon from the same tarball (`make install`), started
#     for the current user.
# The GUI embeds its own receiver, so installing it disables the daemon: two receivers would
# advertise the same device twice and fight over the per-user Wi-Fi helpers.
#
# Options: --gui / --cli (default: asked when a terminal is attached, else GUI), --no-helpers.
# Environment: DIRECTDROP_EDITION=gui|cli|auto, DIRECTDROP_HELPERS=yes|no.
# Prompts read /dev/tty, so `curl | bash` is safe.
set -eu

REPO=DeveloperMatt02/DirectDrop
APP=directdrop
say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<USAGE
Usage: $0 [--gui|--cli] [--no-helpers] [-h|--help]

Installs DirectDrop from the latest GitHub release (x86_64).
  --gui          desktop app (default)
  --cli          headless quickshare-direct daemon instead of the desktop app
  --auto         ask (when a terminal is attached), else the desktop app
  --no-helpers   with the desktop app: skip the Wi-Fi Direct helpers (root)
Env DIRECTDROP_EDITION=gui|cli|auto and DIRECTDROP_HELPERS=yes|no do the same;
flags win over env. Prompts read /dev/tty, so piping into bash is safe.
USAGE
}

EDITION_FLAG=
HELPERS=${DIRECTDROP_HELPERS:-ask}
for arg in "$@"; do
  case $arg in
    --gui) EDITION_FLAG=gui ;;
    --cli) EDITION_FLAG=cli ;;
    --auto) EDITION_FLAG=auto ;;
    --no-helpers) HELPERS=no ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option '$arg' (see --help)" ;;
  esac
done

[ "$(uname -s)" = Linux ] || die "Linux only"
case $(uname -m) in
  x86_64 | amd64) ARCH=x86_64 DEB_ARCH=amd64 ;;
  *) die "DirectDrop release builds are x86_64 only for now (this machine: $(uname -m)); build from source: https://github.com/$REPO#build-from-source" ;;
esac

EDITION=${EDITION_FLAG:-${DIRECTDROP_EDITION:-auto}}
case $EDITION in
  auto|gui|cli) ;;
  *) die "DIRECTDROP_EDITION must be gui, cli or auto (got '$EDITION')" ;;
esac
case $HELPERS in
  ask|yes|no|1|0|true|false) ;;
  *) die "DIRECTDROP_HELPERS must be yes or no (got '$HELPERS')" ;;
esac

# ask PROMPT: print the answer typed on the terminal; empty when there is none (cron, CI, ...).
ask() {
  answer=
  if { printf '%s' "$1" > /dev/tty; } 2>/dev/null; then
    IFS= read -r answer < /dev/tty 2>/dev/null || answer=
  fi
  printf '%s' "$answer"
}

if [ "$EDITION" = auto ]; then
  case $(ask "
Install which edition?
  1) Desktop app (default)
  2) Headless daemon (CLI)
Choice [1]: ") in
    2|cli|CLI) EDITION=cli ;;
    *) EDITION=gui ;;
  esac
fi

if [ "$(id -u)" -eq 0 ]; then SUDO=
elif command -v sudo >/dev/null; then SUDO=sudo
else SUDO=none
fi
# Run a command as root (sudo when needed).
root() {
  [ "$SUDO" != none ] || die "this step needs root: install sudo or run as root"
  ${SUDO:+$SUDO} "$@"
}

# shellcheck disable=SC1091
[ -r /etc/os-release ] && . /etc/os-release
ID=${ID:-unknown}
LIKE=" $ID ${ID_LIKE:-} "

fetch() { # url dest
  if command -v curl >/dev/null; then curl -fL --retry 3 -o "$2" "$1"
  elif command -v wget >/dev/null; then wget -O "$2" "$1"
  else die "needs curl or wget"; fi
}

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

say "looking up the latest $REPO release"
fetch "https://api.github.com/repos/$REPO/releases/latest" "$TMP/release.json" \
  || die "couldn't reach the GitHub API (offline or rate-limited?)"

# URL of the first release asset whose file name matches the extended regex $1 (whole name).
asset() {
  grep '"browser_download_url"' "$TMP/release.json" | cut -d '"' -f 4 \
    | grep -E "/$1\$" | head -n 1 || true
}

# Install packages with whatever package manager there is (best effort).
pkg_install() {
  [ "$SUDO" != none ] || return 1 # the caller warns; root() would exit
  if command -v dnf >/dev/null; then root dnf install -y "$@"
  elif command -v yum >/dev/null; then root yum install -y "$@"
  elif command -v apt-get >/dev/null; then
    root apt-get update -q || warn "apt-get update failed; trying the install anyway"
    root apt-get install -y "$@"
  elif command -v pacman >/dev/null; then root pacman -S --needed --noconfirm "$@"
  elif command -v zypper >/dev/null; then root zypper --non-interactive install "$@"
  else return 1
  fi
}

# Tools the CLI tarball install and the Wi-Fi helpers need: make (to install), iw and dnsmasq
# (called by the helpers). The rest (systemd, BlueZ, wpa_supplicant, polkit, NetworkManager) is
# part of a normal desktop install.
helper_deps() {
  case $LIKE in
    *" debian "* | *" ubuntu "*) set -- make iw dnsmasq-base ;;
    *) set -- make iw dnsmasq ;;
  esac
  missing=
  for p in make iw dnsmasq; do
    command -v "$p" >/dev/null || [ -x "/usr/sbin/$p" ] || missing="$missing $p"
  done
  [ -n "$missing" ] || return 0
  say "installing$missing"
  pkg_install "$@" || warn "couldn't install$missing: install them yourself"
}

# Download the CLI tarball and run `make TARGET` from it as root.
from_cli_tarball() { # make-target
  # Callers treat a failure here as "skip", so don't let root() exit the script.
  [ "$SUDO" != none ] || { warn "'make $1' needs root: install sudo or run as root"; return 1; }
  url=$(asset "directdrop-cli-linux-$ARCH\.tar\.gz")
  [ -n "$url" ] || { warn "no CLI tarball for $ARCH in the latest $REPO release"; return 1; }
  command -v make >/dev/null || { warn "'make' is not installed"; return 1; }
  say "downloading ${url##*/}"
  fetch "$url" "$TMP/cli.tar.gz" || return 1
  tar -xzf "$TMP/cli.tar.gz" -C "$TMP" || return 1
  src=$TMP/directdrop-cli
  grep -q "^$1:" "$src/Makefile" || { warn "this release's CLI tarball has no 'make $1' yet"; return 1; }
  say "running 'make $1' as root"
  # BIN: older tarballs' Makefiles looked for the binary under core_lib/target/.
  root make -s -C "$src" "$1" BIN="$src/quickshare-direct"
}

# The root half of packaging/scripts/postinstall.sh, without enabling the daemon.
system_setup() {
  [ -d /run/systemd/system ] || return 0
  root systemctl daemon-reload || :
  root systemctl enable --now quickshare-bt-connectable.service >/dev/null 2>&1 \
    || warn "couldn't enable quickshare-bt-connectable.service (keeps Bluetooth connectable for phones)"
  root systemctl try-reload-or-restart NetworkManager.service >/dev/null 2>&1 || :
}

# The daemon listens on 46257/46258: open them if firewalld or ufw is running.
open_firewall() {
  if command -v firewall-cmd >/dev/null && root firewall-cmd --state >/dev/null 2>&1; then
    say "opening the Quick Share ports in firewalld"
    root firewall-cmd -q --reload 2>/dev/null || :
    { root firewall-cmd -q --permanent --add-service=quickshare-direct && root firewall-cmd -q --reload; } \
      || warn "couldn't open the ports in firewalld"
  elif command -v ufw >/dev/null && root ufw status 2>/dev/null | grep -q "Status: active"; then
    say "opening the Quick Share ports in ufw"
    root ufw allow quickshare-direct >/dev/null || warn "couldn't open the ports in ufw"
  fi
}

install_gui() {
  format=appimage
  case $LIKE in
    *" fedora "* | *" rhel "* | *" centos "*)
      if command -v dnf >/dev/null || command -v yum >/dev/null; then format=rpm; fi ;;
    *" debian "* | *" ubuntu "*)
      if command -v apt-get >/dev/null; then format=deb; fi ;;
  esac
  case $format in
    rpm)
      url=$(asset "DirectDrop-[^/]*\.$ARCH\.rpm")
      [ -n "$url" ] || return 1
      file=$TMP/${url##*/}
      say "downloading ${url##*/}"
      fetch "$url" "$file" || die "download failed: $url"
      say "installing with dnf"
      if command -v dnf >/dev/null; then root dnf install -y "$file"
      else root yum install -y "$file"; fi
      ;;
    deb)
      url=$(asset "DirectDrop_[^/]*_$DEB_ARCH\.deb")
      [ -n "$url" ] || return 1
      file=$TMP/${url##*/}
      say "downloading ${url##*/}"
      fetch "$url" "$file" || die "download failed: $url"
      chmod 644 "$file" && chmod 755 "$TMP" # apt's sandbox user must read it
      say "installing with apt"
      root apt-get update -q || warn "apt-get update failed; trying the install anyway"
      root apt-get install -y "$file"
      ;;
    appimage)
      url=$(asset "DirectDrop_[^/]*_$DEB_ARCH\.AppImage")
      [ -n "$url" ] || return 1
      dest="$HOME/.local/bin/$APP"
      mkdir -p "$HOME/.local/bin"
      say "installing ${url##*/} to $dest"
      fetch "$url" "$dest" || die "download failed: $url"
      chmod +x "$dest"
      case ":$PATH:" in
        *":$HOME/.local/bin:"*) ;;
        *) warn "$HOME/.local/bin is not in PATH; add it or run $dest directly" ;;
      esac
      ;;
  esac
}

# The GUI embeds its own receiver: keep a single advertiser on this machine.
# Best effort, never fatal (no systemd / daemon not installed / root without SUDO_USER).
disable_daemon() {
  command -v systemctl >/dev/null 2>&1 || return 0
  # Packages enable it for every user (--global); a per-user disable alone would not stick.
  # Never fatal: root() exits when there is no sudo.
  if [ "$SUDO" != none ] && systemctl --global is-enabled quickshare-direct.service >/dev/null 2>&1; then
    root systemctl --global disable quickshare-direct.service >/dev/null 2>&1 || :
  fi
  if [ "$(id -u)" -eq 0 ]; then
    [ -n "${SUDO_USER:-}" ] || return 0
    sudo -u "$SUDO_USER" XDG_RUNTIME_DIR="/run/user/$(id -u "$SUDO_USER")" \
      systemctl --user disable --now quickshare-direct.service >/dev/null 2>&1 || return 0
  else
    systemctl --user disable --now quickshare-direct.service >/dev/null 2>&1 || return 0
  fi
  say "headless daemon disabled (the desktop app is the receiver now)"
}

start_daemon() {
  command -v systemctl >/dev/null 2>&1 || return 0
  root systemctl --global enable quickshare-direct.service >/dev/null 2>&1 || :
  if [ "$(id -u)" -eq 0 ]; then
    warn "running as root: log in as a normal user and run 'systemctl --user enable --now quickshare-direct'"
    return 0
  fi
  systemctl --user daemon-reload 2>/dev/null || :
  if systemctl --user enable --now quickshare-direct.service >/dev/null 2>&1; then
    say "receiver started"
  else
    warn "couldn't start the receiver now; it starts at your next login (or: systemctl --user enable --now quickshare-direct)"
  fi
}

# Opt-in for now: the helpers add root services and a polkit rule, and the desktop app + helpers
# path still needs wider testing. DIRECTDROP_HELPERS=yes installs them without asking.
want_helpers() {
  case $HELPERS in
    yes|1|true) return 0 ;;
    no|0|false) return 1 ;;
  esac
  case $(ask "
Also install the Wi-Fi Direct helpers? They run as root on demand and let a phone that is not on
your Wi-Fi send at Wi-Fi speed; without them those transfers use Bluetooth (slow). [y/N]: ") in
    y|Y|yes|Yes|YES) return 0 ;;
  esac
  return 1
}

if [ "$EDITION" = cli ]; then
  helper_deps
  from_cli_tarball install || die "couldn't install the CLI daemon"
  system_setup
  open_firewall
  start_daemon
  say "done. Receive: pick '$(uname -n)' in Quick Share on the phone. Send: quickshare-direct send FILE"
  exit 0
fi

install_gui || die "no desktop build for $ARCH in the latest $REPO release"
disable_daemon
if want_helpers; then
  helper_deps
  if from_cli_tarball install-helpers; then
    system_setup
    say "Wi-Fi Direct helpers installed"
  else
    warn "Wi-Fi Direct helpers not installed: DirectDrop still works over Bluetooth and a shared Wi-Fi"
  fi
else
  say "skipped the Wi-Fi Direct helpers (run this installer again to add them)"
fi
say "done. Launch '$APP' (or DirectDrop from the app menu)."
