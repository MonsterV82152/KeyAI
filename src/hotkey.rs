//! GNOME global-hotkey management (M6).
//!
//! `keyai --install-hotkey [BINDING]` registers a *dedicated* custom-keybinding
//! slot (`keyai/`) under `org.gnome.settings-daemon.plugins.media-keys` via
//! `gsettings`, pointing at `<this binary> --toggle`. Existing custom slots
//! are preserved; re-running only updates the KeyAI slot (idempotent).
//! `keyai --remove-hotkey` removes the slot and resets its keys.
//!
//! GNOME is detected through `XDG_CURRENT_DESKTOP`; on other desktops the CLI
//! prints manual instructions (KDE/Sway/Hyprland) and exits non-zero without
//! touching any settings. The list/command helpers are pure functions so they
//! can be unit-tested without a live `gsettings`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{KeyAiError, Result};

/// The dedicated custom-keybinding slot owned by KeyAI. Never reuse or
/// rewrite any other slot.
pub const KEYAI_SLOT: &str =
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/keyai/";

/// Binding used when `--install-hotkey` is passed without a value.
pub const DEFAULT_BINDING: &str = "<Control><Alt>space";

/// Shortcut display name shown in GNOME Settings.
const SHORTCUT_NAME: &str = "KeyAI";

const MEDIA_KEYS_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
const LIST_KEY: &str = "custom-keybindings";
const SLOT_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";

/// Whether the session is GNOME. `XDG_CURRENT_DESKTOP` is a colon-separated
/// list (e.g. `ubuntu:GNOME`); any GNOME entry counts, case-insensitively.
pub fn is_gnome(desktop: Option<&str>) -> bool {
    desktop.is_some_and(|d| {
        d.split(':')
            .any(|part| part.trim().eq_ignore_ascii_case("gnome"))
    })
}

/// Parse the GVariant `as` output of `gsettings get … custom-keybindings`:
/// `@as []` when empty, otherwise `['/path/one/', '/path/two/']`.
pub fn parse_slot_list(raw: &str) -> Result<Vec<String>> {
    let text = raw.trim();
    let text = text.strip_prefix("@as").map(str::trim).unwrap_or(text);
    let inner = text
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .ok_or_else(|| KeyAiError::Other(format!("unexpected gsettings list output: {raw:?}")))?;
    let inner = inner.trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut slots = Vec::new();
    for item in inner.split(',') {
        let item = item.trim();
        let path = item
            .strip_prefix('\'')
            .and_then(|t| t.strip_suffix('\''))
            .ok_or_else(|| {
                KeyAiError::Other(format!("unquoted slot path in gsettings output: {item:?}"))
            })?;
        if !path.starts_with('/') {
            return Err(KeyAiError::Other(format!(
                "slot path must be absolute: {path:?}"
            )));
        }
        slots.push(path.to_string());
    }
    Ok(slots)
}

/// Serialize a slot list back into GVariant `as` syntax for `gsettings set`.
pub fn format_slot_list(slots: &[String]) -> String {
    if slots.is_empty() {
        return "@as []".to_string();
    }
    let items: Vec<String> = slots.iter().map(|s| format!("'{s}'")).collect();
    format!("[{}]", items.join(", "))
}

/// Append the KeyAI slot if absent, preserving every existing slot and its
/// order. Idempotent.
pub fn insert_slot(slots: &[String]) -> Vec<String> {
    let mut out = slots.to_vec();
    if !out.iter().any(|s| s == KEYAI_SLOT) {
        out.push(KEYAI_SLOT.to_string());
    }
    out
}

/// Drop the KeyAI slot, keeping every other slot. Idempotent.
pub fn remove_slot(slots: &[String]) -> Vec<String> {
    slots.iter().filter(|s| *s != KEYAI_SLOT).cloned().collect()
}

/// The shortcut command: an absolute binary path plus ` --toggle`.
pub fn toggle_command(exe: &Path) -> String {
    format!("{} --toggle", exe.display())
}

