//! Pure OpenAI SSE chunk parsing (no I/O, fully unit-testable).
//!
//! Feed raw response lines (newline already stripped) to [`SseParser::feed_line`];
//! it accumulates `chat.completion.chunk` deltas and emits [`ProviderEvent`]s:
//!
//! - `choices[0].delta.content` -> [`ProviderEvent::ContentDelta`]
//! - `choices[0].delta.tool_calls[]` fragments are accumulated by `index`
//!   (id / function.name / function.arguments) and flushed as
//!   [`ProviderEvent::ToolCalls`] when `finish_reason == "tool_calls"`.
//! - `finish_reason == "stop"` (or `"length"`) or `data: [DONE]` ->
//!   [`ProviderEvent::Done`] carrying the terminating finish reason
//!   (emitted at most once).
//! - A chunk carrying `usage.prompt_tokens` (usually the stream-end usage
//!   chunk, which may have empty `choices`) -> [`ProviderEvent::Usage`]
//!   (emitted at most once).
//! - An in-stream `{"error": ...}` object -> [`ProviderEvent::Error`].
//!
//! Unknown fields (keep-alive comments, ...) are ignored.
//! `reasoning_content` (thinking deltas from reasoning models) never becomes
//! assistant content, but its char count is tracked for diagnostics, as is
//! the emitted content char count. Malformed JSON lines are skipped rather
//! than aborting the stream.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{ProviderEvent, ToolCall};

/// Incremental accumulator for one streamed tool call.
#[derive(Debug, Default)]
struct ToolCallBuilder {
    id: Option<String>,
    name: String,
    arguments: String,
}

/// Stateful parser for an OpenAI-compatible `text/event-stream` body.
#[derive(Debug, Default)]
pub struct SseParser {
    calls: BTreeMap<u64, ToolCallBuilder>,
    done_emitted: bool,
    calls_emitted: bool,
    usage_emitted: bool,
    /// Last reported (prompt_tokens, total_tokens), if any.
    usage: Option<(u64, u64)>,
    /// Terminating finish reason seen so far (carried by `Done`).
    finish_reason: Option<String>,
    /// Chars of assistant content emitted (diagnostics only).
    content_chars: usize,
    /// Chars of `reasoning_content` seen (diagnostics only; never emitted).
    reasoning_chars: usize,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// The terminating `finish_reason` ("stop", "length", "tool_calls", ...),
    /// or `None` until a finish chunk arrives.
    pub fn finish_reason(&self) -> Option<&str> {
        self.finish_reason.as_deref()
    }

    /// Chars of assistant content emitted so far (diagnostics only).
    pub fn content_chars(&self) -> usize {
        self.content_chars
    }

    /// Chars of reasoning (thinking) deltas seen so far (diagnostics only).
    pub fn reasoning_chars(&self) -> usize {
        self.reasoning_chars
    }

    /// Reported token usage `(prompt_tokens, total_tokens)`, if the provider
    /// sent a usage chunk.
    pub fn usage(&self) -> Option<(u64, u64)> {
        self.usage
    }

