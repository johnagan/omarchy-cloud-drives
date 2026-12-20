#!/usr/bin/env bash
# Build and install Cloud Drives into the running Omarchy shell.
#
#   ./install.sh             build release binary, copy into ~/.config/omarchy/plugins, enable widget
#   ./install.sh --link      build release binary and symlink checkout (for development)
#   ./install.sh --uninstall stop the service, disable the widget, remove what this script installed
#   --no-restart             on an update, don't restart the shell and daemon
#   --no-enable              install without adding the widget to the bar
set -euo pipefail

SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PLUGIN_ID="johnagan.cloud-drives"
PLUGIN_DIR="$HOME/.config/omarchy/plugins/$PLUGIN_ID"
FOLIO_PLUGIN_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/folio/plugins/cloud-drives"
CLI_LINK="$HOME/.local/bin/cloud-drives"
MARKER=".cloud-drives-install"
COPIED=(manifest.json ui bin assets folio-plugin LICENSE README.md)
MODE="copy"
ENABLE=true
RESTART=true
UPDATE=false

for arg in "$@"; do
  case "$arg" in
    --copy) MODE="copy" ;;
    --link) MODE="link" ;;
    --no-enable) ENABLE=false ;;
    --no-restart) RESTART=false ;;
    --uninstall) MODE="uninstall" ;;
    -h|--help)
      sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) echo "Unknown option: $arg" >&2; exit 1 ;;
  esac
done

say() { printf '\033[1;32m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m==>\033[0m %s\n' "$*" >&2; }

run_cargo() {
  if command -v cargo >/dev/null 2>&1; then
    cargo "$@"
  elif command -v mise >/dev/null 2>&1; then
    mise exec -- cargo "$@"
  else
    echo "cargo not found. Install Rust (e.g. mise use -g rust@stable) and try again." >&2
    exit 1
  fi
}

is_ours() {
  if [[ -L $PLUGIN_DIR ]]; then
    local target
    target="$(readlink -f "$PLUGIN_DIR")" || return 1
    grep -q "\"id\": \"$PLUGIN_ID\"" "$target/manifest.json" 2>/dev/null
  else
    [[ -f $PLUGIN_DIR/$MARKER ]]
  fi
}

cli_link_is_ours() {
  [[ -L $CLI_LINK && "$(readlink -m "$CLI_LINK")" == "$(readlink -m "$PLUGIN_DIR/bin/cloud-drives")" ]]
}

reload_shell() {
  command -v omarchy-shell >/dev/null 2>&1 && omarchy-shell shell rescanPlugins >/dev/null 2>&1 || true
}

stop_daemon() {
  local bin="$PLUGIN_DIR/bin/cloud-drives"
  [[ -x $bin ]] || bin="$SRC/bin/cloud-drives"
  if [[ -x $bin ]]; then
    "$bin" stop >/dev/null 2>&1 || true
  fi
}

daemon_busy() {
  local bin="$PLUGIN_DIR/bin/cloud-drives"
  [[ -x $bin ]] || bin="$SRC/bin/cloud-drives"
  if [[ ! -x $bin ]]; then
    echo 0
    return
  fi
  "$bin" status --json 2>/dev/null | jq -r '(.summary.uploads // 0) + (.summary.syncing // 0)' 2>/dev/null || echo 0
}

wait_until_idle() {
  local i
  [[ $(daemon_busy) == 0 ]] && return 0
  say "Waiting for Cloud Drives daemon to finish syncing"
  for i in {1..30}; do
    sleep 1
    [[ $(daemon_busy) == 0 ]] && return 0
  done
  return 1
}

restart_after_update() {
  $UPDATE && $RESTART || return 0
  if wait_until_idle; then
    stop_daemon
  else
    warn "Daemon is still uploading or syncing, so it keeps running the old version. Later: cloud-drives stop"
  fi
  if command -v omarchy-restart-shell >/dev/null 2>&1; then
    say "Restarting the shell to load the new widget"
    omarchy-restart-shell >/dev/null 2>&1 || warn "Could not restart the shell: omarchy restart shell"
  else
    warn "Restart the shell to load the new widget"
  fi
}