/// Absolute path of the running binary; falls back to the installer's
/// default location `~/.local/bin/keyai` when `current_exe` is unavailable.
pub fn resolve_exe() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if exe.is_absolute() {
            return Ok(exe);
        }
    }
    let home = dirs::home_dir()
        .ok_or_else(|| KeyAiError::Other("could not determine the home directory".to_string()))?;
    Ok(home.join(".local/bin/keyai"))
}

/// Install (or update) the KeyAI GNOME shortcut. GNOME-only; on other
/// desktops prints manual instructions and returns an error (non-zero exit).
pub fn install(binding: &str) -> Result<()> {
    let binding = binding.trim();
    if binding.is_empty() {
        return Err(KeyAiError::Other(
            "hotkey binding must not be empty (e.g. '<Control><Alt>space')".to_string(),
        ));
    }
    ensure_gnome()?;
    let command = toggle_command(&resolve_exe()?);

    let raw = gsettings(&["get", MEDIA_KEYS_SCHEMA, LIST_KEY])?;
    let slots = parse_slot_list(&raw)?;
    let updated = insert_slot(&slots);
    if updated != slots {
        gsettings(&[
            "set",
            MEDIA_KEYS_SCHEMA,
            LIST_KEY,
            &format_slot_list(&updated),
        ])?;
    }
    let slot_schema = relocatable_slot_schema();
    gsettings(&["set", &slot_schema, "name", SHORTCUT_NAME])?;
    gsettings(&["set", &slot_schema, "command", &command])?;
    gsettings(&["set", &slot_schema, "binding", binding])?;

    println!("Installed GNOME shortcut \"{SHORTCUT_NAME}\": {binding} -> {command}");
    println!("Slot: {KEYAI_SLOT}");
    println!("Change it later: GNOME Settings -> Keyboard -> View and Customize Shortcuts");
    println!("  -> Custom Shortcuts, or re-run: keyai --install-hotkey '<Control><Super>k'");
    println!("Remove it: keyai --remove-hotkey");
    Ok(())
}

/// Remove the KeyAI GNOME shortcut and reset its slot keys. Idempotent;
/// other custom shortcuts are never touched.
pub fn remove() -> Result<()> {
    ensure_gnome()?;
    let raw = gsettings(&["get", MEDIA_KEYS_SCHEMA, LIST_KEY])?;
    let slots = parse_slot_list(&raw)?;
    let updated = remove_slot(&slots);
    let had_slot = updated != slots;
    if had_slot {
        gsettings(&[
            "set",
            MEDIA_KEYS_SCHEMA,
            LIST_KEY,
            &format_slot_list(&updated),
        ])?;
    }
    let slot_schema = relocatable_slot_schema();
    for key in ["name", "command", "binding"] {
        gsettings(&["reset", &slot_schema, key])?;
    }
    if had_slot {
        println!("Removed the KeyAI GNOME shortcut (slot {KEYAI_SLOT}).");
    } else {
        println!("No KeyAI shortcut slot was registered; nothing to remove.");
    }
    println!("Other custom shortcuts were left untouched.");
    Ok(())
}

/// `SCHEMA:PATH` form addressing the relocatable per-slot schema.
fn relocatable_slot_schema() -> String {
    format!("{SLOT_SCHEMA}:{KEYAI_SLOT}")
}

/// Require a GNOME session; otherwise print concise manual instructions and
/// fail without changing anything.
fn ensure_gnome() -> Result<()> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    if is_gnome(desktop.as_deref()) {
        return Ok(());
    }
    println!(
        "Automatic hotkey setup is GNOME-only (XDG_CURRENT_DESKTOP={}).",
        desktop.as_deref().unwrap_or("unset")
    );
    println!("Bind a key to `keyai --toggle` manually:");
    println!("  KDE Plasma: System Settings -> Keyboard -> Shortcuts -> Add New ->");
    println!("              Command/URL: keyai --toggle, then assign a key.");
    println!("  Sway:       bindsym Ctrl+Alt+space exec keyai --toggle");
    println!("              (in ~/.config/sway/config, then reload)");
    println!("  Hyprland:   bind = CTRL ALT, space, exec, keyai --toggle");
    println!("              (in ~/.config/hyprland/hyprland.conf)");
    Err(KeyAiError::Other(
        "no GNOME session detected; nothing was changed".to_string(),
    ))
}

