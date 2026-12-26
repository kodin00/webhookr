#!/bin/sh
# Install or update webhookr from the latest GitHub release (Linux, x86_64 and
# aarch64). Installs the binary and, when systemd is present, configures a
# webhookr service so the daemon starts on boot and restarts on failure. On a
# first install from a terminal it then starts the setup wizard.
#
# The same command updates an existing install, which must never surprise anyone:
# with a config in place the wizard is only mentioned, not started, and this
# script never touches the operating system's own packages.
#
#   WEBHOOKR_NO_INIT=1     never start the wizard
#   WEBHOOKR_USER=name     account the service runs as (default: the one it
#                          already runs as, else whoever runs this)
#   WEBHOOKR_INSTALL_DIR   where the binary goes (default /usr/local/bin)
#
# The release workflow bakes the real repo into the __REPO__ placeholder; run
# locally from a checkout with: REPO=owner/repo ./install.sh
set -eu

REPO="${REPO:-__REPO__}"
INSTALL_DIR="${WEBHOOKR_INSTALL_DIR:-/usr/local/bin}"
BIN="$INSTALL_DIR/webhookr"
UNIT=/etc/systemd/system/webhookr.service

say() { echo "webhookr: $*"; }
die() {
  echo "webhookr: $*" >&2
  exit 1
}

# Minimal images have no sudo, and root does not need it.
as_root() {
  if [ "$(id -u)" -eq 0 ]; then
    "$@"
  elif command -v sudo >/dev/null 2>&1; then
    sudo "$@"
  else
    die "root access is needed for: $* (sudo is not installed; run this as root)"
  fi
}

home_of() { getent passwd "$1" | cut -d: -f6; }

# The daemon reads its config from this account's home, so an update keeps the
# account the service already has: another one would look like every project had
# vanished. SUDO_USER covers a first `curl ... | sudo sh`.
pick_user() {
  if [ -n "${WEBHOOKR_USER:-}" ]; then
    echo "$WEBHOOKR_USER"
  elif [ -f "$UNIT" ]; then
    unit_user="$(sed -n 's/^User=//p' "$UNIT" | tail -n 1)"
    echo "${unit_user:-root}"
  elif [ "$(id -u)" -eq 0 ] && [ -n "${SUDO_USER:-}" ]; then
    echo "$SUDO_USER"
  else
    id -un
  fi
}

# Whether webhookr has been set up for the service account. Another account's
# home may be closed to whoever runs this, so that one is checked as root.
has_config() {
  config="$run_home/.config/webhookr/config.json"
  if [ "$(id -un)" = "$run_user" ]; then
    [ -f "$config" ] && return 0
  else
    as_root test -f "$config" && return 0
  fi
  # A unit drop-in can put the config elsewhere. Then it was set up by hand.
  [ "$systemd" = yes ] &&
    systemctl show webhookr --property=Environment 2>/dev/null | grep -q 'WEBHOOKR_CONFIG'
}

# A terminal to talk to. Under `curl | sh` stdin is this script, so the question
# is whether /dev/tty opens; it exists but fails without a controlling terminal.
has_tty() { [ -t 1 ] && (: </dev/tty) 2>/dev/null; }

# Run webhookr as the service account, with the environment the service will
# have: XDG_* from this shell would put the config where the daemon never looks.
as_service_user() {
  set -- env -u XDG_CONFIG_HOME -u XDG_DATA_HOME \
    HOME="$run_home" USER="$run_user" LOGNAME="$run_user" "$@"
  if [ "$(id -un)" = "$run_user" ]; then
    "$@"
  elif [ "$(id -u)" -eq 0 ]; then
    # Part of util-linux, so it is there even when sudo is not.
    runuser -u "$run_user" -- "$@"
  else
    sudo -u "$run_user" -- "$@"
  fi
}

init_command() {
  command="$BIN init"
  [ "$INSTALL_DIR" != /usr/local/bin ] || command="webhookr init"
  # Under `curl ... | sudo sh` the next prompt belongs to SUDO_USER again.
  if [ "${SUDO_USER:-$(id -un)}" = "$run_user" ]; then
    echo "$command"
  elif command -v sudo >/dev/null 2>&1; then
    echo "sudo -u $run_user -H $command"
  else
    echo "su - $run_user -c '$command'"
  fi
}

