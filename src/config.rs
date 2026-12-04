//! TOML configuration: schema, defaults, atomic persistence, and validation.
//!
//! Loading a missing file yields [`Config::default`] so first-run works with
//! zero setup. `validate()` is intentionally separate from `load()` so callers
//! can inspect or migrate a config before enforcing policy.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{KeyAiError, Result};

/// Root configuration object, serialized as `config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Schema version of the config file itself (currently 1).
    pub version: u32,
    pub app: AppConfig,
    /// Id of the provider used for new sessions; must exist in `providers`.
    pub active_provider: String,
    pub providers: BTreeMap<String, ProviderProfile>,
    pub tools: ToolsConfig,
}

impl Default for Config {
    fn default() -> Self {
        let mut providers = BTreeMap::new();
        providers.insert("openrouter".to_string(), ProviderProfile::openrouter());
        Self {
            version: 1,
            app: AppConfig::default(),
            active_provider: "openrouter".to_string(),
            providers,
            tools: ToolsConfig::default(),
        }
    }
}

/// Default [`AppConfig::tool_round_reminder`]: the soft wrap-up reminder
/// starts once this many tool rounds have completed in a turn.
pub const DEFAULT_TOOL_ROUND_REMINDER: u32 = 6;

/// Application-level (non-provider) settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Minutes to keep the popup warm after hiding it.
    pub warm_minutes: u32,
    /// Days to retain sessions; 0 means in-memory only (no persistence).
    pub session_retention_days: u32,
    pub theme: String,
    pub native_decorations: bool,
    /// Keep the popup above other windows. Honored on the X11/XWayland
    /// backend (`_NET_WM_STATE_ABOVE`); reasserted on every show because
    /// X11 can drop the state across hide/show. Default `true`.
    pub always_on_top: bool,
    /// Window backend; XWayland/X11 is the only supported backend for now.
    pub backend: String,
    pub window_width: f32,
    pub window_height: f32,
    /// Automatically compact the conversation when prompt usage reaches
    /// `compact_threshold` of the provider's `context_limit`. Manual
    /// `/compact` works regardless of this flag.
    pub autocompact: bool,
    /// Fraction of `context_limit` (0.0–1.0] that triggers autocompact.
    pub compact_threshold: f32,
    /// Runaway safety ceiling on tool-call rounds per turn. `0` (default)
    /// means unlimited: the agent keeps calling tools until the model writes
    /// a final answer. When a nonzero cap is reached, the agent forces ONE
    /// final provider call with tools disabled and guarantees a non-empty
    /// answer (falling back to a canned message if needed).
    pub max_tool_rounds: u32,
    /// Completed tool rounds after which a soft wrap-up reminder is injected
    /// into provider requests, nudging the model to conclude (re-injected
    /// every 4 rounds thereafter). Request-only guidance — never persisted
    /// to storage or shown in the UI. `0` disables reminders.
    pub tool_round_reminder: u32,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            warm_minutes: 10,
            session_retention_days: 30,
            theme: "dark".to_string(),
            native_decorations: false,
            always_on_top: true,
            backend: "x11".to_string(),
            window_width: 760.0,
            window_height: 520.0,
            autocompact: true,
            compact_threshold: 0.8,
            max_tool_rounds: 0,
            tool_round_reminder: DEFAULT_TOOL_ROUND_REMINDER,
        }
    }
}

/// Connection settings for one AI provider.
///
/// `Debug` is implemented manually so `api_key` (the insecure plaintext
/// fallback) is never printed. Prefer the keyring or an env var; see
/// [`crate::secret::resolve_api_key`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderProfile {
    /// API dialect/preset id, e.g. "openrouter" or "custom".
    pub preset: String,
    /// OpenAI-compatible base URL. Must be https, except for loopback or
    /// private-LAN hosts (see [`Config::validate`]).
    pub base_url: String,
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
    /// Total context window of the model, in tokens. KeyAI keeps the full
    /// conversation and compacts it (see `app.autocompact`) instead of
    /// trimming history, so this should match the model's real limit.
    pub context_limit: u32,
    pub supports_tools: bool,
    /// Name of an env var holding the API key (checked first).
    pub api_key_env: Option<String>,
    /// Insecure plaintext fallback, normally `None`. Stored in the config
    /// file only if the user explicitly opts in; file perms are 0600.
    pub api_key: Option<String>,
}