    /// Process one raw SSE line. Events are delivered to `on_event` in order.
    pub fn feed_line(&mut self, line: &str, on_event: &mut dyn FnMut(ProviderEvent)) {
        let line = line.trim();
        // Blank lines, comments (`: ping`), and non-data fields carry no payload.
        let Some(data) = line.strip_prefix("data:") else {
            return;
        };
        let data = data.trim();
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            self.emit_done(on_event);
            return;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return; // tolerate malformed keep-alive/partial lines
        };
        if let Some(err) = chunk.get("error") {
            if !err.is_null() {
                on_event(ProviderEvent::Error(error_text(err)));
            }
            return;
        }
        // Usage arrives on a stream-end chunk that may carry empty (or no)
        // `choices`, so it must be handled before the choices early-return.
        if let Some(usage) = chunk.get("usage").filter(|u| !u.is_null()) {
            if let Some(prompt_tokens) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                if !self.usage_emitted {
                    self.usage_emitted = true;
                    let total_tokens = usage
                        .get("total_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(prompt_tokens);
                    self.usage = Some((prompt_tokens, total_tokens));
                    on_event(ProviderEvent::Usage {
                        prompt_tokens,
                        total_tokens,
                    });
                }
            }
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return;
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    self.content_chars += text.chars().count();
                    on_event(ProviderEvent::ContentDelta(text.to_string()));
                }
            }
            // Reasoning models stream thinking first; count it for
            // diagnostics but never surface it as assistant content.
            if let Some(text) = delta.get("reasoning_content").and_then(Value::as_str) {
                self.reasoning_chars += text.chars().count();
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    self.accumulate_call(call);
                }
            }
        }
        let finish = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        match finish {
            Some("tool_calls") => {
                self.finish_reason = Some("tool_calls".to_string());
                // Some gateways (OpenRouter) echo the finish chunk a second
                // time with `usage` attached; emit the accumulated calls once.
                if !self.calls_emitted {
                    self.calls_emitted = true;
                    let calls = self.take_calls();
                    on_event(ProviderEvent::ToolCalls(calls));
                }
            }
            // stop, length, content_filter, ... all terminate the stream.
            Some(other) => {
                self.finish_reason = Some(other.to_string());
                self.emit_done(on_event);
            }
            None => {}
        }
    }

    fn accumulate_call(&mut self, call: &Value) {
        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
        let entry = self.calls.entry(index).or_default();
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            if !id.is_empty() && entry.id.is_none() {
                entry.id = Some(id.to_string());
            }
        }
        if let Some(function) = call.get("function") {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                entry.name.push_str(name);
            }
            if let Some(args) = function.get("arguments").and_then(Value::as_str) {
                entry.arguments.push_str(args);
            }
        }
    }

    /// Drain accumulated calls in index order. Entries without a name are
    /// unusable and dropped; a missing id gets a stable synthetic fallback.
    fn take_calls(&mut self) -> Vec<ToolCall> {
        std::mem::take(&mut self.calls)
            .into_iter()
            .filter(|(_, b)| !b.name.is_empty())
            .map(|(index, b)| ToolCall {
                id: b.id.unwrap_or_else(|| format!("call_{index}")),
                name: b.name,
                arguments: b.arguments,
            })
            .collect()
    }

    fn emit_done(&mut self, on_event: &mut dyn FnMut(ProviderEvent)) {
        if !self.done_emitted {
            self.done_emitted = true;
            on_event(ProviderEvent::Done {
                finish_reason: self.finish_reason.clone(),
            });
        }
    }
}

