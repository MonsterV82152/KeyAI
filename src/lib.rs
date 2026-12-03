//! KeyAI — a popup AI chatbot for your desktop (bring your own provider).
//!
//! This crate is split into a UI-independent library (the harness core) and a
//! thin binary: paths, configuration, secret resolution, session storage,
//! single-instance handling, the CLI surface, an OpenAI-compatible streaming
//! provider, a tool-calling agent, built-in tools, the egui popup app, and
//! GNOME hotkey management.

pub mod agent;
pub mod app;
pub mod cli;
pub mod config;
pub mod error;
pub mod hotkey;
#[cfg(unix)]
pub mod instance;
pub mod paths;
pub mod provider;
pub mod secret;
pub mod storage;
pub mod tools;

pub use crate::agent::{Agent, AgentEvent};
pub use crate::cli::Cli;
pub use crate::config::{
    expand_tilde, AppConfig, Config, FileSearchConfig, ProviderProfile, ReadFileConfig,
    ToolsConfig, WebFetchConfig, WebSearchConfig,
};
pub use crate::error::{KeyAiError, Result};
pub use crate::paths::{config_file, db_file, ensure_dirs, log_file, socket_path};
pub use crate::provider::{build_provider, ChatMessage, ChatProvider, ProviderEvent, ToolCall};
pub use crate::secret::{resolve_api_key, InMemoryStore, KeyringStore, SecretStore};
pub use crate::storage::{MessageRow, SessionRow, Storage};
pub use crate::tools::{Registry, Tool, ToolContext, ToolOutput};

#[cfg(unix)]
pub use crate::instance::{FirstInstance, Instance, SecondInstance};

/// Shared helpers for tests that mutate process environment variables.
///
/// Environment variables are process-global, so every test that touches them
/// must hold [`ENV_LOCK`] for its whole duration and restore the previous
/// values afterwards (see [`EnvGuard`]).
#[cfg(test)]
pub(crate) mod testutil {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    pub static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Acquire the global env lock, tolerating poisoning from a failed test.
    pub fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Removes the listed env vars on creation and restores their original
    /// values on drop, so tests never leak state into each other.
    pub struct EnvGuard {
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvGuard {
        pub fn new(keys: &[&'static str]) -> Self {
            let saved = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
            for k in keys {
                std::env::remove_var(k);
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}
