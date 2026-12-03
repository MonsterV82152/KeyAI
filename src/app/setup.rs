//! Pure BYOP setup logic (M5): key-source detection, masking, model
//! filtering, the onboarding readiness predicate, and config edit helpers.
//!
//! Nothing here depends on egui or performs blocking I/O beyond cheap env
//! reads and the injected [`SecretStore`], so every rule is unit-testable.
//! Secret values are never returned in display strings or logged — only
//! masked previews and env var *names*.

use std::collections::BTreeMap;

use crate::config::{Config, ProviderProfile};
use crate::error::{KeyAiError, Result};
use crate::secret::{provider_account, SecretStore};

/// Where the API key for a provider comes from, in resolution precedence
/// order (mirrors [`crate::secret::resolve_api_key`]). Used for UI badges
/// and the env-override hint; never carries the secret itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// An environment variable holds the key (name only, never the value).
    EnvVar(String),
    /// The OS keyring holds the key (`provider:<id>`).
    Keyring,
    /// The plaintext config fallback holds the key (explicit opt-in).
    ConfigFile,
    /// No source has a key.
    Missing,
}

impl KeySource {
    /// Whether a usable key exists in any source.
    pub fn present(&self) -> bool {
        !matches!(self, Self::Missing)
    }

    /// Short display label for badges.
    pub fn label(&self) -> String {
        match self {
            Self::EnvVar(var) => format!("env {var}"),
            Self::Keyring => "keyring".to_string(),
            Self::ConfigFile => "config file (less secure)".to_string(),
            Self::Missing => "no key".to_string(),
        }
    }
}

/// Detect the key source for a provider without exposing the secret.
/// Precedence matches `resolve_api_key`: custom env, id env, generic env
/// (active only), keyring, config fallback.
pub fn key_source(
    profile_id: &str,
    profile: &ProviderProfile,
    store: &dyn SecretStore,
    is_active: bool,
) -> Result<KeySource> {
    if let Some(var) = &profile.api_key_env {
        if env_nonempty(var) {
            return Ok(KeySource::EnvVar(var.clone()));
        }
    }
    let id_var = format!("KEYAI_{}_API_KEY", profile_id.to_uppercase());
    if env_nonempty(&id_var) {
        return Ok(KeySource::EnvVar(id_var));
    }
    if is_active && env_nonempty("KEYAI_API_KEY") {
        return Ok(KeySource::EnvVar("KEYAI_API_KEY".to_string()));
    }
    if store
        .get(&provider_account(profile_id))?
        .is_some_and(|k| !k.trim().is_empty())
    {
        return Ok(KeySource::Keyring);
    }
    if profile
        .api_key
        .as_ref()
        .is_some_and(|k| !k.trim().is_empty())
    {
        return Ok(KeySource::ConfigFile);
    }
    Ok(KeySource::Missing)
}

/// Name of the env var that currently supplies a key, if any (cheap,
/// non-blocking — safe on the UI thread). `is_active` mirrors the generic
/// `KEYAI_API_KEY` rule in `resolve_api_key`.
pub fn env_key_var(profile_id: &str, api_key_env: Option<&str>, is_active: bool) -> Option<String> {
    if let Some(var) = api_key_env {
        if env_nonempty(var) {
            return Some(var.to_string());
        }
    }
    let id_var = format!("KEYAI_{}_API_KEY", profile_id.to_uppercase());
    if env_nonempty(&id_var) {
        return Some(id_var);
    }
    if is_active && env_nonempty("KEYAI_API_KEY") {
        return Some("KEYAI_API_KEY".to_string());
    }
    None
}

fn env_nonempty(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.trim().is_empty())
}

/// Masked preview of a secret for "key saved" display: keep the first and
/// last three characters of long keys, bullet out short ones entirely.
/// Never returns the middle of the secret.
pub fn mask_secret(secret: &str) -> String {
    let s = secret.trim();
    let n = s.chars().count();
    if n == 0 {
        return String::new();
    }
    if n <= 8 {
        return "•".repeat(n);
    }
    let head: String = s.chars().take(3).collect();
    let tail: String = s.chars().skip(n - 3).collect();
    format!("{head}…{tail}")
}

/// Case-insensitive substring filter for the model picker. An empty query
/// returns every model in provider order.
pub fn filter_models(models: &[String], query: &str) -> Vec<String> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return models.to_vec();
    }
    models
        .iter()
        .filter(|m| m.to_ascii_lowercase().contains(&q))
        .cloned()
        .collect()
}

