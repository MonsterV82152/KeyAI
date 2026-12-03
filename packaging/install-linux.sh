#!/usr/bin/env bash
# KeyAI user-local Linux installer (no root required).
#
#   ./packaging/install-linux.sh                     # build release + install
#   ./packaging/install-linux.sh --binary PATH       # install a prebuilt binary
#   ./packaging/install-linux.sh --hotkey [BINDING]  # also register the GNOME hotkey
#   ./packaging/install-linux.sh --uninstall [--hotkey] [--purge-data]
#
# Installs into ~/.local/bin, ~/.local/share/applications, and the hicolor icon
# theme (XDG overrides are honored). Idempotent: re-running refreshes files.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: install-linux.sh [options]

Options:
  --binary PATH       Install this prebuilt binary instead of running cargo build --release.
  --hotkey [BINDING]  After installing, run `keyai --install-hotkey [BINDING]`
                      (GNOME only; default binding <Control><Alt>space).
                      With --uninstall, runs `keyai --remove-hotkey` first.
  --uninstall         Remove the binary, desktop entry, and icon.
  --purge-data        With --uninstall, also delete user config/data/state.
  -h, --help          Show this help.

User config/data is kept on uninstall unless --purge-data is given.
EOF
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(dirname "$SCRIPT_DIR")"

BIN_PATH=""
DO_HOTKEY=0
HOTKEY_BINDING=""
UNINSTALL=0
PURGE_DATA=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary)
      [[ $# -ge 2 ]] || { echo "error: --binary needs a path" >&2; exit 2; }
      BIN_PATH="$2"; shift 2 ;;
    --hotkey)
      DO_HOTKEY=1
      if [[ $# -ge 2 && "$2" != --* ]]; then
        HOTKEY_BINDING="$2"; shift
      fi
      shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    --purge-data) PURGE_DATA=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

HOME_DIR="${HOME:?HOME is not set}"
BIN_DIR="$HOME_DIR/.local/bin"
DATA_HOME="${XDG_DATA_HOME:-$HOME_DIR/.local/share}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME_DIR/.config}"
STATE_HOME="${XDG_STATE_HOME:-$HOME_DIR/.local/state}"
DESKTOP_DIR="$DATA_HOME/applications"
ICON_DIR="$DATA_HOME/icons/hicolor/scalable/apps"
TARGET_BIN="$BIN_DIR/keyai"
TARGET_DESKTOP="$DESKTOP_DIR/dev.keyai.KeyAI.desktop"
TARGET_ICON="$ICON_DIR/keyai.svg"

# Best-effort desktop/icon cache refresh; never fail the install over these.
refresh_caches() {
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$DATA_HOME/icons/hicolor" >/dev/null 2>&1 || true
  fi
}

# ---- uninstall -------------------------------------------------------------
if [[ $UNINSTALL -eq 1 ]]; then
  if [[ $DO_HOTKEY -eq 1 && -x "$TARGET_BIN" ]]; then
    if ! "$TARGET_BIN" --remove-hotkey; then
      echo "note: hotkey removal failed (non-GNOME session?); remove the shortcut manually" >&2
    fi
  fi
  rm -f "$TARGET_BIN" "$TARGET_DESKTOP" "$TARGET_ICON"
  refresh_caches
  if [[ $PURGE_DATA -eq 1 ]]; then
    rm -rf "$CONFIG_HOME/keyai" "$DATA_HOME/keyai" "$STATE_HOME/keyai"
    echo "Purged KeyAI user config/data/state."
  else
    echo "Kept user config/data (use --purge-data to remove it)."
  fi
  echo "KeyAI uninstalled."
  exit 0
fi

# ---- resolve the binary ----------------------------------------------------
if [[ -n "$BIN_PATH" ]]; then
  if [[ ! -f "$BIN_PATH" ]]; then
    echo "error: binary not found: $BIN_PATH" >&2
    exit 1
  fi
  SOURCE_BIN="$BIN_PATH"
else
  if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo not found; install Rust (https://rustup.rs) or pass --binary PATH" >&2
    exit 1
  fi
  echo "Building release binary (cargo build --release)..."
  (cd "$ROOT_DIR" && cargo build --release)
  SOURCE_BIN="$ROOT_DIR/target/release/keyai"
fi
if [[ ! -f "$SOURCE_BIN" ]]; then
  echo "error: expected binary missing: $SOURCE_BIN" >&2
  exit 1
fi
if [[ ! -f "$SCRIPT_DIR/keyai.desktop" || ! -f "$ROOT_DIR/assets/keyai.svg" ]]; then
  echo "error: packaging/keyai.desktop or assets/keyai.svg not found next to the installer" >&2
  exit 1
fi

# ---- install ---------------------------------------------------------------
mkdir -p "$BIN_DIR" "$DESKTOP_DIR" "$ICON_DIR"
install -m 0755 "$SOURCE_BIN" "$TARGET_BIN"

# Desktop entry: same file, but Exec points at the installed absolute path.
# --show (not --toggle) so an app-grid launch always reveals the popup.
while IFS= read -r line || [[ -n "$line" ]]; do
  if [[ "$line" == Exec=* ]]; then
    printf 'Exec="%s" --show\n' "$TARGET_BIN"
  else
    printf '%s\n' "$line"
  fi
done < "$SCRIPT_DIR/keyai.desktop" > "$TARGET_DESKTOP"
chmod 0644 "$TARGET_DESKTOP"

install -m 0644 "$ROOT_DIR/assets/keyai.svg" "$TARGET_ICON"
refresh_caches

# Config/data/state dirs (the app also creates these on first run).
mkdir -p "$CONFIG_HOME/keyai" "$DATA_HOME/keyai" "$STATE_HOME/keyai"

# ---- optional hotkey -------------------------------------------------------
if [[ $DO_HOTKEY -eq 1 ]]; then
  hotkey_ok=1
  if [[ -n "$HOTKEY_BINDING" ]]; then
    "$TARGET_BIN" --install-hotkey "$HOTKEY_BINDING" || hotkey_ok=0
  else
    "$TARGET_BIN" --install-hotkey || hotkey_ok=0
  fi
  if [[ $hotkey_ok -eq 0 ]]; then
    echo "note: automatic hotkey setup failed; see the manual instructions above" >&2
  fi
fi

# ---- next steps ------------------------------------------------------------
echo
echo "KeyAI installed:"
echo "  binary:  $TARGET_BIN"
echo "  desktop: $TARGET_DESKTOP"
echo "  icon:    $TARGET_ICON"
echo
echo "Next steps:"
if [[ ":$PATH:" != *":$BIN_DIR:"* ]]; then
  echo "  1. Add $BIN_DIR to your PATH (it is not there yet)."
else
  echo "  1. $BIN_DIR is already on your PATH."
fi
echo "  2. Run 'keyai' or launch KeyAI from your app grid."
echo "     First run opens the bring-your-own-provider onboarding."
if [[ $DO_HOTKEY -eq 1 ]]; then
  echo "  3. Press your hotkey (default Ctrl+Alt+Space) to toggle the popup."
else
  echo "  3. Optional: register the GNOME hotkey with 'keyai --install-hotkey'."
fi
echo "  Docs: $ROOT_DIR/README.md and $ROOT_DIR/docs/"