impl std::fmt::Debug for ProviderProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderProfile")
            .field("preset", &self.preset)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("context_limit", &self.context_limit)
            .field("supports_tools", &self.supports_tools)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Default for ProviderProfile {
    fn default() -> Self {
        Self {
            preset: "custom".to_string(),
            base_url: String::new(),
            model: String::new(),
            temperature: 0.2,
            // Reasoning models spend part of the budget on thinking before
            // any content; 1200 truncated them mid-thought (finish=length,
            // empty answer). 8192 leaves room for both. User-editable in
            // Settings; the agent bumps adaptively on length-truncation.
            max_tokens: 8192,
            // Modern frontier models accept ~1M tokens; users should lower
            // this to their model's real limit (Settings → Providers).
            context_limit: 1_000_000,
            supports_tools: true,
            api_key_env: None,
            api_key: None,
        }
    }
}

impl ProviderProfile {
    /// The sensible default profile shipped with KeyAI (BYOP: no bundled key).
    pub fn openrouter() -> Self {
        Self {
            preset: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            model: "anthropic/claude-haiku-5.5".to_string(),
            api_key_env: Some("OPENROUTER_API_KEY".to_string()),
            ..Self::default()
        }
    }
}

/// Enablement and limits for the built-in tools.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    pub web_search: WebSearchConfig,
    pub web_fetch: WebFetchConfig,
    pub file_search: FileSearchConfig,
    pub read_file: ReadFileConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSearchConfig {
    pub enabled: bool,
    pub provider: String,
    pub max_results: u32,
    /// Optional override for self-hosted search endpoints.
    pub base_url: Option<String>,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: "auto".to_string(),
            max_results: 5,
            base_url: None,
        }
    }
}

/// Limits for `web_fetch` (readable page scraping). URLs are always checked
/// against the SSRF guard (public http/https only); see `tools::guard`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebFetchConfig {
    pub enabled: bool,
    /// Download cap per fetch (bytes); larger bodies are cut and flagged.
    pub max_bytes: u64,
    /// Default cap on returned page text (characters); the model may request
    /// a different `max_chars` per call.
    pub max_chars: u32,
    /// Total request timeout, including redirects.
    pub timeout_secs: u64,
    /// How pages are fetched: `"auto"` (static first, JavaScript-rendering
    /// reader fallback when the HTML is an empty app shell), `"static"`
    /// (never use the reader), or `"reader"` (always render via the reader).
    pub renderer: String,
    /// Reader service base URL; the absolute target URL is appended to it
    /// (Jina Reader style: `https://r.jina.ai/<target>`). Config-trusted like
    /// a provider `base_url`, so a self-hosted reader on a local host works.
    pub reader_url: String,
    /// Optional env var holding a reader API key (checked before the generic
    /// `KEYAI_READER_API_KEY`/`JINA_API_KEY` vars and the keyring account
    /// `tool:web_fetch:reader`). The reader works keyless (rate-limited).
    pub reader_api_key_env: Option<String>,
}

impl Default for WebFetchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: 2_000_000,
            max_chars: 12_000,
            timeout_secs: 15,
            renderer: "auto".to_string(),
            reader_url: "https://r.jina.ai/".to_string(),
            reader_api_key_env: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileSearchConfig {
    pub enabled: bool,
    /// Directories to index; `~` is expanded via [`expand_tilde`].
    pub roots: Vec<String>,
    pub max_results: u32,
    pub max_file_bytes: u64,
    pub respect_gitignore: bool,
}

impl Default for FileSearchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            roots: vec![
                "~/Workspace".to_string(),
                "~/projects".to_string(),
                "~/Documents".to_string(),
            ],
            max_results: 12,
            max_file_bytes: 1_048_576,
            respect_gitignore: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReadFileConfig {
    pub enabled: bool,
    pub max_bytes: u64,
}

impl Default for ReadFileConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: 262_144,
        }
    }
}