/// Run `gsettings` with the given arguments, returning trimmed stdout.
/// Spawn failures and non-zero exits become errors with context.
fn gsettings(args: &[&str]) -> Result<String> {
    let output = Command::new("gsettings").args(args).output().map_err(|e| {
        KeyAiError::Other(format!(
            "could not run gsettings: {e} (is it installed? on Debian/Ubuntu: libglib2.0-bin)"
        ))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(KeyAiError::Other(format!(
            "gsettings {} failed: {stderr}",
            args.join(" ")
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn default_binding_is_ctrl_alt_space() {
        assert_eq!(DEFAULT_BINDING, "<Control><Alt>space");
    }

    #[test]
    fn parse_empty_list_variants() {
        for raw in ["@as []", "[]", "  @as []  ", "[ ]"] {
            assert_eq!(parse_slot_list(raw).unwrap(), Vec::<String>::new());
        }
    }

    #[test]
    fn parse_single_and_multiple_slots() {
        assert_eq!(
            parse_slot_list(
                "['/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/custom0/']"
            )
            .unwrap(),
            slots(&["/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/custom0/"])
        );
        assert_eq!(
            parse_slot_list("['/a/', '/b/']").unwrap(),
            slots(&["/a/", "/b/"])
        );
    }

    #[test]
    fn parse_rejects_malformed_output() {
        for raw in [
            "not-a-list",
            "['/unterminated/",
            "[/no/quotes/]",
            "['relative/path/']",
            "",
        ] {
            assert!(parse_slot_list(raw).is_err(), "should reject: {raw:?}");
        }
    }

    #[test]
    fn insert_preserves_existing_and_is_idempotent() {
        let existing = slots(&["/custom0/", "/custom1/"]);
        let once = insert_slot(&existing);
        assert_eq!(once, slots(&["/custom0/", "/custom1/", KEYAI_SLOT]));
        // Re-running must not duplicate the slot or reorder anything.
        assert_eq!(insert_slot(&once), once);
        // Empty list gains exactly the KeyAI slot.
        assert_eq!(insert_slot(&[]), slots(&[KEYAI_SLOT]));
    }

    #[test]
    fn remove_keeps_other_slots_and_is_idempotent() {
        let with_keyai = slots(&["/custom0/", KEYAI_SLOT, "/custom1/"]);
        let removed = remove_slot(&with_keyai);
        assert_eq!(removed, slots(&["/custom0/", "/custom1/"]));
        assert_eq!(remove_slot(&removed), removed);
        assert_eq!(remove_slot(&[]), Vec::<String>::new());
    }

    #[test]
    fn format_round_trips_through_parse() {
        for list in [
            slots(&[]),
            slots(&[KEYAI_SLOT]),
            slots(&["/custom0/", KEYAI_SLOT, "/custom1/"]),
        ] {
            let text = format_slot_list(&list);
            assert_eq!(parse_slot_list(&text).unwrap(), list);
        }
        assert_eq!(format_slot_list(&[]), "@as []");
    }

    #[test]
    fn toggle_command_uses_absolute_path_and_toggle_flag() {
        assert_eq!(
            toggle_command(Path::new("/home/user/.local/bin/keyai")),
            "/home/user/.local/bin/keyai --toggle"
        );
        assert_eq!(
            toggle_command(Path::new("/usr/bin/keyai")),
            "/usr/bin/keyai --toggle"
        );
    }

    #[test]
    fn gnome_detection_handles_desktop_lists() {
        for desktop in ["GNOME", "gnome", "ubuntu:GNOME", "GNOME-Classic:GNOME"] {
            assert!(is_gnome(Some(desktop)), "should detect: {desktop}");
        }
        // Exact entry match: "GNOME-Flashback" alone is not the GNOME shell.
        for desktop in ["KDE", "sway", "Hyprland", "ubuntu:GNOME-Flashback", ""] {
            assert!(!is_gnome(Some(desktop)), "should not detect: {desktop}");
        }
        assert!(!is_gnome(None));
    }
}
