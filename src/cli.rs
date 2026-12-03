//! Command-line surface. Dispatch lives in `main.rs`: GUI/instance commands,
//! headless `--ask`/`--purge`/`--set-key`, and GNOME hotkey management
//! (`hotkey.rs`).

use std::io::Read;
use std::path::PathBuf;

use clap::Parser;

use crate::error::{KeyAiError, Result};
use crate::secret::{provider_account, SecretStore};

/// KeyAI — a popup AI chatbot (bring your own provider).
#[derive(Debug, Clone, Parser)]
#[command(name = "keyai", version, about, long_about = None)]
pub struct Cli {
    /// Toggle the popup window (starts it if not running).
    #[arg(long)]
    pub toggle: bool,

    /// Show the popup window (starts it if not running).
    #[arg(long)]
    pub show: bool,

    /// Ask the running instance to quit.
    #[arg(long)]
    pub quit: bool,

    /// One-shot question to the agent (headless; streams to stdout).
    #[arg(long, value_name = "PROMPT")]
    pub ask: Option<String>,

    /// Provider id to use for this invocation.
    #[arg(long, value_name = "ID")]
    pub provider: Option<String>,

    /// With --ask: continue the most recent session instead of starting a
    /// new one. Implied when the prompt is `/compact`.
    #[arg(long = "continue")]
    pub continue_session: bool,

    /// Store an API key read from STDIN in the OS keyring (headless).
    /// The argument is a provider id (account `provider:<id>`) or a raw
    /// keyring account containing ':' (e.g. `tool:web_search:brave`).
    /// The secret is never echoed.
    #[arg(long, value_name = "PROVIDER_ID")]
    pub set_key: Option<String>,

    /// Install a global hotkey; defaults to <Control><Alt>space.
    #[arg(
        long,
        value_name = "BINDING",
        num_args = 0..=1,
        default_missing_value = "<Control><Alt>space"
    )]
    pub install_hotkey: Option<String>,

    /// Remove the installed global hotkey.
    #[arg(long)]
    pub remove_hotkey: bool,

    /// Purge sessions older than the configured retention.
    #[arg(long)]
    pub purge: bool,

    /// Use an alternate config file instead of the XDG default.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Verbose logging (debug level).
    #[arg(long)]
    pub verbose: bool,
}

/// Keyring account for a `--set-key` argument: a plain provider id maps to
/// `provider:<id>`; an argument already containing ':' is a raw account
/// (e.g. `tool:web_search:brave`) and is used verbatim.
pub fn set_key_account(arg: &str) -> String {
    if arg.contains(':') {
        arg.to_string()
    } else {
        provider_account(arg)
    }
}

/// Read a secret from `input`, trim trailing newline(s), and store it under
/// the account for `account_arg`. Returns the account written. The secret
/// value is never included in errors. Store backends are injectable so this
/// is unit-testable without a live keyring.
pub fn store_key_from_reader(
    store: &dyn SecretStore,
    account_arg: &str,
    input: &mut dyn Read,
) -> Result<String> {
    let arg = account_arg.trim();
    if arg.is_empty() {
        return Err(KeyAiError::Other(
            "--set-key needs a provider id (or a raw account like tool:web_search:brave)"
                .to_string(),
        ));
    }
    let mut raw = String::new();
    input.read_to_string(&mut raw)?;
    // Only trailing CR/LF are stripped; the secret itself is kept verbatim.
    let secret = raw.trim_end_matches(['\r', '\n']);
    if secret.trim().is_empty() {
        return Err(KeyAiError::Other(
            "no key on STDIN (expected the secret piped in, e.g. printf '%s' \"$KEY\" | keyai --set-key <id>)"
                .to_string(),
        ));
    }
    let account = set_key_account(arg);
    store.set(&account, secret)?;
    Ok(account)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::InMemoryStore;
    use std::io::Cursor;

    #[test]
    fn set_key_flag_parses() {
        let cli = Cli::try_parse_from(["keyai", "--set-key", "alibaba-token-plan"]).unwrap();
        assert_eq!(cli.set_key.as_deref(), Some("alibaba-token-plan"));
        assert!(cli.ask.is_none() && !cli.toggle);
    }

    #[test]
    fn continue_flag_parses() {
        let cli = Cli::try_parse_from(["keyai", "--ask", "hi", "--continue"]).unwrap();
        assert!(cli.continue_session);
        assert_eq!(cli.ask.as_deref(), Some("hi"));
        let cli = Cli::try_parse_from(["keyai", "--ask", "hi"]).unwrap();
        assert!(!cli.continue_session);
    }

    #[test]
    fn account_maps_ids_and_passes_raw_accounts_through() {
        assert_eq!(set_key_account("openrouter"), "provider:openrouter");
        assert_eq!(
            set_key_account("alibaba-token-plan"),
            "provider:alibaba-token-plan"
        );
        assert_eq!(
            set_key_account("tool:web_search:brave"),
            "tool:web_search:brave"
        );
    }

    #[test]
    fn stores_secret_with_trailing_newlines_trimmed() {
        for (input, expected) in [
            ("s3cret\n", "s3cret"),
            ("s3cret\r\n", "s3cret"),
            ("s3cret\n\n", "s3cret"),
            ("s3cret", "s3cret"),
            ("  padded key  \n", "  padded key  "),
        ] {
            let store = InMemoryStore::new();
            let account =
                store_key_from_reader(&store, "openrouter", &mut Cursor::new(input)).unwrap();
            assert_eq!(account, "provider:openrouter");
            assert_eq!(store.get(&account).unwrap().as_deref(), Some(expected));
        }
    }

    #[test]
    fn raw_account_is_stored_verbatim() {
        let store = InMemoryStore::new();
        let account = store_key_from_reader(
            &store,
            "tool:web_search:tavily",
            &mut Cursor::new("tvly-key\n"),
        )
        .unwrap();
        assert_eq!(account, "tool:web_search:tavily");
        assert_eq!(
            store.get("tool:web_search:tavily").unwrap().as_deref(),
            Some("tvly-key")
        );
        assert_eq!(store.get("provider:tool:web_search:tavily").unwrap(), None);
    }

    #[test]
    fn empty_input_or_account_is_rejected_without_storing() {
        let store = InMemoryStore::new();
        for input in ["", "\n", "  \n"] {
            assert!(store_key_from_reader(&store, "openrouter", &mut Cursor::new(input)).is_err());
        }
        assert!(store_key_from_reader(&store, "   ", &mut Cursor::new("s3cret\n")).is_err());
        assert_eq!(store.get("provider:openrouter").unwrap(), None);
    }

    #[test]
    fn store_failure_propagates() {
        struct FailingStore;
        impl SecretStore for FailingStore {
            fn get(&self, _account: &str) -> Result<Option<String>> {
                Ok(None)
            }
            fn set(&self, _account: &str, _secret: &str) -> Result<()> {
                Err(KeyAiError::Secret("backend unavailable".to_string()))
            }
            fn delete(&self, _account: &str) -> Result<()> {
                Ok(())
            }
        }
        let err = store_key_from_reader(&FailingStore, "openrouter", &mut Cursor::new("s3cret\n"))
            .unwrap_err();
        assert!(err.to_string().contains("backend unavailable"));
        // The error must not leak the secret value.
        assert!(!err.to_string().contains("s3cret"));
    }
}