impl Config {
    /// Load a config from `path`. A missing file yields the default config;
    /// parse errors are reported with the file path for context.
    pub fn load(path: &Path) -> Result<Config> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(KeyAiError::Io(e)),
        };
        toml::from_str(&text)
            .map_err(|e| KeyAiError::Config(format!("failed to parse {}: {e}", path.display())))
    }

    /// Serialize and write the config atomically: write a temp file in the
    /// same directory, restrict it to 0600 on Unix (it may contain the
    /// insecure `api_key` fallback), then rename over the target.
    pub fn save_atomic(path: &Path, config: &Config) -> Result<()> {
        let text = toml::to_string_pretty(config)
            .map_err(|e| KeyAiError::Config(format!("failed to serialize config: {e}")))?;
        let file_name = path.file_name().ok_or_else(|| {
            KeyAiError::Config(format!("invalid config path: {}", path.display()))
        })?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_file_name(format!(
            ".{}.tmp-{}",
            file_name.to_string_lossy(),
            std::process::id()
        ));
        fs::write(&tmp, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            KeyAiError::Io(e)
        })?;
        Ok(())
    }

    /// Enforce config policy:
    /// - schema version must be 1;
    /// - `active_provider` must name a configured provider;
    /// - every `base_url` must be https, or http only for loopback
    ///   (`localhost`, `127.0.0.0/8`, `::1`) or private LAN
    ///   (`10.0.0.0/8`, `192.168.0.0/16`, `172.16.0.0/12`) hosts.
    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(KeyAiError::Config(format!(
                "unsupported config version {} (expected 1)",
                self.version
            )));
        }
        if !self.providers.contains_key(&self.active_provider) {
            return Err(KeyAiError::Config(format!(
                "active_provider '{}' is not present in [providers]",
                self.active_provider
            )));
        }
        if !(self.app.compact_threshold > 0.0 && self.app.compact_threshold <= 1.0) {
            return Err(KeyAiError::Config(
                "app.compact_threshold must be in (0.0, 1.0] (e.g. 0.8 = 80%)".to_string(),
            ));
        }
        for (id, profile) in &self.providers {
            if profile.context_limit == 0 {
                return Err(KeyAiError::Config(format!(
                    "provider '{id}': context_limit must be greater than 0"
                )));
            }
            let (scheme, host) = split_scheme_host(&profile.base_url).ok_or_else(|| {
                KeyAiError::Config(format!(
                    "provider '{id}': base_url must be an absolute http(s) URL, got '{}'",
                    profile.base_url
                ))
            })?;
            match scheme.as_str() {
                "https" => {}
                "http" if is_local_host(&host) => {}
                "http" => {
                    return Err(KeyAiError::Config(format!(
                        "provider '{id}': plain http is only allowed for loopback or private LAN \
                         hosts (got '{host}'); use https"
                    )));
                }
                other => {
                    return Err(KeyAiError::Config(format!(
                        "provider '{id}': unsupported URL scheme '{other}'"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Expand a leading `~` to the user's home directory. Paths without a leading
/// `~` are returned unchanged; if no home directory is known, `~` is kept.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    } else if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

/// Split `scheme://host[:port][/path]` into lowercased (scheme, host).
/// Handles IPv6 literals in brackets and strips any userinfo.
fn split_scheme_host(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split_once(']')?.0
    } else {
        host_port.split(':').next()?
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), host.to_ascii_lowercase()))
}

/// Whether plain http is acceptable for this host: loopback or private LAN.
fn is_local_host(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".localhost") || host == "::1" {
        return true;
    }
    let octets: Vec<&str> = host.split('.').collect();
    if octets.len() != 4 {
        return false;
    }
    let Ok(nums) = octets
        .iter()
        .map(|o| o.parse::<u8>())
        .collect::<std::result::Result<Vec<u8>, _>>()
    else {
        return false;
    };
    match nums.as_slice() {
        [127, ..] => true,                             // loopback range
        [10, ..] => true,                              // 10.0.0.0/8
        [192, 168, ..] => true,                        // 192.168.0.0/16
        [172, b, ..] if (16..=31).contains(b) => true, // 172.16.0.0/12
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{env_lock, EnvGuard};

    #[test]
    fn default_round_trips_through_toml() {
        let config = Config::default();
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, config);
    }

    #[test]
    fn missing_file_yields_default() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("does-not-exist.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
    }

    #[test]
    fn save_and_load_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested").join("config.toml");
        let mut config = Config::default();
        config.app.warm_minutes = 3;
        config.providers.insert(
            "local".to_string(),
            ProviderProfile {
                preset: "custom".to_string(),
                base_url: "http://127.0.0.1:11434/v1".to_string(),
                model: "llama3".to_string(),
                ..ProviderProfile::default()
            },
        );
        Config::save_atomic(&path, &config).unwrap();
        assert_eq!(Config::load(&path).unwrap(), config);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // No temp files left behind.
        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("config.toml")]);
    }

    #[test]
    fn partial_toml_fills_defaults() {
        let parsed: Config = toml::from_str("version = 1\n[app]\nwarm_minutes = 5\n").unwrap();
        assert_eq!(parsed.app.warm_minutes, 5);
        assert_eq!(parsed.app.session_retention_days, 30);
        assert_eq!(parsed.app.backend, "x11");
        assert_eq!(parsed.active_provider, "openrouter");
        assert!(parsed.providers.contains_key("openrouter"));
        assert_eq!(parsed.tools.file_search.max_results, 12);
        assert!(parsed.tools.web_fetch.enabled);
        assert_eq!(parsed.tools.web_fetch.max_bytes, 2_000_000);
        assert_eq!(parsed.tools.web_fetch.max_chars, 12_000);
        assert_eq!(parsed.tools.web_fetch.timeout_secs, 15);
        assert_eq!(parsed.tools.web_fetch.renderer, "auto");
        assert_eq!(parsed.tools.web_fetch.reader_url, "https://r.jina.ai/");
        assert_eq!(parsed.tools.web_fetch.reader_api_key_env, None);
    }

    #[test]
    fn always_on_top_defaults_true_round_trips_and_partial_parse() {
        assert!(AppConfig::default().always_on_top);
        assert!(Config::default().app.always_on_top);
        // An explicit false survives a TOML round trip.
        let mut config = Config::default();
        config.app.always_on_top = false;
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, config);
        assert!(!parsed.app.always_on_top);
        // Old configs without the field still parse and default to true.
        let old: Config = toml::from_str("version = 1\n[app]\nwarm_minutes = 5\n").unwrap();
        assert!(old.app.always_on_top);
        // Explicit true parses too.
        let on: Config = toml::from_str("version = 1\n[app]\nalways_on_top = true\n").unwrap();
        assert!(on.app.always_on_top);
    }

    #[test]
    fn web_fetch_renderer_fields_round_trip_and_partial_defaults() {
        let mut config = Config::default();
        config.tools.web_fetch.renderer = "reader".to_string();
        config.tools.web_fetch.reader_url = "https://reader.example.org/".to_string();
        config.tools.web_fetch.reader_api_key_env = Some("JINA_API_KEY".to_string());
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.tools.web_fetch, config.tools.web_fetch);
        // An old config without the new fields still loads (auto defaults).
        let old: Config =
            toml::from_str("version = 1\n[tools.web_fetch]\nenabled = true\nmax_chars = 9000\n")
                .unwrap();
        assert_eq!(old.tools.web_fetch.max_chars, 9000);
        assert_eq!(old.tools.web_fetch.renderer, "auto");
        assert_eq!(old.tools.web_fetch.reader_url, "https://r.jina.ai/");
    }

    #[test]
    fn validate_accepts_https_and_local_http() {
        for url in [
            "https://openrouter.ai/api/v1",
            "https://api.example.com/v1",
            "http://localhost:11434/v1",
            "http://localhost",
            "http://127.0.0.1:8080",
            "http://127.5.5.5",
            "http://[::1]:8080/v1",
            "http://10.0.0.5",
            "http://192.168.1.20:5000",
            "http://172.16.0.1",
            "http://172.31.255.254",
        ] {
            let mut config = Config::default();
            config.providers.get_mut("openrouter").unwrap().base_url = url.to_string();
            config.validate().unwrap_or_else(|e| panic!("{url}: {e}"));
        }
    }

    #[test]
    fn validate_rejects_public_http_and_bad_urls() {
        for url in [
            "http://example.com",
            "http://8.8.8.8",
            "http://172.15.0.1",
            "http://172.32.0.1",
            "http://192.169.1.1",
            "http://11.0.0.1",
            "ftp://example.com",
            "not-a-url",
            "",
        ] {
            let mut config = Config::default();
            config.providers.get_mut("openrouter").unwrap().base_url = url.to_string();
            assert!(config.validate().is_err(), "should reject: {url}");
        }
    }

    #[test]
    fn context_limit_defaults_to_1m_and_validates_positive() {
        assert_eq!(ProviderProfile::default().context_limit, 1_000_000);
        assert_eq!(ProviderProfile::openrouter().context_limit, 1_000_000);
        let mut config = Config::default();
        config
            .providers
            .get_mut("openrouter")
            .unwrap()
            .context_limit = 0;
        assert!(config.validate().is_err());
        config
            .providers
            .get_mut("openrouter")
            .unwrap()
            .context_limit = 4000;
        config.validate().unwrap();
        // Survives a TOML round trip.
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.providers["openrouter"].context_limit, 4000);
    }

    #[test]
    fn autocompact_defaults_and_threshold_validation() {
        let config = Config::default();
        assert!(config.app.autocompact);
        assert_eq!(config.app.compact_threshold, 0.8);
        config.validate().unwrap();
        for bad in [0.0, -0.1, 1.5, f32::NAN] {
            let mut config = Config::default();
            config.app.compact_threshold = bad;
            assert!(config.validate().is_err(), "threshold {bad}");
        }
        let mut config = Config::default();
        config.app.compact_threshold = 1.0;
        config.validate().unwrap();
        // Partial TOML fills the defaults.
        let parsed: Config = toml::from_str("version = 1\n").unwrap();
        assert!(parsed.app.autocompact);
        assert_eq!(parsed.app.compact_threshold, 0.8);
    }

    #[test]
    fn tool_round_settings_defaults_round_trip_and_validation() {
        let config = Config::default();
        assert_eq!(config.app.max_tool_rounds, 0); // unlimited by default
        assert_eq!(config.app.tool_round_reminder, DEFAULT_TOOL_ROUND_REMINDER);
        assert_eq!(config.app.tool_round_reminder, 6);
        config.validate().unwrap();
        // Nonzero cap / disabled reminder survive a TOML round trip.
        let mut config = Config::default();
        config.app.max_tool_rounds = 12;
        config.app.tool_round_reminder = 0;
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.app.max_tool_rounds, 12);
        assert_eq!(parsed.app.tool_round_reminder, 0);
        parsed.validate().unwrap();
        // Old configs without the fields load with the defaults.
        let old: Config = toml::from_str("version = 1\n[app]\nwarm_minutes = 5\n").unwrap();
        assert_eq!(old.app.max_tool_rounds, 0);
        assert_eq!(old.app.tool_round_reminder, 6);
        // u32 fields are >= 0 by type; negative values fail to parse.
        assert!(toml::from_str::<Config>("version = 1\n[app]\nmax_tool_rounds = -1\n").is_err());
        assert!(
            toml::from_str::<Config>("version = 1\n[app]\ntool_round_reminder = -1\n").is_err()
        );
    }

    #[test]
    fn validate_rejects_unknown_active_provider_and_version() {
        let config = Config {
            active_provider: "nope".to_string(),
            ..Config::default()
        };
        assert!(config.validate().is_err());

        let config = Config {
            version: 2,
            ..Config::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn debug_redacts_api_key() {
        let profile = ProviderProfile {
            api_key: Some("super-secret-value".to_string()),
            ..ProviderProfile::openrouter()
        };
        let debug = format!("{profile:?}");
        assert!(!debug.contains("super-secret-value"));
        assert!(debug.contains("<redacted>"));
        // The derived Debug on Config must redact transitively too.
        let mut config = Config::default();
        config.providers.insert("p".to_string(), profile);
        assert!(!format!("{config:?}").contains("super-secret-value"));
    }

    #[test]
    fn tilde_expansion_uses_home() {
        let _lock = env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::new(&["HOME"]);
        std::env::set_var("HOME", tmp.path());
        assert_eq!(expand_tilde("~/Workspace"), tmp.path().join("Workspace"));
        assert_eq!(expand_tilde("~"), tmp.path());
        assert_eq!(
            expand_tilde("/absolute/path"),
            PathBuf::from("/absolute/path")
        );
        assert_eq!(expand_tilde("relative/~"), PathBuf::from("relative/~"));
    }
}
