//! OpenAI-compatible chat provider (OpenRouter, llama.cpp, vLLM, OpenAI, ...).
//!
//! Streaming via `reqwest::blocking` + a [`BufReader`] line loop feeding the
//! pure [`super::sse::SseParser`]. There is deliberately **no total timeout**
//! (streams can be long); only a connect timeout is enforced. One retry is
//! allowed for network failures / 5xx, and one tools-disabled fallback for
//! 400s that mention "tool".

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::sse::SseParser;
use super::{ChatMessage, ChatProvider, ProviderEvent};
use crate::config::ProviderProfile;
use crate::error::{KeyAiError, Result};

/// Connect timeout for provider requests; streaming itself is unbounded.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// An OpenAI-compatible HTTP provider.
pub struct OpenAiProvider {
    base_url: String,
    api_key: Option<String>,
    model: String,
    temperature: f32,
    max_tokens: u32,
    context_limit: u32,
    supports_tools: bool,
    client: reqwest::blocking::Client,
}

impl std::fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("model", &self.model)
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("context_limit", &self.context_limit)
            .field("supports_tools", &self.supports_tools)
            .finish()
    }
}

impl OpenAiProvider {
    /// Build from a profile. The trailing slash of `base_url` is normalized
    /// away so endpoint joins are predictable.
    pub fn new(profile: &ProviderProfile, api_key: Option<&str>) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| KeyAiError::Provider(format!("could not build HTTP client: {e}")))?;
        Ok(Self {
            base_url: profile.base_url.trim().trim_end_matches('/').to_string(),
            api_key: api_key.map(str::to_string),
            model: profile.model.clone(),
            temperature: profile.temperature,
            max_tokens: profile.max_tokens,
            context_limit: profile.context_limit,
            supports_tools: profile.supports_tools,
            client,
        })
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    /// Assemble the chat-completions request body. Pure, for unit testing.
    /// `max_tokens` overrides the profile budget for this attempt only.
    fn request_body(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        with_tools: bool,
        max_tokens: Option<u32>,
    ) -> Value {
        let wire: Vec<Value> = messages.iter().map(ChatMessage::to_wire).collect();
        let mut body = json!({
            "model": self.model,
            "messages": wire,
            "stream": true,
            "temperature": self.temperature,
            "max_tokens": max_tokens.unwrap_or(self.max_tokens),
        });
        if with_tools && !tools.is_empty() && self.supports_tools {
            body["tools"] = Value::Array(tools.to_vec());
            body["tool_choice"] = json!("auto");
        }
        body
    }

    fn authorized(
        &self,
        req: reqwest::blocking::RequestBuilder,
    ) -> reqwest::blocking::RequestBuilder {
        let mut req = req.header("Accept", "text/event-stream");
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        // OpenRouter attribution headers; harmless on other gateways.
        req = req
            .header("HTTP-Referer", "https://github.com/keyai")
            .header("X-Title", "KeyAI");
        req
    }

    /// Stream one completion, retrying once on network/5xx failures and once
    /// without tools if a tools request is rejected with a tool-related 400.
    fn stream_with_retries(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        max_tokens: Option<u32>,
        cancel: &Arc<AtomicBool>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<()> {
        let mut with_tools = !tools.is_empty() && self.supports_tools;
        let mut retried_network = false;
        let mut retried_tools = false;
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Ok(());
            }
            let body = self.request_body(messages, tools, with_tools, max_tokens);
            let response = self
                .authorized(self.client.post(self.endpoint("/chat/completions")))
                .json(&body)
                .send();
            let response = match response {
                Ok(r) => r,
                Err(e) => {
                    if !retried_network {
                        retried_network = true;
                        log::debug!("provider network error, retrying once: {e}");
                        continue;
                    }
                    return Err(KeyAiError::Provider(format!(
                        "could not reach provider at {}: {e}",
                        self.base_url
                    )));
                }
            };
            let status = response.status();
            if status.is_success() {
                return self.consume_stream(response, cancel, on_event);
            }
            let text = response.text().unwrap_or_default();
            if status.is_server_error() && !retried_network {
                retried_network = true;
                log::debug!("provider returned {status}, retrying once");
                continue;
            }
            if status.as_u16() == 400
                && with_tools
                && !retried_tools
                && text.to_ascii_lowercase().contains("tool")
            {
                retried_tools = true;
                with_tools = false;
                log::debug!("provider rejected tools (400); retrying without tools");
                continue;
            }
            return Err(friendly_http_error(
                status.as_u16(),
                &text,
                &self.model,
                &self.base_url,
            ));
        }
    }

    /// Read the SSE body line by line, honoring cancellation between lines.
    fn consume_stream(
        &self,
        response: reqwest::blocking::Response,
        cancel: &Arc<AtomicBool>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<()> {
        let mut parser = SseParser::new();
        let reader = BufReader::new(response);
        for line in reader.lines() {
            if cancel.load(Ordering::SeqCst) {
                return Ok(());
            }
            let line = line.map_err(|e| {
                KeyAiError::Provider(format!("stream read failed mid-response: {e}"))
            })?;
            parser.feed_line(&line, on_event);
        }
        // Diagnostics only: counts and the finish reason, never prompts/keys.
        if let Some((prompt_tokens, total_tokens)) = parser.usage() {
            log::debug!(
                "provider usage: prompt_tokens={prompt_tokens}, total_tokens={total_tokens}"
            );
        }
        let (content_chars, reasoning_chars) = (parser.content_chars(), parser.reasoning_chars());
        if parser.finish_reason() == Some("length") {
            log::warn!(
                "provider stream hit the token limit: finish_reason=length, \
                 content_chars={content_chars}, reasoning_chars={reasoning_chars}"
            );
        } else {
            log::debug!(
                "provider stream ended: finish_reason={:?}, content_chars={content_chars}, \
                 reasoning_chars={reasoning_chars}",
                parser.finish_reason()
            );
        }
        Ok(())
    }
}

