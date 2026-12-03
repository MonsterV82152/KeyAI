//! XDG base-directory locations for KeyAI.
//!
//! All lookups go through `dirs`, which honours `XDG_CONFIG_HOME`,
//! `XDG_DATA_HOME`, `XDG_STATE_HOME`, and `XDG_RUNTIME_DIR` overrides on
//! Linux. Every function returns a [`Result`] because the home directory may
//! be unavailable on exotic systems.

use std::path::PathBuf;

use crate::error::{KeyAiError, Result};

/// Directory name appended to each XDG base directory.
const APP_DIR: &str = "keyai";

fn base_dir(dir: Option<PathBuf>, what: &str) -> Result<PathBuf> {
    dir.map(|d| d.join(APP_DIR))
        .ok_or_else(|| KeyAiError::Other(format!("could not determine the XDG {what} directory")))
}

/// `~/.config/keyai` (or `$XDG_CONFIG_HOME/keyai`).
pub fn config_dir() -> Result<PathBuf> {
    base_dir(dirs::config_dir(), "config")
}

/// `~/.local/share/keyai` (or `$XDG_DATA_HOME/keyai`).
pub fn data_dir() -> Result<PathBuf> {
    base_dir(dirs::data_dir(), "data")
}

/// `~/.local/state/keyai` (or `$XDG_STATE_HOME/keyai`).
pub fn state_dir() -> Result<PathBuf> {
    base_dir(dirs::state_dir(), "state")
}

/// Path of the TOML configuration file.
pub fn config_file() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

/// Path of the SQLite session database.
pub fn db_file() -> Result<PathBuf> {
    Ok(data_dir()?.join("keyai.db"))
}

/// Path of the log file.
pub fn log_file() -> Result<PathBuf> {
    Ok(state_dir()?.join("keyai.log"))
}

/// Path of the single-instance Unix socket.
///
/// Prefers `$XDG_RUNTIME_DIR/keyai.sock`; falls back to
/// `/tmp/keyai-<uid>.sock` when no runtime directory is available.
pub fn socket_path() -> Result<PathBuf> {
    if let Some(runtime) = dirs::runtime_dir() {
        return Ok(runtime.join("keyai.sock"));
    }
    let name = match current_uid() {
        Some(uid) => format!("keyai-{uid}.sock"),
        None => "keyai.sock".to_string(),
    };
    Ok(PathBuf::from("/tmp").join(name))
}

/// Create the config, data, and state directories if they do not exist.
pub fn ensure_dirs() -> Result<()> {
    for dir in [config_dir()?, data_dir()?, state_dir()?] {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// Best-effort uid lookup without a libc dependency.
///
/// On Linux, `/proc/self` is a symlink to `/proc/<pid>`, whose owner is the
/// process uid. Elsewhere we give up and use a uid-less socket name.
#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{env_lock, EnvGuard};

    const XDG_KEYS: &[&str] = &[
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "HOME",
    ];

    #[test]
    fn xdg_overrides_are_respected() {
        let _lock = env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::new(XDG_KEYS);

        let cfg = tmp.path().join("cfg");
        let data = tmp.path().join("data");
        let state = tmp.path().join("state");
        let runtime = tmp.path().join("run");
        std::env::set_var("XDG_CONFIG_HOME", &cfg);
        std::env::set_var("XDG_DATA_HOME", &data);
        std::env::set_var("XDG_STATE_HOME", &state);
        std::env::set_var("XDG_RUNTIME_DIR", &runtime);

        assert_eq!(config_file().unwrap(), cfg.join("keyai/config.toml"));
        assert_eq!(db_file().unwrap(), data.join("keyai/keyai.db"));
        assert_eq!(log_file().unwrap(), state.join("keyai/keyai.log"));
        assert_eq!(socket_path().unwrap(), runtime.join("keyai.sock"));

        ensure_dirs().unwrap();
        assert!(config_dir().unwrap().is_dir());
        assert!(data_dir().unwrap().is_dir());
        assert!(state_dir().unwrap().is_dir());
        // ensure_dirs must be idempotent.
        ensure_dirs().unwrap();
    }

    #[test]
    fn socket_fallback_without_runtime_dir() {
        let _lock = env_lock();
        // EnvGuard removes XDG_RUNTIME_DIR for the duration of the test.
        let _guard = EnvGuard::new(&["XDG_RUNTIME_DIR"]);
        let path = socket_path().unwrap();
        assert!(path.starts_with("/tmp"));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("keyai-") || name == "keyai.sock");
        assert!(name.ends_with(".sock"));
    }
}