if [[ $MODE == "uninstall" ]]; then
  REMOVE_CLI=false
  cli_link_is_ours && REMOVE_CLI=true
  if command -v omarchy >/dev/null 2>&1; then
    omarchy plugin disable "$PLUGIN_ID" >/dev/null 2>&1 || true
  fi
  stop_daemon
  if [[ -e $PLUGIN_DIR || -L $PLUGIN_DIR ]]; then
    if is_ours; then
      if [[ -L $PLUGIN_DIR ]]; then rm "$PLUGIN_DIR"; else rm -rf "$PLUGIN_DIR"; fi
      say "Removed $PLUGIN_DIR"
    else
      warn "Left $PLUGIN_DIR alone: it wasn't installed by this script (use: omarchy plugin remove $PLUGIN_ID)"
    fi
  fi
  if $REMOVE_CLI; then
    rm "$CLI_LINK"
    say "Removed $CLI_LINK"
  fi
  if [[ -f $FOLIO_PLUGIN_DIR/$MARKER ]]; then
    rm -rf "$FOLIO_PLUGIN_DIR"
    say "Removed $FOLIO_PLUGIN_DIR"
  fi
  reload_shell
  say "Uninstalled. Your settings (~/.config/cloud-drives), rclone accounts and local folders were kept."
  exit 0
fi

command -v rclone >/dev/null 2>&1 || warn "rclone is not installed: sudo pacman -S rclone"
command -v fusermount3 >/dev/null 2>&1 || warn "fusermount3 is missing: sudo pacman -S fuse3"

say "Building cloud-drives (Rust release binary)"
(cd "$SRC" && run_cargo build --release)
mkdir -p "$SRC/bin"
install -m 755 "$SRC/target/release/cloud-drives" "$SRC/bin/cloud-drives"

mkdir -p "$(dirname "$PLUGIN_DIR")"
if [[ -e $PLUGIN_DIR || -L $PLUGIN_DIR ]]; then
  UPDATE=true
  if [[ $MODE == "link" && -L $PLUGIN_DIR && "$(readlink -f "$PLUGIN_DIR")" == "$SRC" ]]; then
    say "Already linked to this checkout"
  elif is_ours; then
    if [[ -L $PLUGIN_DIR ]]; then rm "$PLUGIN_DIR"; else rm -rf "$PLUGIN_DIR"; fi
  else
    warn "$PLUGIN_DIR exists and wasn't installed by this script."
    exit 1
  fi
fi

if [[ ! -e $PLUGIN_DIR ]]; then
  if [[ $MODE == "link" ]]; then
    ln -s "$SRC" "$PLUGIN_DIR"
    say "Linked $PLUGIN_DIR -> $SRC"
  else
    mkdir -p "$PLUGIN_DIR"
    for entry in "${COPIED[@]}"; do
      [[ -e $SRC/$entry ]] && cp -a "$SRC/$entry" "$PLUGIN_DIR/"
    done
    touch "$PLUGIN_DIR/$MARKER"
    say "Copied to $PLUGIN_DIR"
  fi
fi

mkdir -p "$(dirname "$CLI_LINK")"
if [[ ! -e $CLI_LINK && ! -L $CLI_LINK ]] || cli_link_is_ours; then
  ln -sfn "$PLUGIN_DIR/bin/cloud-drives" "$CLI_LINK"
  say "Linked $CLI_LINK"
else
  warn "Left $CLI_LINK alone (it isn't ours)"
fi

if [[ -d $SRC/folio-plugin ]]; then
  if [[ ! -e $FOLIO_PLUGIN_DIR ]] || [[ -f $FOLIO_PLUGIN_DIR/$MARKER ]]; then
    rm -rf "$FOLIO_PLUGIN_DIR"
    mkdir -p "$FOLIO_PLUGIN_DIR/icons"
    chmod 755 "$FOLIO_PLUGIN_DIR" "$FOLIO_PLUGIN_DIR/icons"
    install -m 644 "$SRC/folio-plugin/manifest.json" "$FOLIO_PLUGIN_DIR/manifest.json"
    install -m 644 "$SRC/folio-plugin/cloud-drive.svg" "$FOLIO_PLUGIN_DIR/cloud-drive.svg"
    for svg in "$SRC/folio-plugin/icons/"*.svg; do
      [[ -f $svg ]] && install -m 644 "$svg" "$FOLIO_PLUGIN_DIR/icons/$(basename "$svg")"
    done
    install -m 755 "$SRC/folio-plugin/drives" "$FOLIO_PLUGIN_DIR/drives"
    install -m 644 /dev/null "$FOLIO_PLUGIN_DIR/$MARKER"
    say "Installed Folio sidebar plugin to $FOLIO_PLUGIN_DIR"
  else
    warn "Left $FOLIO_PLUGIN_DIR alone (it wasn't installed by this script)"
  fi
fi

reload_shell
if $ENABLE && command -v omarchy >/dev/null 2>&1; then
  enabled=false
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    if omarchy plugin enable "$PLUGIN_ID" >/dev/null 2>&1; then enabled=true; break; fi
    sleep 0.5
  done
  if $enabled; then
    say "Enabled the Cloud Drives widget in the bar"
  else
    warn "Could not enable the widget automatically: omarchy plugin enable $PLUGIN_ID"
  fi
fi
restart_after_update
say "Done. Click the cloud in the bar, or run: cloud-drives status"