impl ChatProvider for OpenAiProvider {
    fn stream_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        max_tokens: Option<u32>,
        cancel: &Arc<AtomicBool>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<()> {
        self.stream_with_retries(messages, tools, max_tokens, cancel, on_event)
    }

    fn max_tokens(&self) -> u32 {
        self.max_tokens
    }

    fn context_limit(&self) -> u32 {
        self.context_limit
    }

    fn list_models(&self) -> Result<Vec<String>> {
        let mut req = self
            .client
            .get(self.endpoint("/models"))
            .header("Accept", "application/json");
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let response = req.send().map_err(|e| {
            KeyAiError::Provider(format!("could not list models from {}: {e}", self.base_url))
        })?;
        let status = response.status();
        let text = response.text().unwrap_or_default();
        if !status.is_success() {
            return Err(friendly_http_error(
                status.as_u16(),
                &text,
                &self.model,
                &self.base_url,
            ));
        }
        let parsed: Value = serde_json::from_str(&text).map_err(|e| {
            KeyAiError::Provider(format!(
                "invalid /models response from {}: {e}",
                self.base_url
            ))
        })?;
        let ids = parsed
            .get("data")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(ids)
    }
}

/// Map a non-2xx provider response to a friendly, actionable error. Pure,
/// for unit testing. Secret values never appear here (only the response body
/// the provider itself sent, truncated).
fn friendly_http_error(status: u16, body: &str, model: &str, base_url: &str) -> KeyAiError {
    let detail = extract_error_message(body);
    let hint = match status {
        401 | 403 => {
            "authentication failed: check your API key (env var, keyring, or provider config)"
        }
        404 => "endpoint or model not found: check the model id and base_url",
        429 => "rate limited by the provider: wait a moment and try again",
        500..=599 => "the provider reported a server error",
        _ => "the provider rejected the request",
    };
    let mut msg = format!("HTTP {status}: {hint}");
    if status == 404 {
        msg.push_str(&format!(" (model '{model}', base_url '{base_url}')"));
    }
    if !detail.is_empty() {
        msg.push_str(&format!(" — {detail}"));
    }
    KeyAiError::Provider(msg)
}

/// Pull `error.message` (or `error`/`message` as a string) out of a provider
/// error body; fall back to a truncated raw snippet.
fn extract_error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        for candidate in [
            v.get("error").and_then(|e| e.get("message")),
            v.get("error"),
            v.get("message"),
        ] {
            if let Some(s) = candidate.and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    return truncate_chars(s.trim(), 300);
                }
            }
        }
    }
    truncate_chars(body.trim(), 300)
}

