//! Built-in tools (M3): registry, execution context, and shared helpers.
//!
//! Tools are enabled per-config; [`Registry::from_config`] only instantiates
//! the enabled ones. Every tool returns a [`ToolOutput`] with separate model
//! content (full data, usually JSON) and a short UI display summary.

pub mod file_search;
pub mod guard;
pub mod read_file;
pub mod web_fetch;
pub mod web_search;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::{expand_tilde, Config};
use crate::error::{KeyAiError, Result};
use crate::secret::SecretStore;

/// Result of one tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    /// Full payload handed back to the model (often JSON text).
    pub content: String,
    /// Short human-readable summary for the UI / status line.
    pub display: String,
}

/// Everything a tool needs to run: policy (config), an HTTP client with a
/// sane total timeout, a cancellation flag, and secret lookup for keyed
/// search adapters.
pub struct ToolContext {
    pub config: Config,
    pub http: reqwest::blocking::Client,
    pub cancel: Arc<AtomicBool>,
    pub secrets: Arc<dyn SecretStore + Send + Sync>,
}

impl ToolContext {
    /// Build a context with the shared tool HTTP client (10s total timeout,
    /// 5s connect timeout — tools must never hang the agent).
    pub fn new(config: Config, secrets: Arc<dyn SecretStore + Send + Sync>) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("KeyAI/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| KeyAiError::Tool(format!("could not build tool HTTP client: {e}")))?;
        Ok(Self {
            config,
            http,
            cancel: Arc::new(AtomicBool::new(false)),
            secrets,
        })
    }
}

/// A callable tool exposed to the model.
///
/// `Send + Sync` so registries can be shared across threads (GUI milestone).
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// OpenAI function-parameters JSON schema for this tool's arguments.
    fn schema(&self) -> Value;
    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput>;
}

/// The set of enabled tools, in stable order.
pub struct Registry {
    tools: Vec<Box<dyn Tool>>,
}

impl Registry {
    /// Instantiate only the tools enabled in `config`.
    pub fn from_config(config: &Config) -> Registry {
        let mut tools: Vec<Box<dyn Tool>> = Vec::new();
        if config.tools.web_search.enabled {
            tools.push(Box::new(web_search::WebSearchTool));
        }
        if config.tools.web_fetch.enabled {
            tools.push(Box::new(web_fetch::WebFetchTool));
        }
        if config.tools.file_search.enabled {
            tools.push(Box::new(file_search::FileSearchTool));
        }
        if config.tools.read_file.enabled {
            tools.push(Box::new(read_file::ReadFileTool));
        }
        Registry { tools }
    }

    /// Tool envelopes for the provider request:
    /// `{type:"function", function:{name, description, parameters}}`.
    pub fn schemas(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name(),
                        "description": t.description(),
                        "parameters": t.schema(),
                    }
                })
            })
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|t| t.as_ref())
    }

    /// Run a tool by name. Unknown names are a [`KeyAiError::Tool`], which the
    /// agent converts into an error tool-result for the model.
    pub fn run(&self, name: &str, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let tool = self
            .get(name)
            .ok_or_else(|| KeyAiError::Tool(format!("unknown tool '{name}'")))?;
        tool.run(args, ctx)
    }
}

/// Expand tildes and canonicalize configured roots, silently skipping roots
/// that do not exist (a missing `~/projects` must not break the other roots).
pub(crate) fn canonical_roots(configured: &[String]) -> Vec<PathBuf> {
    configured
        .iter()
        .filter_map(|r| expand_tilde(r).canonicalize().ok())
        .filter(|p| p.is_dir())
        .collect()
}

/// Fetch a required non-empty string argument.
pub(crate) fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            KeyAiError::Tool(format!(
                "missing required argument '{key}' (non-empty string)"
            ))
        })
}

/// Char-safe truncation with an ellipsis (never splits a UTF-8 sequence).
pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Pretty-print a tool-call argument string for UI display. Invalid or empty
/// JSON is returned verbatim so the user still sees what the model sent.
pub(crate) fn pretty_args(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_else(|_| raw.to_string()),
        Err(_) => raw.to_string(),
    }
}

/// Collapse all whitespace runs into single spaces and trim.
pub(crate) fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::InMemoryStore;

    fn ctx(config: Config) -> ToolContext {
        ToolContext::new(config, Arc::new(InMemoryStore::new())).unwrap()
    }

    #[test]
    fn registry_respects_enabled_flags() {
        let mut config = Config::default();
        let all = Registry::from_config(&config);
        assert!(all.get("web_search").is_some());
        assert!(all.get("web_fetch").is_some());
        assert!(all.get("file_search").is_some());
        assert!(all.get("read_file").is_some());

        config.tools.web_search.enabled = false;
        config.tools.web_fetch.enabled = false;
        config.tools.read_file.enabled = false;
        let some = Registry::from_config(&config);
        assert!(some.get("web_search").is_none());
        assert!(some.get("web_fetch").is_none());
        assert!(some.get("read_file").is_none());
        assert!(some.get("file_search").is_some());

        config.tools.file_search.enabled = false;
        let none = Registry::from_config(&config);
        assert!(none.schemas().is_empty());
        assert!(none.get("file_search").is_none());
    }

    #[test]
    fn schemas_use_function_envelope() {
        let registry = Registry::from_config(&Config::default());
        let schemas = registry.schemas();
        assert_eq!(schemas.len(), 4);
        for s in &schemas {
            assert_eq!(s["type"], "function");
            assert!(s["function"]["name"].is_string());
            assert!(s["function"]["description"].is_string());
            assert_eq!(s["function"]["parameters"]["type"], "object");
        }
        let names: Vec<&str> = schemas
            .iter()
            .map(|s| s["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["web_search", "web_fetch", "file_search", "read_file"]
        );
    }

    #[test]
    fn run_unknown_tool_is_tool_error() {
        let registry = Registry::from_config(&Config::default());
        let err = registry
            .run("nope", json!({}), &ctx(Config::default()))
            .unwrap_err();
        assert!(matches!(err, KeyAiError::Tool(_)));
        assert!(err.to_string().contains("unknown tool 'nope'"));
    }

    #[test]
    fn required_str_validation() {
        assert!(required_str(&json!({}), "query").is_err());
        assert!(required_str(&json!({"query": "  "}), "query").is_err());
        assert!(required_str(&json!({"query": 5}), "query").is_err());
        assert_eq!(
            required_str(&json!({"query": " hi "}), "query").unwrap(),
            "hi"
        );
    }

    #[test]
    fn truncation_and_whitespace_helpers() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("abcdef", 3), "abc…");
        assert_eq!(truncate_chars(&"é".repeat(10), 3), "ééé…");
        assert_eq!(collapse_whitespace("  a \n b\t c  "), "a b c");
        assert_eq!(collapse_whitespace(""), "");
    }

    #[test]
    fn pretty_args_formats_json_and_passes_through_invalid() {
        let pretty = pretty_args(r#"{"query":"rust lang","n":5}"#);
        assert!(pretty.contains("\"query\": \"rust lang\""));
        assert!(pretty.contains('\n'), "pretty-printed means multiline");
        // Round-trips to the same value.
        assert_eq!(
            serde_json::from_str::<Value>(&pretty).unwrap(),
            json!({"query": "rust lang", "n": 5})
        );
        assert_eq!(pretty_args("not-json"), "not-json");
        assert_eq!(pretty_args(""), "");
    }
}
