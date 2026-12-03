//! API-key resolution: OS keyring first, env overrides, insecure fallback last.
//!
//! KeyAI is BYOP (bring your own provider): no keys are bundled. Secret values
//! are never logged, and [`ProviderProfile`]'s `Debug` impl redacts the
//! plaintext fallback.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::config::ProviderProfile;
use crate::error::{KeyAiError, Result};

/// Keyring service name under which KeyAI stores provider credentials.
pub const KEYRING_SERVICE: &str = "dev.keyai.KeyAI";

/// Abstraction over a secret backend so tests (and alternative stores) can
/// run without a live system keyring.
pub trait SecretStore {
    /// Fetch a secret; `Ok(None)` means "not stored", not an error.
    fn get(&self, account: &str) -> Result<Option<String>>;
    fn set(&self, account: &str, secret: &str) -> Result<()>;
    /// Deleting an absent account is a no-op, not an error.
    fn delete(&self, account: &str) -> Result<()>;
}

/// OS keyring backend (Secret Service on Linux, Keychain on macOS,
/// Credential Manager on Windows) via the `keyring` crate.
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringStore;

impl KeyringStore {
    pub fn new() -> Self {
        Self
    }

    fn entry(&self, account: &str) -> Result<keyring::Entry> {
        keyring::Entry::new(KEYRING_SERVICE, account)
            .map_err(|e| KeyAiError::Secret(format!("keyring entry for '{account}': {e}")))
    }
}

impl SecretStore for KeyringStore {
    fn get(&self, account: &str) -> Result<Option<String>> {
        let entry = self.entry(account)?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(KeyAiError::Secret(format!(
                "keyring read for '{account}': {e}"
            ))),
        }
    }

    fn set(&self, account: &str, secret: &str) -> Result<()> {
        self.entry(account)?
            .set_password(secret)
            .map_err(|e| KeyAiError::Secret(format!("keyring write for '{account}': {e}")))
    }

    fn delete(&self, account: &str) -> Result<()> {
        match self.entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(KeyAiError::Secret(format!(
                "keyring delete for '{account}': {e}"
            ))),
        }
    }
}

/// In-memory store for tests and ephemeral use. Thread-safe.
#[derive(Debug, Default)]
pub struct InMemoryStore {
    entries: Mutex<HashMap<String, String>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, String>>> {
        self.entries
            .lock()
            .map_err(|_| KeyAiError::Secret("in-memory store lock poisoned".to_string()))
    }
}

impl SecretStore for InMemoryStore {
    fn get(&self, account: &str) -> Result<Option<String>> {
        Ok(self.lock()?.get(account).cloned())
    }

    fn set(&self, account: &str, secret: &str) -> Result<()> {
        self.lock()?.insert(account.to_string(), secret.to_string());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<()> {
        self.lock()?.remove(account);
        Ok(())
    }
}

/// Keyring account name for a provider id.
pub fn provider_account(profile_id: &str) -> String {
    format!("provider:{profile_id}")
}

/// Resolve the API key for a provider, in precedence order:
///
/// 1. the env var named by `profile.api_key_env`, if set;
/// 2. `KEYAI_<UPPERCASE_ID>_API_KEY`;
/// 3. `KEYAI_API_KEY` — only when `is_active` (the active provider);
/// 4. the keyring account `provider:<id>`;
/// 5. `profile.api_key` (explicit insecure fallback).
///
/// Env vars that are present but empty (or whitespace-only) are treated as
/// unset. Returns `Ok(None)` when no source has a key; the caller decides
/// whether that is fatal. Secret values are never logged here.
pub fn resolve_api_key(
    profile_id: &str,
    profile: &ProviderProfile,
    store: &dyn SecretStore,
    is_active: bool,
) -> Result<Option<String>> {
    if let Some(var) = &profile.api_key_env {
        if let Some(value) = env_secret(var) {
            return Ok(Some(value));
        }
    }
    let id_var = format!("KEYAI_{}_API_KEY", profile_id.to_uppercase());
    if let Some(value) = env_secret(&id_var) {
        return Ok(Some(value));
    }
    if is_active {
        if let Some(value) = env_secret("KEYAI_API_KEY") {
            return Ok(Some(value));
        }
    }
    if let Some(value) = store.get(&provider_account(profile_id))? {
        if !value.trim().is_empty() {
            return Ok(Some(value));
        }
    }
    Ok(profile
        .api_key
        .as_ref()
        .filter(|k| !k.trim().is_empty())
        .cloned())
}

/// Read an env var as a secret, treating absent/empty/whitespace as unset.
/// Shared with tool key resolution (e.g. the `web_fetch` reader key).
pub(crate) fn env_secret(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{env_lock, EnvGuard};

    const ENV_KEYS: &[&str] = &[
        "KEYAI_TEST_CUSTOM_KEY",
        "KEYAI_OPENROUTER_API_KEY",
        "KEYAI_LOCAL_API_KEY",
        "KEYAI_API_KEY",
    ];

    fn profile() -> ProviderProfile {
        ProviderProfile {
            api_key_env: Some("KEYAI_TEST_CUSTOM_KEY".to_string()),
            ..ProviderProfile::openrouter()
        }
    }

    #[test]
    fn precedence_custom_env_wins() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        let store = InMemoryStore::new();
        store.set("provider:openrouter", "from-keyring").unwrap();
        std::env::set_var("KEYAI_TEST_CUSTOM_KEY", "from-custom-env");
        std::env::set_var("KEYAI_OPENROUTER_API_KEY", "from-id-env");
        std::env::set_var("KEYAI_API_KEY", "from-generic-env");
        let mut p = profile();
        p.api_key = Some("from-config".to_string());

        let key = resolve_api_key("openrouter", &p, &store, true).unwrap();
        assert_eq!(key.as_deref(), Some("from-custom-env"));
    }