/// Whether the onboarding provider step (and the final Save) may proceed:
/// a base URL and model are present, and — when the preset needs a key —
/// a key is typed, supplied by the environment, or already stored
/// (keyring / insecure config fallback). Choosing the insecure fallback
/// alone does not conjure a key; it only changes where a typed key goes.
pub fn provider_step_complete(
    needs_key: bool,
    base_url: &str,
    model: &str,
    typed_key: &str,
    env_present: bool,
    stored_key: bool,
) -> bool {
    if base_url.trim().is_empty() || model.trim().is_empty() {
        return false;
    }
    if !needs_key {
        return true;
    }
    !typed_key.trim().is_empty() || env_present || stored_key
}

/// Apply the user's key-storage choice to a profile before saving:
/// - a typed key goes to the config file only with the explicit insecure
///   opt-in (otherwise the keyring is its destination, handled separately);
/// - unchecking the opt-in clears any previously stored plaintext key;
/// - an empty input with the opt-in checked keeps an existing stored key.
pub fn apply_key_choice(profile: &mut ProviderProfile, typed_key: &str, insecure_fallback: bool) {
    let typed = typed_key.trim();
    if !typed.is_empty() {
        profile.api_key = if insecure_fallback {
            Some(typed.to_string())
        } else {
            None
        };
    } else if !insecure_fallback {
        profile.api_key = None;
    }
}

/// Trim user-entered fields and normalize empty optionals to `None` so a
/// saved config never carries blank strings.
pub fn sanitize_profile(profile: &mut ProviderProfile) {
    profile.preset = profile.preset.trim().to_string();
    profile.base_url = profile.base_url.trim().to_string();
    profile.model = profile.model.trim().to_string();
    profile.api_key_env = profile
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    profile.api_key = profile
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
}

/// Normalize a provider id: lowercase, `[a-z0-9_-]` only, never empty.
pub fn sanitize_id(id: &str) -> String {
    let cleaned: String = id
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() {
        "provider".to_string()
    } else {
        cleaned
    }
}

/// A free provider id derived from `base`: the sanitized base itself, or
/// `base-2`, `base-3`, ... when taken.
pub fn unique_provider_id(providers: &BTreeMap<String, ProviderProfile>, base: &str) -> String {
    let base = sanitize_id(base);
    if !providers.contains_key(&base) {
        return base;
    }
    for n in 2u32.. {
        let candidate = format!("{base}-{n}");
        if !providers.contains_key(&candidate) {
            return candidate;
        }
    }
    unreachable!("the u32 space is finite but the loop always finds a free id first")
}

/// Delete a provider from a draft config. The last provider can never be
/// deleted (the config must always name an active provider); deleting the
/// active one reassigns `active_provider` to the first remaining id.
pub fn delete_provider(config: &mut Config, id: &str) -> Result<()> {
    if !config.providers.contains_key(id) {
        return Err(KeyAiError::Config(format!(
            "provider '{id}' does not exist"
        )));
    }
    if config.providers.len() <= 1 {
        return Err(KeyAiError::Config(
            "cannot delete the last provider; add another one first".to_string(),
        ));
    }
    config.providers.remove(id);
    if config.active_provider == id {
        config.active_provider = config
            .providers
            .keys()
            .next()
            .expect("at least one provider remains")
            .clone();
    }
    Ok(())
}

/// What a pending save pipeline is for. The key stage (if any) completes
/// before the config is written and the worker reconfigured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveFlow {
    /// Onboarding "Save & finish": provider key, config, fresh session.
    OnboardingFinish,
    /// Settings Providers tab Save: provider key, config, keep session.
    SettingsProviders,
    /// Settings Tools tab Save: config only (tool keys save separately).
    SettingsTools,
    /// Settings General tab Save: config only.
    SettingsGeneral,
    /// A standalone web-search key save (no config write, no reconfigure).
    ToolKeyOnly,
}