install_binary() {
  asset="webhookr-linux-$arch"
  base="https://github.com/$REPO/releases/latest/download"
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT

  say "downloading $asset ..."
  curl -fsSL "$base/$asset" -o "$tmp/$asset" || die "could not download $base/$asset"
  curl -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS" || die "could not download $base/SHA256SUMS"

  # Verify the download against the published checksum. `sha256sum` marks names
  # with a '*' in binary mode.
  expected="$(awk -v a="$asset" '{ sub(/^\*/, "", $2) } $2 == a { print $1; exit }' "$tmp/SHA256SUMS")"
  actual="$(sha256sum "$tmp/$asset" | awk '{ print $1 }')"
  [ -n "$expected" ] || die "SHA256SUMS has no entry for $asset; not installing it"
  [ "$expected" = "$actual" ] ||
    die "checksum mismatch for $asset (corrupt download, or a release was just published; try again)"

  say "installing to $BIN ..."
  # Without sudo when the directory is already ours.
  mkdir -p "$INSTALL_DIR" 2>/dev/null || as_root mkdir -p "$INSTALL_DIR"
  privileged=as_root
  [ ! -w "$INSTALL_DIR" ] || privileged=
  # Tried out under another name first, so a build this system cannot run never
  # replaces one that works. Not in $tmp: /tmp is often mounted noexec.
  $privileged install -m 0755 "$tmp/$asset" "$BIN.new"
  if ! version="$("$BIN.new" --version 2>&1)"; then
    $privileged rm -f "$BIN.new"
    die "this build does not run here, so nothing was changed: $version"
  fi
  $privileged mv -f "$BIN.new" "$BIN"
  rm -rf "$tmp"
  trap - EXIT
}

install_service() {
  say "configuring systemd service (runs as $run_user) ..."
  as_root tee "$UNIT" >/dev/null <<EOF
[Unit]
Description=webhookr webhook runner
# Only an order: without Docker installed, docker.service is ignored.
After=network-online.target docker.service
Wants=network-online.target

[Service]
User=${run_user}
ExecStart=${BIN} serve
# always, not on-failure: a self-update exits deliberately so the new binary is
# the one that comes back, and on-failure would stop the service instead.
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF
  as_root systemctl daemon-reload
  as_root systemctl enable webhookr
  # systemd refuses to start a service that failed too often until told to forget.
  as_root systemctl reset-failed webhookr 2>/dev/null || true
  as_root systemctl restart webhookr
}

# One function, called on the last line: the shell has then read the whole
# script before running any of it. A download cut short does nothing, and
# commands that read stdin cannot swallow the rest of the script.
main() {
  [ "$(uname -s)" = Linux ] || die "unsupported OS: $(uname -s) (Linux only)"
  case "$(uname -m)" in
    x86_64 | amd64) arch="x86_64" ;;
    aarch64 | arm64) arch="aarch64" ;;
    *) die "unsupported architecture: $(uname -m) (x86_64 and aarch64 only)" ;;
  esac

  # systemctl can be installed without systemd running, as in a container.
  systemd=no
  if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemd=yes
  fi
  run_user="$(pick_user)"
  run_home="$(home_of "$run_user")"
  [ -n "$run_home" ] || die "there is no account named $run_user here"

  configured=no
  if has_config; then configured=yes; fi

  install_binary
  if [ "$systemd" = yes ]; then
    install_service
  else
    say "systemd not detected; run '$BIN serve' under your own supervisor" >&2
  fi
  say "installed $version"

  if [ "$configured" = yes ]; then
    say "keeping the existing setup. To go through server setup: $(init_command)"
  elif [ -n "${WEBHOOKR_NO_INIT:-}" ] || ! has_tty; then
    say "next, set up this server: $(init_command)"
  else
    # The service account may not be allowed into the current directory.
    cd "$run_home" 2>/dev/null || cd /
    # An abandoned wizard is not a failed install.
    as_service_user "$BIN" init </dev/tty ||
      say "setup did not finish. To start it again: $(init_command)"
  fi
}

main "$@"
