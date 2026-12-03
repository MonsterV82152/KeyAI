//! Chat-provider abstraction (M2).
//!
//! Everything speaks the OpenAI chat-completions wire format for now; the
//! [`ChatProvider`] trait keeps the agent independent of any concrete backend.
//! Streaming responses are surfaced as [`ProviderEvent`]s so the UI can render
//! tokens as they arrive.

pub mod openai;
pub mod sse;

use serde::{Deserialize, Serialize};

use crate::config::ProviderProfile;
use crate::error::{KeyAiError, Result};

/// One function/tool call requested by the model. `arguments` is raw JSON
/// text exactly as the provider streamed it (possibly fragmented upstream).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON object text, e.g. `{"query":"rust lang"}`.
    pub arguments: String,
}

/// A chat message in the agent's internal representation. Convert to the
/// OpenAI wire shape with [`ChatMessage::to_wire`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::plain("system", content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::plain("user", content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::plain("assistant", content)
    }

    /// An assistant turn that requests tool calls. `content` may be empty
    /// (models often emit no text alongside calls).
    pub fn assistant_with_calls(content: impl Into<String>, calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            tool_calls: Some(calls),
            tool_call_id: None,
        }
    }

    /// The result of one tool call, keyed by the originating call id.
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
        }
    }

    fn plain(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.to_string(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    /// Serialize into the OpenAI chat-completions wire format. Null/absent
    /// fields are omitted; assistant `tool_calls` use the
    /// `{id, type:"function", function:{name, arguments}}` envelope.
    pub fn to_wire(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert("role".into(), self.role.clone().into());
        match self.role.as_str() {
            "tool" => {
                if let Some(id) = &self.tool_call_id {
                    obj.insert("tool_call_id".into(), id.clone().into());
                }
                obj.insert("content".into(), self.content.clone().into());
            }
            "assistant" if self.tool_calls.is_some() => {
                let calls: Vec<serde_json::Value> = self
                    .tool_calls
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": c.arguments },
                        })
                    })
                    .collect();
                // Some providers reject `content: ""` next to tool_calls;
                // omit it entirely when empty.
                if !self.content.is_empty() {
                    obj.insert("content".into(), self.content.clone().into());
                }
                obj.insert("tool_calls".into(), calls.into());
            }
            _ => {
                obj.insert("content".into(), self.content.clone().into());
            }
        }
        serde_json::Value::Object(obj)
    }
}

/// Incremental output of a streaming chat request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    /// A fragment of assistant text.
    ContentDelta(String),
    /// The model finished with tool calls (complete, accumulated).
    ToolCalls(Vec<ToolCall>),
    /// The stream terminated. `finish_reason` is the provider's terminating
    /// reason ("stop", "length", "tool_calls", ...), or `None` when the stream
    /// ended without one (bare `data: [DONE]` or EOF). "length" with no
    /// content means a reasoning model ate the whole token budget thinking.
    Done { finish_reason: Option<String> },
    /// Token usage reported by the provider (usually a stream-end chunk).
    /// `prompt_tokens` is the size of the request context — the agent uses
    /// it to decide when to autocompact. Emitted at most once per stream.
    Usage {
        prompt_tokens: u64,
        total_tokens: u64,
    },
    /// The provider reported an error inside the stream.
    Error(String),
}

/// A streaming chat backend.
///
/// `Send` so boxed providers can move into worker threads (the GUI milestone
/// runs the agent off the UI thread).
pub trait ChatProvider: Send {
    /// Stream one chat completion. `tools` are OpenAI function envelopes
    /// (see [`crate::tools::Registry::schemas`]); an empty slice means no
    /// tools. `max_tokens` overrides the profile's completion budget for this
    /// attempt only (`None` uses the configured value); the agent uses it to
    /// retry length-truncated rounds with a larger budget. Events are
    /// delivered to `on_event` as they arrive. If `cancel` is set, stop early
    /// and return `Ok(())`.
    fn stream_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[serde_json::Value],
        max_tokens: Option<u32>,
        cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<()>;

    /// The completion budget (`max_tokens`) configured in the profile. The
    /// agent doubles from this base when a round is length-truncated.
    fn max_tokens(&self) -> u32;

    /// The model's total context window (`context_limit`) in tokens. The
    /// agent compares prompt usage against it to trigger compaction.
    fn context_limit(&self) -> u32;

    /// List model ids advertised by the provider (`GET /models`).
    fn list_models(&self) -> Result<Vec<String>>;
}

/// Build a provider from a profile. All presets are OpenAI-compatible for
/// now; unknown presets fall back to the same dialect rather than failing.
pub fn build_provider(
    profile: &ProviderProfile,
    api_key: Option<&str>,
) -> Result<Box<dyn ChatProvider>> {
    if profile.base_url.trim().is_empty() {
        return Err(KeyAiError::Config(
            "provider base_url must not be empty".to_string(),
        ));
    }
    if profile.model.trim().is_empty() {
        return Err(KeyAiError::Config(
            "provider model must not be empty".to_string(),
        ));
    }
    Ok(Box::new(openai::OpenAiProvider::new(profile, api_key)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_plain_messages() {
        let m = ChatMessage::user("hello");
        assert_eq!(
            m.to_wire(),
            serde_json::json!({"role":"user","content":"hello"})
        );
        let m = ChatMessage::system("be brief");
        assert_eq!(
            m.to_wire(),
            serde_json::json!({"role":"system","content":"be brief"})
        );
        let m = ChatMessage::assistant("");
        assert_eq!(
            m.to_wire(),
            serde_json::json!({"role":"assistant","content":""})
        );
    }

    #[test]
    fn wire_assistant_tool_calls_envelope() {
        let m = ChatMessage::assistant_with_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "web_search".into(),
                arguments: "{\"query\":\"rust\"}".into(),
            }],
        );
        assert_eq!(
            m.to_wire(),
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "web_search", "arguments": "{\"query\":\"rust\"}"}
                }]
            })
        );
        // Non-empty content is kept alongside the calls.
        let m = ChatMessage::assistant_with_calls(
            "searching",
            vec![ToolCall {
                id: "c".into(),
                name: "n".into(),
                arguments: "{}".into(),
            }],
        );
        let wire = m.to_wire();
        assert_eq!(wire["content"], "searching");
        assert_eq!(wire["tool_calls"][0]["type"], "function");
    }

    #[test]
    fn wire_tool_result() {
        let m = ChatMessage::tool_result("call_9", "42");
        assert_eq!(
            m.to_wire(),
            serde_json::json!({"role":"tool","tool_call_id":"call_9","content":"42"})
        );
    }

    #[test]
    fn serde_round_trip_skips_none() {
        let m = ChatMessage::user("x");
        let json = serde_json::to_string(&m).unwrap();
        assert!(!json.contains("tool_calls"));
        assert!(!json.contains("tool_call_id"));
        let back: ChatMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, m);

        let call = ToolCall {
            id: "a".into(),
            name: "b".into(),
            arguments: "{}".into(),
        };
        let back: ToolCall = serde_json::from_str(&serde_json::to_string(&call).unwrap()).unwrap();
        assert_eq!(back, call);
    }

    #[test]
    fn factory_rejects_empty_base_url_or_model() {
        let mut p = ProviderProfile::openrouter();
        p.base_url = "  ".into();
        assert!(build_provider(&p, None).is_err());
        let mut p = ProviderProfile::openrouter();
        p.model = String::new();
        assert!(build_provider(&p, None).is_err());
        assert!(build_provider(&ProviderProfile::openrouter(), Some("k")).is_ok());
    }
}