/// Char-safe truncation (never splits a UTF-8 sequence).
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;

    fn provider(supports_tools: bool) -> OpenAiProvider {
        let profile = ProviderProfile {
            supports_tools,
            ..ProviderProfile::openrouter()
        };
        OpenAiProvider::new(&profile, Some("test-key")).unwrap()
    }

    fn tools() -> Vec<Value> {
        vec![json!({
            "type": "function",
            "function": {"name": "web_search", "description": "search", "parameters": {"type": "object"}}
        })]
    }

    #[test]
    fn request_body_serialization_with_tools() {
        let p = provider(true);
        let msgs = [
            ChatMessage::system("sys"),
            ChatMessage::user("hi"),
            ChatMessage::assistant_with_calls(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "web_search".into(),
                    arguments: "{}".into(),
                }],
            ),
            ChatMessage::tool_result("c1", "result"),
        ];
        let body = p.request_body(&msgs, &tools(), true, None);
        assert_eq!(body["model"], "anthropic/claude-haiku-5.5");
        assert_eq!(body["stream"], true);
        // temperature is f32 in the profile; compare with f32 precision.
        assert!((body["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        assert_eq!(body["max_tokens"], 8192);
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["tools"][0]["function"]["name"], "web_search");
        let wire = body["messages"].as_array().unwrap();
        assert_eq!(wire.len(), 4);
        assert_eq!(wire[0], json!({"role":"system","content":"sys"}));
        assert_eq!(wire[2]["tool_calls"][0]["type"], "function");
        assert!(wire[2].get("content").is_none());
        assert_eq!(
            wire[3],
            json!({"role":"tool","tool_call_id":"c1","content":"result"})
        );
        // Body must round-trip through JSON without loss.
        let reparsed: Value = serde_json::from_str(&body.to_string()).unwrap();
        assert_eq!(reparsed, body);
    }

    #[test]
    fn request_body_omits_tools_when_disabled_empty_or_unsupported() {
        let msgs = [ChatMessage::user("hi")];
        // Explicitly disabled for this attempt (400 fallback path).
        let body = provider(true).request_body(&msgs, &tools(), false, None);
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
        // Empty tool list.
        let body = provider(true).request_body(&msgs, &[], true, None);
        assert!(body.get("tools").is_none());
        // Profile does not support tools.
        let body = provider(false).request_body(&msgs, &tools(), true, None);
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn request_body_honors_per_attempt_max_tokens_override() {
        let p = provider(true);
        let msgs = [ChatMessage::user("hi")];
        assert_eq!(p.max_tokens(), 8192);
        assert_eq!(
            p.request_body(&msgs, &[], true, None)["max_tokens"],
            8192,
            "None uses the profile budget"
        );
        assert_eq!(
            p.request_body(&msgs, &[], true, Some(16384))["max_tokens"],
            16384,
            "an explicit override wins for this attempt"
        );
    }

    #[test]
    fn error_mapping_is_friendly_and_extracts_message() {
        let body = r#"{"error":{"message":"Invalid API key provided","type":"auth"}}"#;
        let e = friendly_http_error(401, body, "m", "https://x").to_string();
        assert!(e.contains("API key"), "{e}");
        assert!(e.contains("Invalid API key provided"), "{e}");

        let e = friendly_http_error(404, "", "my-model", "https://x/v1").to_string();
        assert!(e.contains("my-model") && e.contains("https://x/v1"), "{e}");

        let e = friendly_http_error(429, r#"{"error":"slow down"}"#, "m", "u").to_string();
        assert!(e.contains("rate limited") && e.contains("slow down"), "{e}");

        let e = friendly_http_error(503, "upstream boom", "m", "u").to_string();
        assert!(
            e.contains("server error") && e.contains("upstream boom"),
            "{e}"
        );

        let e = friendly_http_error(400, r#"{"message":"tools are not supported"}"#, "m", "u")
            .to_string();
        assert!(e.contains("tools are not supported"), "{e}");
    }

    #[test]
    fn error_body_truncation_is_char_safe() {
        let long = "é".repeat(500);
        let body = json!({"error": {"message": long}}).to_string();
        let e = friendly_http_error(400, &body, "m", "u").to_string();
        assert!(e.contains('…'));
        assert!(e.chars().count() < 500);
        // Non-JSON bodies fall back to a raw snippet.
        let e = friendly_http_error(502, "<html>bad gateway</html>", "m", "u").to_string();
        assert!(e.contains("bad gateway"));
    }

    #[test]
    fn debug_redacts_api_key() {
        let p = provider(true);
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("test-key"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn base_url_trailing_slash_normalized() {
        let profile = ProviderProfile {
            base_url: "https://example.com/v1/".into(),
            ..ProviderProfile::openrouter()
        };
        let p = OpenAiProvider::new(&profile, None).unwrap();
        assert_eq!(
            p.endpoint("/chat/completions"),
            "https://example.com/v1/chat/completions"
        );
    }
}