/// An in-flight save pipeline tracked by the app: which flow, and which
/// keyring account's `KeySaved` event it is waiting for (if any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSave {
    pub flow: SaveFlow,
    /// Keyring account being written; empty once the key stage is done.
    pub account: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::InMemoryStore;
    use crate::testutil::{env_lock, EnvGuard};

    const ENV_KEYS: &[&str] = &[
        "KEYAI_SETUP_TEST_KEY",
        "KEYAI_OPENROUTER_API_KEY",
        "KEYAI_LOCAL_API_KEY",
        "KEYAI_API_KEY",
    ];

    fn profile() -> ProviderProfile {
        ProviderProfile {
            api_key_env: Some("KEYAI_SETUP_TEST_KEY".to_string()),
            ..ProviderProfile::openrouter()
        }
    }

    // ---- key source detection ----

    #[test]
    fn key_source_precedence_matches_resolution() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        let store = InMemoryStore::new();
        let mut p = profile();

        // Nothing anywhere.
        assert_eq!(
            key_source("openrouter", &p, &store, true).unwrap(),
            KeySource::Missing
        );

        // Config fallback.
        p.api_key = Some("cfg".into());
        assert_eq!(
            key_source("openrouter", &p, &store, true).unwrap(),
            KeySource::ConfigFile
        );

        // Keyring beats config.
        store.set("provider:openrouter", "ring").unwrap();
        assert_eq!(
            key_source("openrouter", &p, &store, true).unwrap(),
            KeySource::Keyring
        );

        // Generic env beats keyring, but only for the active provider.
        std::env::set_var("KEYAI_API_KEY", "generic");
        assert_eq!(
            key_source("openrouter", &p, &store, true).unwrap(),
            KeySource::EnvVar("KEYAI_API_KEY".into())
        );
        assert_eq!(
            key_source("openrouter", &p, &store, false).unwrap(),
            KeySource::Keyring
        );

        // Id env beats generic.
        std::env::set_var("KEYAI_OPENROUTER_API_KEY", "id");
        assert_eq!(
            key_source("openrouter", &p, &store, true).unwrap(),
            KeySource::EnvVar("KEYAI_OPENROUTER_API_KEY".into())
        );

        // Custom env beats everything.
        std::env::set_var("KEYAI_SETUP_TEST_KEY", "custom");
        assert_eq!(
            key_source("openrouter", &p, &store, true).unwrap(),
            KeySource::EnvVar("KEYAI_SETUP_TEST_KEY".into())
        );
    }

    #[test]
    fn key_source_never_contains_the_secret() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        let store = InMemoryStore::new();
        store
            .set("provider:openrouter", "super-secret-value")
            .unwrap();
        let source = key_source("openrouter", &profile(), &store, false).unwrap();
        assert!(!format!("{source:?}").contains("super-secret-value"));
        assert!(!source.label().contains("super-secret-value"));
        assert!(source.present());
        assert!(!KeySource::Missing.present());
    }

    #[test]
    fn env_key_var_hint_follows_precedence() {
        let _lock = env_lock();
        let _guard = EnvGuard::new(ENV_KEYS);
        assert_eq!(
            env_key_var("openrouter", Some("KEYAI_SETUP_TEST_KEY"), true),
            None
        );
        std::env::set_var("KEYAI_API_KEY", "g");
        assert_eq!(
            env_key_var("openrouter", None, true).as_deref(),
            Some("KEYAI_API_KEY")
        );
        assert_eq!(env_key_var("openrouter", None, false), None);
        std::env::set_var("KEYAI_LOCAL_API_KEY", "l");
        assert_eq!(
            env_key_var("local", None, false).as_deref(),
            Some("KEYAI_LOCAL_API_KEY")
        );
        std::env::set_var("KEYAI_SETUP_TEST_KEY", "c");
        assert_eq!(
            env_key_var("local", Some("KEYAI_SETUP_TEST_KEY"), false).as_deref(),
            Some("KEYAI_SETUP_TEST_KEY")
        );
        // Whitespace-only values are unset (and no id env remains).
        std::env::set_var("KEYAI_SETUP_TEST_KEY", "   ");
        std::env::remove_var("KEYAI_LOCAL_API_KEY");
        assert_eq!(
            env_key_var("local", Some("KEYAI_SETUP_TEST_KEY"), false),
            None
        );
    }

    // ---- masking ----

    #[test]
    fn mask_hides_the_middle_of_long_keys() {
        let masked = mask_secret("sk-or-v1-abcdefghijklmnop");
        assert_eq!(masked, "sk-…nop");
        assert!(!masked.contains("abcdef"));
    }

    #[test]
    fn mask_short_and_empty_keys() {
        assert_eq!(mask_secret("abc"), "•••");
        assert_eq!(mask_secret("12345678"), "••••••••");
        assert_eq!(mask_secret(""), "");
        assert_eq!(mask_secret("   "), "");
        // Multibyte-safe.
        assert_eq!(mask_secret("kéy-1234567890"), "kéy…890");
    }

    // ---- model filter ----

    #[test]
    fn model_filter_is_case_insensitive_and_order_preserving() {
        let models: Vec<String> = ["gpt-4o", "claude-haiku", "GPT-4o-mini", "llama3"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(filter_models(&models, ""), models);
        assert_eq!(filter_models(&models, "  "), models);
        assert_eq!(filter_models(&models, "gpt"), vec!["gpt-4o", "GPT-4o-mini"]);
        assert_eq!(filter_models(&models, "CLAUDE"), vec!["claude-haiku"]);
        assert!(filter_models(&models, "nope").is_empty());
        assert!(filter_models(&[], "x").is_empty());
    }

    // ---- readiness predicate ----

    #[test]
    fn readiness_requires_url_and_model() {
        assert!(!provider_step_complete(false, "", "m", "", false, false));
        assert!(!provider_step_complete(
            false,
            "https://x",
            " ",
            "",
            false,
            false
        ));
        assert!(provider_step_complete(
            false,
            "https://x",
            "m",
            "",
            false,
            false
        ));
    }

    #[test]
    fn readiness_keyed_provider_needs_a_key_from_somewhere() {
        let url = "https://openrouter.ai/api/v1";
        let model = "anthropic/claude-haiku-5.5";
        // No key anywhere: blocked (even with the insecure box checked —
        // the box only chooses a destination, it cannot conjure a key).
        assert!(!provider_step_complete(true, url, model, "", false, false));
        // Typed key.
        assert!(provider_step_complete(
            true, url, model, "sk-x", false, false
        ));
        // Env key.
        assert!(provider_step_complete(true, url, model, "", true, false));
        // Already stored (keyring or config fallback).
        assert!(provider_step_complete(true, url, model, "", false, true));
        // Whitespace does not count.
        assert!(!provider_step_complete(
            true, url, model, "   ", false, false
        ));
        // Local presets never need a key.
        assert!(provider_step_complete(
            false,
            "http://localhost:11434/v1",
            "llama3",
            "",
            false,
            false
        ));
    }

    // ---- key storage choice ----

    #[test]
    fn key_choice_writes_config_only_with_opt_in() {
        let mut p = profile();
        apply_key_choice(&mut p, "sk-new", false);
        assert_eq!(p.api_key, None); // keyring is the destination
        apply_key_choice(&mut p, "sk-new", true);
        assert_eq!(p.api_key.as_deref(), Some("sk-new"));
        // Empty input + opt-in keeps an existing stored key.
        apply_key_choice(&mut p, "", true);
        assert_eq!(p.api_key.as_deref(), Some("sk-new"));
        // Unchecking the opt-in clears it.
        apply_key_choice(&mut p, "", false);
        assert_eq!(p.api_key, None);
    }

    // ---- config edit helpers ----

    #[test]
    fn sanitize_trims_and_normalizes() {
        let mut p = ProviderProfile {
            preset: " openrouter ".into(),
            base_url: " https://x/v1 ".into(),
            model: " m ".into(),
            api_key_env: Some("  ".into()),
            api_key: Some(" ".into()),
            ..ProviderProfile::default()
        };
        sanitize_profile(&mut p);
        assert_eq!(p.preset, "openrouter");
        assert_eq!(p.base_url, "https://x/v1");
        assert_eq!(p.model, "m");
        assert_eq!(p.api_key_env, None);
        assert_eq!(p.api_key, None);
    }

    #[test]
    fn ids_are_sanitized_and_uniquified() {
        assert_eq!(sanitize_id(" My Provider! "), "my-provider");
        assert_eq!(sanitize_id("!!!"), "provider");
        assert_eq!(sanitize_id(""), "provider");
        let mut providers = BTreeMap::new();
        providers.insert("openrouter".to_string(), ProviderProfile::openrouter());
        assert_eq!(unique_provider_id(&providers, "openai"), "openai");
        assert_eq!(unique_provider_id(&providers, "openrouter"), "openrouter-2");
        providers.insert("openrouter-2".to_string(), ProviderProfile::openrouter());
        assert_eq!(unique_provider_id(&providers, "openrouter"), "openrouter-3");
    }

    #[test]
    fn delete_guards_last_provider_and_reassigns_active() {
        let mut config = Config::default();
        // Last provider cannot be deleted.
        assert!(delete_provider(&mut config, "openrouter").is_err());
        assert!(config.providers.contains_key("openrouter"));

        config
            .providers
            .insert("groq".to_string(), crate::app::presets::profile_for("groq"));
        config.active_provider = "groq".into();
        delete_provider(&mut config, "groq").unwrap();
        assert_eq!(config.active_provider, "openrouter");
        assert!(!config.providers.contains_key("groq"));
        config.validate().unwrap();

        // Deleting a non-active provider keeps the active one.
        config
            .providers
            .insert("groq".to_string(), crate::app::presets::profile_for("groq"));
        delete_provider(&mut config, "groq").unwrap();
        assert_eq!(config.active_provider, "openrouter");

        // Unknown id is an error.
        assert!(delete_provider(&mut config, "nope").is_err());
    }
}