    #[test]
    fn precedence_id_env_beats_generic_keyring_and_config() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        let store = InMemoryStore::new();
        store.set("provider:openrouter", "from-keyring").unwrap();
        std::env::set_var("KEYAI_OPENROUTER_API_KEY", "from-id-env");
        std::env::set_var("KEYAI_API_KEY", "from-generic-env");
        let mut p = profile();
        p.api_key = Some("from-config".to_string());

        let key = resolve_api_key("openrouter", &p, &store, true).unwrap();
        assert_eq!(key.as_deref(), Some("from-id-env"));
    }

    #[test]
    fn generic_env_only_for_active_provider() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        let store = InMemoryStore::new();
        store.set("provider:local", "from-keyring").unwrap();
        std::env::set_var("KEYAI_API_KEY", "from-generic-env");
        let p = ProviderProfile::default();

        // Active provider: generic env applies.
        let key = resolve_api_key("local", &p, &store, true).unwrap();
        assert_eq!(key.as_deref(), Some("from-generic-env"));
        // Inactive provider: falls through to the keyring.
        let key = resolve_api_key("local", &p, &store, false).unwrap();
        assert_eq!(key.as_deref(), Some("from-keyring"));
    }

    #[test]
    fn keyring_beats_config_fallback() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        let store = InMemoryStore::new();
        store.set("provider:openrouter", "from-keyring").unwrap();
        let mut p = profile();
        p.api_key = Some("from-config".to_string());

        let key = resolve_api_key("openrouter", &p, &store, false).unwrap();
        assert_eq!(key.as_deref(), Some("from-keyring"));
    }

    #[test]
    fn config_fallback_last_and_none_when_absent() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        let store = InMemoryStore::new();
        let mut p = profile();
        p.api_key = Some("from-config".to_string());
        let key = resolve_api_key("openrouter", &p, &store, false).unwrap();
        assert_eq!(key.as_deref(), Some("from-config"));

        p.api_key = None;
        let key = resolve_api_key("openrouter", &p, &store, true).unwrap();
        assert_eq!(key, None);
    }

    #[test]
    fn empty_env_values_are_treated_as_unset() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        let store = InMemoryStore::new();
        std::env::set_var("KEYAI_TEST_CUSTOM_KEY", "   ");
        std::env::set_var("KEYAI_OPENROUTER_API_KEY", "");
        store.set("provider:openrouter", "from-keyring").unwrap();

        let key = resolve_api_key("openrouter", &profile(), &store, true).unwrap();
        assert_eq!(key.as_deref(), Some("from-keyring"));
    }

    #[test]
    fn in_memory_store_set_get_delete() {
        let store = InMemoryStore::new();
        assert_eq!(store.get("provider:x").unwrap(), None);
        store.set("provider:x", "s3cret").unwrap();
        assert_eq!(store.get("provider:x").unwrap().as_deref(), Some("s3cret"));
        store.delete("provider:x").unwrap();
        assert_eq!(store.get("provider:x").unwrap(), None);
        // Deleting an absent account is fine.
        store.delete("provider:x").unwrap();
    }
}