/// Extract a human-readable message from an OpenAI-style error value.
fn error_text(err: &Value) -> String {
    if let Some(msg) = err.get("message").and_then(Value::as_str) {
        return msg.to_string();
    }
    if let Some(s) = err.as_str() {
        return s.to_string();
    }
    err.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(lines: &[&str]) -> Vec<ProviderEvent> {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for line in lines {
            parser.feed_line(line, &mut |e| events.push(e));
        }
        events
    }

    fn chunk(delta: Value, finish: Value) -> String {
        format!(
            "data: {}",
            serde_json::json!({
                "id": "chatcmpl-1",
                "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
            })
        )
    }

    fn done(reason: Option<&str>) -> ProviderEvent {
        ProviderEvent::Done {
            finish_reason: reason.map(str::to_string),
        }
    }

    #[test]
    fn plain_text_stream() {
        let lines = [
            ": keep-alive".to_string(),
            String::new(),
            chunk(serde_json::json!({"role": "assistant"}), Value::Null),
            chunk(serde_json::json!({"content": "Hel"}), Value::Null),
            chunk(serde_json::json!({"content": "lo!"}), Value::Null),
            chunk(serde_json::json!({}), serde_json::json!("stop")),
            "data: [DONE]".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![
                ProviderEvent::ContentDelta("Hel".into()),
                ProviderEvent::ContentDelta("lo!".into()),
                done(Some("stop")),
            ]
        );
    }

    #[test]
    fn tool_arguments_split_across_many_chunks() {
        let mut lines = vec![chunk(
            serde_json::json!({"tool_calls": [{"index": 0, "id": "call_abc", "type": "function",
                "function": {"name": "web_search", "arguments": ""}}]}),
            Value::Null,
        )];
        for frag in ["{\"q", "uery\":", "\"rust ", "lang ", "website\"}"] {
            lines.push(chunk(
                serde_json::json!({"tool_calls": [{"index": 0, "function": {"arguments": frag}}]}),
                Value::Null,
            ));
        }
        lines.push(chunk(
            serde_json::json!({}),
            serde_json::json!("tool_calls"),
        ));
        lines.push("data: [DONE]".to_string());
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![
                ProviderEvent::ToolCalls(vec![ToolCall {
                    id: "call_abc".into(),
                    name: "web_search".into(),
                    arguments: "{\"query\":\"rust lang website\"}".into(),
                }]),
                done(Some("tool_calls")),
            ]
        );
    }

    #[test]
    fn multiple_parallel_tool_calls_interleaved() {
        let lines = [
            chunk(
                serde_json::json!({"tool_calls": [
                    {"index": 0, "id": "c0", "function": {"name": "read_file", "arguments": "{\"pa"}},
                    {"index": 1, "id": "c1", "function": {"name": "file_search", "arguments": "{\"query\":"}}
                ]}),
                Value::Null,
            ),
            chunk(
                serde_json::json!({"tool_calls": [
                    {"index": 1, "function": {"arguments": "\"rust\"}"}},
                    {"index": 0, "function": {"arguments": "th\":\"a.txt\"}"}}
                ]}),
                Value::Null,
            ),
            chunk(serde_json::json!({}), serde_json::json!("tool_calls")),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![ProviderEvent::ToolCalls(vec![
                ToolCall {
                    id: "c0".into(),
                    name: "read_file".into(),
                    arguments: "{\"path\":\"a.txt\"}".into()
                },
                ToolCall {
                    id: "c1".into(),
                    name: "file_search".into(),
                    arguments: "{\"query\":\"rust\"}".into()
                },
            ])]
        );
    }

    #[test]
    fn done_marker_only_and_done_is_idempotent() {
        assert_eq!(collect(&["data: [DONE]"]), vec![done(None)]);
        // finish_reason stop followed by [DONE] must not double-emit.
        let lines = [
            chunk(
                serde_json::json!({"content": "x"}),
                serde_json::json!("stop"),
            ),
            "data: [DONE]".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![ProviderEvent::ContentDelta("x".into()), done(Some("stop"))]
        );
    }

    #[test]
    fn error_chunk_object_and_string() {
        let lines = [
            "data: {\"error\": {\"message\": \"upstream overloaded\", \"type\": \"server_error\"}}",
            "data: {\"error\": \"plain failure\"}",
        ];
        assert_eq!(
            collect(&lines),
            vec![
                ProviderEvent::Error("upstream overloaded".into()),
                ProviderEvent::Error("plain failure".into()),
            ]
        );
    }

    #[test]
    fn empty_deltas_and_unknown_fields_are_ignored() {
        let lines = [
            "",
            ": ping",
            "event: message",
            "id: 42",
            "retry: 1000",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\",\"reasoning_content\":\"hmm\"},\"finish_reason\":null}],\"usage\":{\"total_tokens\":9}}",
            "data: {\"choices\":[]}",
            "data: {\"object\":\"chat.completion.chunk\"}",
            "data: not-json",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":null}]}",
        ];
        assert_eq!(collect(&lines), vec![]);
    }

    #[test]
    fn duplicate_finish_chunk_with_usage_emits_calls_once() {
        // OpenRouter echoes the tool_calls finish chunk a second time with
        // `usage` attached; the empty second flush must not clobber the first.
        let finish = chunk(serde_json::json!({}), serde_json::json!("tool_calls"));
        let mut with_usage: Value =
            serde_json::from_str(finish.strip_prefix("data: ").unwrap()).unwrap();
        with_usage["usage"] = serde_json::json!({"total_tokens": 535});
        let lines = [
            chunk(
                serde_json::json!({"tool_calls": [{"index": 0, "id": "toolu_1", "function": {"name": "web_search", "arguments": "{\"query\":\"rust\"}"}}]}),
                Value::Null,
            ),
            finish,
            format!("data: {with_usage}"),
            "data: [DONE]".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![
                ProviderEvent::ToolCalls(vec![ToolCall {
                    id: "toolu_1".into(),
                    name: "web_search".into(),
                    arguments: "{\"query\":\"rust\"}".into(),
                }]),
                done(Some("tool_calls")),
            ]
        );
    }

    #[test]
    fn usage_chunk_emits_usage_once() {
        // The qwen/DashScope shape: a final usage-only chunk with empty
        // choices, followed by [DONE]. A repeated usage chunk must not
        // double-emit.
        let lines = [
            chunk(serde_json::json!({"content": "hi"}), Value::Null),
            chunk(serde_json::json!({}), serde_json::json!("stop")),
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1234,\"total_tokens\":1300}}"
                .to_string(),
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9999,\"total_tokens\":9999}}"
                .to_string(),
            "data: [DONE]".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![
                ProviderEvent::ContentDelta("hi".into()),
                done(Some("stop")),
                ProviderEvent::Usage {
                    prompt_tokens: 1234,
                    total_tokens: 1300
                },
            ]
        );
    }

    #[test]
    fn usage_on_finish_chunk_and_missing_total_falls_back() {
        let mut finish: Value = serde_json::from_str(
            chunk(serde_json::json!({}), serde_json::json!("stop"))
                .strip_prefix("data: ")
                .unwrap(),
        )
        .unwrap();
        finish["usage"] = serde_json::json!({"prompt_tokens": 77});
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        parser.feed_line(&format!("data: {finish}"), &mut |e| events.push(e));
        assert_eq!(
            events,
            vec![
                ProviderEvent::Usage {
                    prompt_tokens: 77,
                    total_tokens: 77
                },
                done(Some("stop")),
            ]
        );
        assert_eq!(parser.usage(), Some((77, 77)));
        // Usage without prompt_tokens is ignored (nothing to measure).
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        parser.feed_line("data: {\"usage\":{\"total_tokens\":9}}", &mut |e| {
            events.push(e)
        });
        assert!(events.is_empty());
        assert_eq!(parser.usage(), None);
    }

    #[test]
    fn empty_string_finish_reason_is_not_terminal() {
        let lines = [
            chunk(serde_json::json!({"content": "a"}), serde_json::json!("")),
            chunk(
                serde_json::json!({"content": "b"}),
                serde_json::json!("stop"),
            ),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![
                ProviderEvent::ContentDelta("a".into()),
                ProviderEvent::ContentDelta("b".into()),
                done(Some("stop")),
            ]
        );
    }

    #[test]
    fn length_finish_reason_ends_stream() {
        let lines = [chunk(
            serde_json::json!({"content": "partial"}),
            serde_json::json!("length"),
        )];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![
                ProviderEvent::ContentDelta("partial".into()),
                done(Some("length")),
            ]
        );
    }

    #[test]
    fn reasoning_content_is_counted_but_never_emitted() {
        // The reasoning-model shape: thinking deltas, then a length finish
        // with zero content. Only the finish surfaces as an event.
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        let lines = [
            chunk(serde_json::json!({"reasoning_content": "hmm"}), Value::Null),
            chunk(
                serde_json::json!({"reasoning_content": "let me think"}),
                Value::Null,
            ),
            chunk(serde_json::json!({}), serde_json::json!("length")),
            "data: [DONE]".to_string(),
        ];
        for line in &lines {
            parser.feed_line(line, &mut |e| events.push(e));
        }
        assert_eq!(events, vec![done(Some("length"))]);
        assert_eq!(parser.reasoning_chars(), 3 + 12);
        assert_eq!(parser.content_chars(), 0);
        assert_eq!(parser.finish_reason(), Some("length"));
    }

    #[test]
    fn diagnostics_track_content_and_finish_reason() {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        assert_eq!(parser.finish_reason(), None);
        let lines = [
            chunk(serde_json::json!({"content": "héllo"}), Value::Null),
            chunk(
                serde_json::json!({"content": "!"}),
                serde_json::json!("stop"),
            ),
        ];
        for line in &lines {
            parser.feed_line(line, &mut |e| events.push(e));
        }
        assert_eq!(events.len(), 3);
        assert_eq!(parser.content_chars(), 6); // chars, not bytes
        assert_eq!(parser.reasoning_chars(), 0);
        assert_eq!(parser.finish_reason(), Some("stop"));
    }

    #[test]
    fn missing_id_gets_synthetic_fallback() {
        let lines = [chunk(
            serde_json::json!({"tool_calls": [{"index": 3, "function": {"name": "t", "arguments": "{}"}}]}),
            serde_json::json!("tool_calls"),
        )];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![ProviderEvent::ToolCalls(vec![ToolCall {
                id: "call_3".into(),
                name: "t".into(),
                arguments: "{}".into(),
            }])]
        );
    }

    #[test]
    fn name_split_across_chunks_and_nameless_entry_dropped() {
        let lines = [
            chunk(
                serde_json::json!({"tool_calls": [
                    {"index": 0, "id": "a", "function": {"name": "web_", "arguments": ""}},
                    {"index": 1, "function": {"arguments": "orphan"}}
                ]}),
                Value::Null,
            ),
            chunk(
                serde_json::json!({"tool_calls": [{"index": 0, "function": {"name": "search", "arguments": "{}"}}]}),
                Value::Null,
            ),
            chunk(serde_json::json!({}), serde_json::json!("tool_calls")),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&refs),
            vec![ProviderEvent::ToolCalls(vec![ToolCall {
                id: "a".into(),
                name: "web_search".into(),
                arguments: "{}".into(),
            }])]
        );
    }
}
