# Global hotkey

KeyAI's popup is designed to live on a global hotkey: press to show, press
to hide. The hotkey runs `keyai --toggle`, which starts the popup if it is
not running and toggles visibility if it is (single-instance socket).

The default binding is **`Ctrl+Alt+Space`**.

## GNOME

### Option A — the CLI (recommended)

```sh
keyai --install-hotkey                      # Ctrl+Alt+Space
keyai --install-hotkey '<Control><Super>k'  # custom binding
keyai --remove-hotkey                       # remove it again
```

What `--install-hotkey` does:

1. Checks `XDG_CURRENT_DESKTOP` for GNOME; on other desktops it prints
   manual instructions and exits non-zero **without changing anything**.
2. Reads the `custom-keybindings` slot list from
   `org.gnome.settings-daemon.plugins.media-keys`.
3. Adds a **dedicated slot**
   `/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/keyai/`
   if absent — your existing custom shortcuts are preserved untouched.
4. Sets on that slot: name `KeyAI`, command `<absolute path to keyai>
   --toggle` (the running binary's path, falling back to
   `~/.local/bin/keyai`), and the binding.

Re-running is idempotent: it updates the binding/command in place. The
command prints what it did and how to change it later. `--remove-hotkey`
removes the slot from the list and resets its name/command/binding; it is
also idempotent and never touches other slots.

The installer can do this for you: `./packaging/install-linux.sh --hotkey
[BINDING]`.

### Option B — GNOME Settings GUI

Settings → **Keyboard** → **View and Customize Shortcuts** → **Custom
Shortcuts** → **+**:

- Name: `KeyAI`
- Command: `/home/YOUR_USER/.local/bin/keyai --toggle` (use the absolute
  path; `keyai --toggle` also works if `~/.local/bin` is on the session
  PATH)
- Shortcut: press `Ctrl+Alt+Space` (or whatever you prefer)

### Option C — raw gsettings

Equivalent to what the CLI does (binding example `Ctrl+Alt+Space`):

```sh
SLOT=/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/keyai/
SCHEMA=org.gnome.settings-daemon.plugins.media-keys

# 1. Add the slot to the list (preserve existing entries!).
gsettings get $SCHEMA custom-keybindings
# e.g. @as []  ->  set:
gsettings set $SCHEMA custom-keybindings "['$SLOT']"
# if the list already has entries, append '$SLOT' inside the brackets.

# 2. Configure the slot (relocatable schema SCHEMA:PATH).
gsettings set "$SCHEMA.custom-keybinding:$SLOT" name 'KeyAI'
gsettings set "$SCHEMA.custom-keybinding:$SLOT" command "$HOME/.local/bin/keyai --toggle"
gsettings set "$SCHEMA.custom-keybinding:$SLOT" binding '<Control><Alt>space'
```

Remove it again:

```sh
gsettings reset "$SCHEMA.custom-keybinding:$SLOT" name
gsettings reset "$SCHEMA.custom-keybinding:$SLOT" command
gsettings reset "$SCHEMA.custom-keybinding:$SLOT" binding
# and drop '$SLOT' from the custom-keybindings list.
```

### Changing the binding later

- Re-run `keyai --install-hotkey '<Control><Super>k'`, or
- edit the shortcut in GNOME Settings → Keyboard → Custom Shortcuts, or
- `gsettings set "$SCHEMA.custom-keybinding:$SLOT" binding '<Super>k'`.

Binding syntax is GTK accelerator notation: `<Control>`, `<Alt>`,
`<Shift>`, `<Super>` modifiers plus a key name (`space`, `k`, `F12`, …).

## Other desktops (manual)

Bind a key to `keyai --toggle` (absolute path recommended):

**KDE Plasma** — System Settings → Keyboard → Shortcuts → **Add New** →
Command/URL: `~/.local/bin/keyai --toggle`, then assign the key.

**Sway** — in `~/.config/sway/config`:

```
bindsym Ctrl+Alt+space exec ~/.local/bin/keyai --toggle
```

Reload with `swaymsg reload`.

**Hyprland** — in `~/.config/hyprland/hyprland.conf`:

```
bind = CTRL ALT, space, exec, ~/.local/bin/keyai --toggle
```

**X11 (sxhkd)** — in `~/.config/sxhkd/sxhkdrc`:

```
ctrl + alt + space
    ~/.local/bin/keyai --toggle
```

On native Wayland without XWayland the popup cannot hide (see
[CONFIG.md](CONFIG.md)); the toggle then behaves like show.

## Conflicts & tips

- **Avoid `Super+Space`** on GNOME: it is the default input-source
  (keyboard layout) switcher.
- `Ctrl+Alt+Space` is unused by default GNOME, but some apps grab it
  globally; if nothing happens, pick another binding and check Settings →
  Keyboard for duplicates.
- The app-grid/desktop launch uses `keyai --show` (always reveals), while
  the hotkey uses `--toggle` — launching from the grid never accidentally
  hides the popup.
- After changing the binary location, re-run `--install-hotkey` so the
  shortcut command points at the new absolute path.
