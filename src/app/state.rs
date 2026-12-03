//! UI state and the pure decision logic behind the popup UX.
//!
//! Nothing here depends on egui, so the warm-expiry rule, hide/show
//! transitions, transcript streaming semantics, and the cold-start
//! fresh-vs-onboarding choice are all unit-testable.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::provider::ToolCall;
use crate::storage::{MessageRow, SessionRow};

use super::onboarding::OnboardingState;
use super::settings::SettingsState;
use super::setup::PendingSave;
use super::View;

/// Who authored a transcript entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    /// A system note or the compaction divider (never model output).
    System,
}

/// One tool invocation shown as an expandable status line under an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolTrace {
    pub name: String,
    /// Short display summary ("5 results", "query: rust", an error, ...).
    pub summary: String,
    /// `None` while the tool is running; `Some(ok)` once it finished.
    pub ok: Option<bool>,
    /// Pretty-printed call arguments (empty for old history rows).
    pub args: String,
    /// Tool output sent to the model, char-capped for UI sanity (empty for
    /// old history rows that did not persist it).
    pub result: String,
}

/// One transcript entry: a user prompt or an assistant answer segment.
///
/// A turn with tool rounds produces several assistant segments: the text
/// before a tool call plus its traces, then a new segment for the text after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiMessage {
    pub role: Role,
    pub text: String,
    pub tool_trace: Vec<ToolTrace>,
    /// True while assistant text is still arriving.
    pub streaming: bool,
    /// `Some(briefing)` marks a compaction divider: a collapsible block
    /// showing the persisted summary of the earlier conversation.
    pub summary: Option<String>,
}

impl UiMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            text: text.into(),
            tool_trace: Vec::new(),
            streaming: false,
            summary: None,
        }
    }

    fn assistant(text: impl Into<String>, streaming: bool) -> Self {
        Self {
            role: Role::Assistant,
            text: text.into(),
            tool_trace: Vec::new(),
            streaming,
            summary: None,
        }
    }

    /// A plain system note (e.g. "Nothing to compact…").
    pub fn system_note(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            text: text.into(),
            tool_trace: Vec::new(),
            streaming: false,
            summary: None,
        }
    }

    /// The compaction divider: `note` is the status line, `summary` the
    /// collapsible briefing of the folded-away conversation.
    pub fn compaction_divider(note: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            text: note.into(),
            tool_trace: Vec::new(),
            streaming: false,
            summary: Some(summary.into()),
        }
    }
}

/// Push a user prompt onto the transcript.
pub fn push_user(transcript: &mut Vec<UiMessage>, text: &str) {
    transcript.push(UiMessage::user(text));
}

/// Push a plain system note onto the transcript.
pub fn push_note(transcript: &mut Vec<UiMessage>, text: &str) {
    transcript.push(UiMessage::system_note(text));
}

/// Insert the compaction divider. When an assistant segment is still
/// streaming (autocompact mid-turn), the divider goes BEFORE it so incoming
/// deltas keep flowing into the open segment.
pub fn push_compaction(transcript: &mut Vec<UiMessage>, note: &str, summary: &str) {
    let divider = UiMessage::compaction_divider(note, summary);
    let insert_at = match transcript.last() {
        Some(m) if m.role == Role::Assistant && m.streaming => transcript.len() - 1,
        _ => transcript.len(),
    };
    transcript.insert(insert_at, divider);
}

/// Open an empty streaming assistant segment (called when a turn starts).
pub fn begin_assistant(transcript: &mut Vec<UiMessage>) {
    transcript.push(UiMessage::assistant(String::new(), true));
}

/// Append streamed assistant text. Continues the current streaming segment,
/// or opens a new one after a tool round finalized the previous segment.
pub fn append_delta(transcript: &mut Vec<UiMessage>, delta: &str) {
    if let Some(last) = transcript.last_mut() {
        if last.role == Role::Assistant && last.streaming {
            last.text.push_str(delta);
            return;
        }
    }
    transcript.push(UiMessage::assistant(delta, true));
}

/// Record a tool start: finalize the current assistant segment (its text is
/// complete for now) and attach a running trace to it. `args` is the
/// pretty-printed call arguments for the expandable trace body.
pub fn tool_started(transcript: &mut Vec<UiMessage>, name: &str, summary: &str, args: &str) {
    if !matches!(transcript.last(), Some(m) if m.role == Role::Assistant) {
        transcript.push(UiMessage::assistant(String::new(), false));
    }
    let last = transcript.last_mut().expect("pushed above if missing");
    last.streaming = false;
    last.tool_trace.push(ToolTrace {
        name: name.to_string(),
        summary: summary.to_string(),
        ok: None,
        args: args.to_string(),
        result: String::new(),
    });
}

/// Record a tool finish on the most recent pending trace of that name.
/// `result` is the (char-capped) tool output sent back to the model.
pub fn tool_finished(
    transcript: &mut Vec<UiMessage>,
    name: &str,
    summary: &str,
    ok: bool,
    result: &str,
) {
    if let Some(msg) = transcript.last_mut() {
        if msg.role == Role::Assistant {
            if let Some(trace) = msg
                .tool_trace
                .iter_mut()
                .rev()
                .find(|t| t.ok.is_none() && t.name == name)
            {
                trace.summary = summary.to_string();
                trace.ok = Some(ok);
                trace.result = result.to_string();
                return;
            }
        }
    }
    // Defensive: no matching pending trace (e.g. events out of order).
    if !matches!(transcript.last(), Some(m) if m.role == Role::Assistant) {
        transcript.push(UiMessage::assistant(String::new(), false));
    }
    transcript
        .last_mut()
        .expect("pushed above")
        .tool_trace
        .push(ToolTrace {
            name: name.to_string(),
            summary: summary.to_string(),
            ok: Some(ok),
            args: String::new(),
            result: result.to_string(),
        });
}

/// Discard the in-progress assistant segment's partial output before a retry
/// re-streams it from scratch (streaming duplication guard). Only touches a
/// *streaming* segment: finalized tool-round segments from earlier rounds
/// keep their text and traces. The next attempt's deltas rebuild the text.
pub fn retry_reset(transcript: &mut [UiMessage]) {
    if let Some(last) = transcript.last_mut() {
        if last.role == Role::Assistant && last.streaming {
            last.text.clear();
            last.tool_trace.clear();
        }
    }
}

/// End the turn: clear every streaming flag and, when the agent reported a
/// non-empty final text, set it on the last assistant segment. Partial text
/// is kept when `full_text` is `None` (error or cancellation).
pub fn finalize(transcript: &mut [UiMessage], full_text: Option<&str>) {
    for msg in transcript.iter_mut() {
        msg.streaming = false;
    }
    if let Some(text) = full_text.filter(|t| !t.is_empty()) {
        if let Some(last) = transcript.last_mut() {
            if last.role == Role::Assistant {
                last.text = text.to_string();
            }
        }
    }
}

/// Rebuild a transcript from persisted rows (history resume).
///
/// Mirrors the live streaming layout: an assistant `tool_calls` row becomes a
/// finalized segment carrying the traces of the tool rows that follow it; the
/// final assistant row becomes the next segment. Tool display summaries are
/// not persisted, so they are re-derived from the stored model payload; trace
/// arguments are recovered from the originating call (matched by id) and
/// results from the stored payload, both char-capped like live traces.
pub fn transcript_from_rows(rows: &[MessageRow]) -> Vec<UiMessage> {
    let mut out: Vec<UiMessage> = Vec::new();
    // Calls from the most recent assistant tool_calls row, so each tool row
    // can recover its arguments by call id.
    let mut pending: Vec<ToolCall> = Vec::new();
    for row in rows {
        match row.role.as_str() {
            "user" => {
                pending.clear();
                out.push(UiMessage::user(row.content.clone()));
            }
            "assistant" => {
                pending = stored_calls(row);
                out.push(UiMessage::assistant(row.content.clone(), false));
            }
            "tool" => {
                let (ok, summary) = trace_from_payload(row.tool_result.as_deref().unwrap_or(""));
                let call_id = row
                    .tool_args
                    .clone()
                    .unwrap_or_else(|| format!("call_{}", row.id));
                let args = pending
                    .iter()
                    .find(|c| c.id == call_id)
                    .map(|c| crate::tools::pretty_args(&c.arguments))
                    .unwrap_or_default();
                let result = crate::tools::truncate_chars(
                    row.tool_result.as_deref().unwrap_or(""),
                    crate::agent::TOOL_TRACE_RESULT_CAP,
                );
                let trace = ToolTrace {
                    name: row.tool_name.clone().unwrap_or_else(|| "tool".to_string()),
                    summary,
                    ok: Some(ok),
                    args,
                    result,
                };
                if !matches!(out.last(), Some(m) if m.role == Role::Assistant) {
                    out.push(UiMessage::assistant(String::new(), false));
                }
                out.last_mut().expect("pushed above").tool_trace.push(trace);
            }
            "summary" => {
                // Compaction point: older messages stay listed above; the
                // divider marks where the model context was folded.
                out.push(UiMessage::compaction_divider(
                    "Earlier conversation compacted.",
                    row.content.clone(),
                ));
            }
            // "system" and unknown roles are not shown.
            _ => {}
        }
    }
    out
}

/// Tool calls persisted on an assistant row: the current JSON-array shape or
/// the legacy single-call shape (tool_name + JSON-object args). Mirrors the
/// agent's history decoding so trace arguments match what the model saw.
fn stored_calls(row: &MessageRow) -> Vec<ToolCall> {
    let Some(args) = &row.tool_args else {
        return Vec::new();
    };
    if let Ok(calls) = serde_json::from_str::<Vec<ToolCall>>(args) {
        if !calls.is_empty() {
            return calls;
        }
    }
    if let Some(name) = &row.tool_name {
        if name != "tool_calls" {
            return vec![ToolCall {
                id: format!("call_{}", row.id),
                name: name.clone(),
                arguments: args.clone(),
            }];
        }
    }
    Vec::new()
}

/// Derive (ok, short summary) from a stored tool payload. Payloads are JSON:
/// `{"error": ...}` means failure; arrays (or `{results: [...]}`) give counts.
pub(crate) fn trace_from_payload(payload: &str) -> (bool, String) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
        return (true, "done".to_string());
    };
    if let Some(err) = value.get("error").and_then(|e| e.as_str()) {
        return (false, crate::tools::truncate_chars(err, 60));
    }
    if let Some(arr) = value.as_array() {
        return (true, format!("{} results", arr.len()));
    }
    if let Some(arr) = value.get("results").and_then(|r| r.as_array()) {
        return (true, format!("{} results", arr.len()));
    }
    (true, "done".to_string())
}

/// What a cold start should show: a fresh chat session when a provider/key is
/// usable, otherwise the onboarding stub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Startup {
    FreshSession,
    Onboarding,
}

pub fn startup_choice(providers_empty: bool, api_key: Option<&str>) -> Startup {
    startup_choice_for(providers_empty, true, api_key)
}

/// Cold-start choice aware of the preset's key requirement: local presets
/// (Ollama, LM Studio) and custom endpoints work without a key, so they go
/// straight to chat even when no key is resolvable.
pub fn startup_choice_for(
    providers_empty: bool,
    needs_key: bool,
    api_key: Option<&str>,
) -> Startup {
    if providers_empty || (needs_key && api_key.is_none()) {
        Startup::Onboarding
    } else {
        Startup::FreshSession
    }
}

/// Whether the warm window has expired and the process should persist + quit:
/// hidden for at least `warm_minutes` and not mid-stream. A stream in flight
/// keeps the process alive so the answer is not lost; expiry is re-checked
/// after it finishes. `warm_minutes == 0` expires as soon as the window hides.
pub fn warm_expired(
    visible: bool,
    hidden_at: Option<Instant>,
    now: Instant,
    warm_minutes: u32,
    streaming: bool,
) -> bool {
    if visible || streaming {
        return false;
    }
    match hidden_at {
        Some(hidden) => {
            now.duration_since(hidden) >= Duration::from_secs(u64::from(warm_minutes) * 60)
        }
        None => false,
    }
}

/// All mutable UI state. Kept free of egui types so transitions are testable.
pub struct AppState {
    pub view: View,
    /// Current conversation; `None` until the worker creates/loads one.
    pub session_id: Option<i64>,
    pub transcript: Vec<UiMessage>,
    pub input: String,
    pub visible: bool,
    pub hidden_at: Option<Instant>,
    pub warm_minutes: u32,
    /// A turn is in flight (input disabled, Stop shown).
    pub streaming: bool,
    /// Token of the turn whose events the UI accepts; stale turns (after
    /// Ctrl+N or loading another session) are ignored.
    pub active_turn: u64,
    /// Shared agent cancellation flag (Stop button, Ctrl+N, quit).
    pub cancel: Option<Arc<AtomicBool>>,
    pub error: Option<String>,
    /// Transient "retrying (n/3)…" note shown while a provider retry is in
    /// flight; cleared as soon as the next attempt produces output or the
    /// turn ends.
    pub retry_status: Option<String>,
    /// Cached session list for the history view.
    pub history: Vec<SessionRow>,
    pub history_loaded: bool,
    pub confirm_clear_all: bool,
    /// Focus the prompt box on the next UI pass (show/resume/new session).
    pub focus_input: bool,
    /// Snap the transcript to the bottom on the next UI pass.
    pub scroll_to_bottom: bool,
    /// BYOP onboarding wizard state (M5).
    pub onboarding: OnboardingState,
    /// Settings editor state (M5); the draft is re-initialized on open.
    pub settings: SettingsState,
    /// Token of the latest model-listing request; stale `ModelsResult`
    /// events (older token) are ignored so they cannot corrupt the picker.
    pub models_token: u64,
    /// The save pipeline currently in flight (key stage / reconfigure).
    pub pending_save: Option<PendingSave>,
}

impl AppState {
    pub fn new(warm_minutes: u32) -> Self {
        Self {
            view: View::Chat,
            session_id: None,
            transcript: Vec::new(),
            input: String::new(),
            visible: true,
            hidden_at: None,
            warm_minutes,
            streaming: false,
            active_turn: 0,
            cancel: None,
            error: None,
            retry_status: None,
            history: Vec::new(),
            history_loaded: false,
            confirm_clear_all: false,
            focus_input: true,
            scroll_to_bottom: true,
            onboarding: OnboardingState::default(),
            settings: SettingsState::default(),
            models_token: 0,
            pending_save: None,
        }
    }

    /// Hide the popup but keep the conversation warm in memory.
    pub fn hide(&mut self, now: Instant) {
        self.visible = false;
        self.hidden_at = Some(now);
    }

    /// Show the popup again, resuming the same conversation.
    pub fn show(&mut self) {
        self.visible = true;
        self.hidden_at = None;
        self.focus_input = true;
    }

    pub fn toggle(&mut self, now: Instant) {
        if self.visible {
            self.hide(now);
        } else {
            self.show();
        }
    }

    pub fn warm_expired(&self, now: Instant) -> bool {
        warm_expired(
            self.visible,
            self.hidden_at,
            now,
            self.warm_minutes,
            self.streaming,
        )
    }

    /// Sending requires a ready session and no turn in flight.
    pub fn can_send(&self) -> bool {
        self.session_id.is_some() && !self.streaming
    }

    /// The last assistant answer text (Ctrl+C fallback when nothing is
    /// selected), searching backwards past tool-only segments.
    pub fn last_answer(&self) -> Option<&str> {
        self.transcript
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.text.is_empty())
            .map(|m| m.text.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Instant {
        Instant::now()
    }

    fn msg(role: Role, text: &str) -> UiMessage {
        UiMessage {
            role,
            text: text.to_string(),
            tool_trace: Vec::new(),
            streaming: false,
            summary: None,
        }
    }

    // ---- warm expiry ----

    #[test]
    fn warm_expiry_never_fires_while_visible() {
        let t = now();
        assert!(!warm_expired(
            true,
            Some(t - Duration::from_secs(3600)),
            t,
            10,
            false
        ));
    }

    #[test]
    fn warm_expiry_waits_for_the_full_window() {
        let t = now();
        let hidden = t - Duration::from_secs(9 * 60);
        assert!(!warm_expired(false, Some(hidden), t, 10, false));
        let hidden = t - Duration::from_secs(10 * 60);
        assert!(warm_expired(false, Some(hidden), t, 10, false));
    }

    #[test]
    fn warm_expiry_blocked_by_streaming() {
        let t = now();
        let hidden = t - Duration::from_secs(3600);
        assert!(!warm_expired(false, Some(hidden), t, 10, true));
        // Once the stream ends, the same hidden state expires.
        assert!(warm_expired(false, Some(hidden), t, 10, false));
    }

    #[test]
    fn warm_expiry_zero_minutes_is_immediate() {
        let t = now();
        assert!(warm_expired(false, Some(t), t, 0, false));
    }

    #[test]
    fn warm_expiry_requires_hidden_at() {
        assert!(!warm_expired(false, None, now(), 10, false));
    }

    // ---- hide/show/toggle transitions ----

    #[test]
    fn toggle_hides_then_shows_and_keeps_transcript() {
        let mut state = AppState::new(10);
        state.session_id = Some(7);
        state.transcript.push(msg(Role::User, "hello"));
        state.transcript.push(msg(Role::Assistant, "hi"));
        let t = now();

        state.toggle(t); // visible -> hidden
        assert!(!state.visible);
        assert_eq!(state.hidden_at, Some(t));
        assert_eq!(state.session_id, Some(7));
        assert_eq!(state.transcript.len(), 2);

        state.toggle(t + Duration::from_secs(5)); // hidden -> shown (warm resume)
        assert!(state.visible);
        assert_eq!(state.hidden_at, None);
        assert_eq!(state.session_id, Some(7));
        assert_eq!(state.transcript.len(), 2);
        assert!(state.focus_input);
    }

    #[test]
    fn hide_does_not_cancel_streaming() {
        let mut state = AppState::new(10);
        state.streaming = true;
        state.hide(now());
        assert!(state.streaming);
        assert!(!state.warm_expired(now() + Duration::from_secs(3600)));
    }

    // ---- cold start choice ----

    #[test]
    fn startup_fresh_only_with_provider_and_key() {
        assert_eq!(startup_choice(false, Some("k")), Startup::FreshSession);
        assert_eq!(startup_choice(false, None), Startup::Onboarding);
        assert_eq!(startup_choice(true, Some("k")), Startup::Onboarding);
        assert_eq!(startup_choice(true, None), Startup::Onboarding);
    }

    #[test]
    fn startup_keyless_presets_go_straight_to_chat() {
        // Local/custom presets need no key.
        assert_eq!(
            startup_choice_for(false, false, None),
            Startup::FreshSession
        );
        assert_eq!(
            startup_choice_for(false, false, Some("k")),
            Startup::FreshSession
        );
        // Keyed presets still require one.
        assert_eq!(startup_choice_for(false, true, None), Startup::Onboarding);
        assert_eq!(
            startup_choice_for(false, true, Some("k")),
            Startup::FreshSession
        );
        // No providers at all is always onboarding.
        assert_eq!(startup_choice_for(true, false, None), Startup::Onboarding);
    }

    // ---- transcript streaming ----

    #[test]
    fn deltas_append_and_done_finalizes() {
        let mut t = Vec::new();
        push_user(&mut t, "hi");
        begin_assistant(&mut t);
        append_delta(&mut t, "Hel");
        append_delta(&mut t, "lo");
        assert_eq!(t.len(), 2);
        assert!(t[1].streaming);
        finalize(&mut t, Some("Hello"));
        assert_eq!(t[1].text, "Hello");
        assert!(!t[1].streaming);
    }

    #[test]
    fn tool_round_splits_assistant_segments() {
        let mut t = Vec::new();
        push_user(&mut t, "search");
        begin_assistant(&mut t);
        append_delta(&mut t, "Let me look.");
        tool_started(&mut t, "web_search", "query: rust", "{\"query\":\"rust\"}");
        assert!(!t[1].streaming);
        assert_eq!(t[1].tool_trace[0].ok, None);
        tool_finished(
            &mut t,
            "web_search",
            "5 results",
            true,
            "[{\"title\":\"a\"}]",
        );
        assert_eq!(t[1].tool_trace[0].ok, Some(true));
        assert_eq!(t[1].tool_trace[0].summary, "5 results");
        assert_eq!(t[1].tool_trace[0].args, "{\"query\":\"rust\"}");
        assert_eq!(t[1].tool_trace[0].result, "[{\"title\":\"a\"}]");
        // Post-tool text opens a fresh segment.
        append_delta(&mut t, "Found it.");
        assert_eq!(t.len(), 3);
        assert!(t[2].streaming);
        finalize(&mut t, Some("Found it."));
        assert_eq!(t[2].text, "Found it.");
        assert!(t.iter().all(|m| !m.streaming));
    }

    #[test]
    fn tool_first_turn_keeps_traces_on_empty_segment() {
        let mut t = Vec::new();
        push_user(&mut t, "read");
        begin_assistant(&mut t);
        tool_started(&mut t, "read_file", "path: a.txt", "{}");
        tool_finished(&mut t, "read_file", "42 bytes", true, "42");
        append_delta(&mut t, "The answer is 42.");
        finalize(&mut t, Some("The answer is 42."));
        assert_eq!(t.len(), 3);
        assert_eq!(t[1].text, "");
        assert_eq!(t[1].tool_trace.len(), 1);
        assert_eq!(t[2].text, "The answer is 42.");
    }

    #[test]
    fn parallel_tool_traces_match_by_name() {
        let mut t = Vec::new();
        begin_assistant(&mut t);
        tool_started(&mut t, "read_file", "path: a", "{\"path\":\"a\"}");
        tool_started(&mut t, "read_file", "path: b", "{\"path\":\"b\"}");
        tool_finished(&mut t, "read_file", "first done", true, "ra");
        tool_finished(&mut t, "read_file", "second done", true, "rb");
        let traces = &t.last().unwrap().tool_trace;
        assert_eq!(traces.len(), 2);
        assert!(traces.iter().all(|tr| tr.ok == Some(true)));
        // Same-name pending traces match most-recent-first (existing rule);
        // args stay attached to the trace they were started with.
        assert!(traces[0].args.contains("\"a\""));
        assert!(traces[1].args.contains("\"b\""));
        assert_eq!(traces[1].result, "ra");
        assert_eq!(traces[0].result, "rb");
    }

    #[test]
    fn finalize_without_text_keeps_partial_answer() {
        let mut t = Vec::new();
        begin_assistant(&mut t);
        append_delta(&mut t, "partial");
        finalize(&mut t, None);
        assert_eq!(t[0].text, "partial");
        assert!(!t[0].streaming);
    }

    #[test]
    fn finalize_empty_text_does_not_clobber_tool_segment() {
        let mut t = Vec::new();
        begin_assistant(&mut t);
        append_delta(&mut t, "round text");
        tool_started(&mut t, "web_search", "q", "{}");
        tool_finished(&mut t, "web_search", "0 results", true, "[]");
        finalize(&mut t, Some(""));
        assert_eq!(t[0].text, "round text");
        assert_eq!(t[0].tool_trace.len(), 1);
    }

    // ---- retry reset (streaming duplication guard) ----

    #[test]
    fn retry_reset_clears_partial_streaming_text() {
        let mut t = Vec::new();
        push_user(&mut t, "hi");
        begin_assistant(&mut t);
        append_delta(&mut t, "partial garbage");
        retry_reset(&mut t);
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].text, "");
        assert!(t[1].tool_trace.is_empty());
        assert!(t[1].streaming, "segment stays open for the retry's deltas");
        // The next attempt's deltas rebuild it from scratch.
        append_delta(&mut t, "fresh");
        append_delta(&mut t, " answer");
        assert_eq!(t[1].text, "fresh answer");
        assert_eq!(t.len(), 2, "no duplicate segment");
    }

    #[test]
    fn retry_reset_keeps_finalized_tool_segments() {
        // Round 1 finished with tools; round 2 failed before any delta.
        // The finalized round-1 segment must keep its text and traces.
        let mut t = Vec::new();
        begin_assistant(&mut t);
        append_delta(&mut t, "round one");
        tool_started(&mut t, "web_search", "q", "{}");
        tool_finished(&mut t, "web_search", "5 results", true, "[]");
        retry_reset(&mut t);
        assert_eq!(t[0].text, "round one");
        assert_eq!(t[0].tool_trace.len(), 1);
        assert!(!t[0].streaming);
    }

    #[test]
    fn retry_reset_clears_traces_on_a_streaming_segment() {
        let mut t = Vec::new();
        begin_assistant(&mut t);
        append_delta(&mut t, "partial");
        // Defensive: even if a trace somehow sits on the streaming segment,
        // the reset clears it so the retry cannot duplicate it.
        t[0].tool_trace.push(ToolTrace {
            name: "web_search".into(),
            summary: "q".into(),
            ok: None,
            args: "{}".into(),
            result: String::new(),
        });
        retry_reset(&mut t);
        assert!(t[0].tool_trace.is_empty());
        assert_eq!(t[0].text, "");
    }

    #[test]
    fn retry_reset_on_empty_or_user_only_transcript_is_a_noop() {
        let mut empty: Vec<UiMessage> = Vec::new();
        retry_reset(&mut empty);
        assert!(empty.is_empty());
        let mut t = Vec::new();
        push_user(&mut t, "hi");
        retry_reset(&mut t);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].text, "hi");
    }

    #[test]
    fn can_send_requires_session_and_idle() {
        let mut state = AppState::new(10);
        assert!(!state.can_send());
        state.session_id = Some(1);
        assert!(state.can_send());
        state.streaming = true;
        assert!(!state.can_send());
    }

    #[test]
    fn last_answer_skips_tool_only_segments() {
        let mut state = AppState::new(10);
        state.transcript.push(msg(Role::User, "q"));
        state.transcript.push(msg(Role::Assistant, "first answer"));
        let mut tool_only = msg(Role::Assistant, "");
        tool_only.tool_trace.push(ToolTrace {
            name: "web_search".into(),
            summary: "5 results".into(),
            ok: Some(true),
            args: "{}".into(),
            result: "[]".into(),
        });
        state.transcript.push(tool_only);
        assert_eq!(state.last_answer(), Some("first answer"));
    }

    // ---- history rebuild ----

    fn row(role: &str, content: &str) -> MessageRow {
        MessageRow {
            id: 1,
            session_id: 1,
            role: role.to_string(),
            content: content.to_string(),
            tool_name: None,
            tool_args: None,
            tool_result: None,
            created_at: 0,
        }
    }

    #[test]
    fn rows_rebuild_segments_and_traces() {
        let mut call = row("assistant", "Looking it up.");
        call.tool_name = Some("tool_calls".into());
        let mut tool = row("tool", "");
        tool.tool_name = Some("web_search".into());
        tool.tool_result = Some(r#"[{"title":"a"},{"title":"b"}]"#.into());
        let rows = vec![
            row("user", "find rust news"),
            call,
            tool,
            row("assistant", "Here you go."),
        ];
        let t = transcript_from_rows(&rows);
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].role, Role::User);
        assert_eq!(t[1].text, "Looking it up.");
        assert_eq!(t[1].tool_trace.len(), 1);
        assert_eq!(t[1].tool_trace[0].summary, "2 results");
        assert_eq!(t[1].tool_trace[0].ok, Some(true));
        assert_eq!(t[2].text, "Here you go.");
        assert!(t.iter().all(|m| !m.streaming));
    }

    #[test]
    fn rows_error_payload_becomes_failed_trace() {
        let mut tool = row("tool", "");
        tool.tool_name = Some("read_file".into());
        tool.tool_result = Some(r#"{"error":"path not allowed"}"#.into());
        let t = transcript_from_rows(&[tool]);
        assert_eq!(t.len(), 1);
        let trace = &t[0].tool_trace[0];
        assert_eq!(trace.ok, Some(false));
        assert!(trace.summary.contains("path not allowed"));
    }

    #[test]
    fn trace_payload_shapes() {
        assert_eq!(trace_from_payload("not json"), (true, "done".into()));
        assert_eq!(
            trace_from_payload(r#"{"results":[1,2,3]}"#),
            (true, "3 results".into())
        );
        assert_eq!(trace_from_payload(r#"{"ok":true}"#), (true, "done".into()));
        let (ok, summary) = trace_from_payload(r#"{"error":"boom"}"#);
        assert!(!ok);
        assert_eq!(summary, "boom");
    }

    fn call_row(id: i64, calls: &[ToolCall]) -> MessageRow {
        let mut row = row("assistant", "");
        row.id = id;
        row.tool_name = Some("tool_calls".into());
        row.tool_args = Some(serde_json::to_string(calls).unwrap());
        row
    }

    fn tool_row(call_id: &str, name: &str, result: &str) -> MessageRow {
        let mut row = row("tool", "");
        row.tool_name = Some(name.into());
        row.tool_args = Some(call_id.into());
        row.tool_result = Some(result.into());
        row
    }

    #[test]
    fn rows_rebuild_trace_args_and_result() {
        let calls = vec![ToolCall {
            id: "c1".into(),
            name: "web_search".into(),
            arguments: r#"{"query":"rust lang"}"#.into(),
        }];
        let rows = vec![
            call_row(10, &calls),
            tool_row("c1", "web_search", r#"[{"title":"a"}]"#),
        ];
        let t = transcript_from_rows(&rows);
        let trace = &t[0].tool_trace[0];
        assert_eq!(trace.name, "web_search");
        assert!(trace.args.contains("\"query\": \"rust lang\""));
        assert!(trace.args.contains('\n'), "pretty-printed");
        assert_eq!(trace.result, r#"[{"title":"a"}]"#);
        assert_eq!(trace.ok, Some(true));
    }

    #[test]
    fn rows_match_parallel_calls_by_id() {
        let calls = vec![
            ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"b.txt"}"#.into(),
            },
        ];
        let rows = vec![
            call_row(10, &calls),
            tool_row("c2", "read_file", "rb"),
            tool_row("c1", "read_file", "ra"),
        ];
        let t = transcript_from_rows(&rows);
        let traces = &t[0].tool_trace;
        assert_eq!(traces.len(), 2);
        assert!(traces[0].args.contains("b.txt"));
        assert_eq!(traces[0].result, "rb");
        assert!(traces[1].args.contains("a.txt"));
        assert_eq!(traces[1].result, "ra");
    }

    #[test]
    fn rows_legacy_single_call_shape_recovers_args() {
        // Legacy: tool_name + JSON-object args on the assistant row; the tool
        // row references the synthetic id `call_<assistant row id>`.
        let mut call = row("assistant", "");
        call.id = 7;
        call.tool_name = Some("read_file".into());
        call.tool_args = Some(r#"{"path":"a.txt"}"#.into());
        let rows = vec![call, tool_row("call_7", "read_file", "42")];
        let t = transcript_from_rows(&rows);
        let trace = &t[0].tool_trace[0];
        assert!(trace.args.contains("\"path\": \"a.txt\""));
        assert_eq!(trace.result, "42");
    }

    #[test]
    fn rows_without_stored_calls_leave_args_empty() {
        // Old history: a tool row with no matching assistant call row.
        let rows = vec![tool_row("cx", "read_file", "42")];
        let t = transcript_from_rows(&rows);
        let trace = &t[0].tool_trace[0];
        assert_eq!(trace.args, "");
        assert_eq!(trace.result, "42");
    }

    #[test]
    fn rows_rebuild_caps_long_results() {
        let long = "x".repeat(crate::agent::TOOL_TRACE_RESULT_CAP + 100);
        let calls = vec![ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }];
        let rows = vec![call_row(10, &calls), tool_row("c1", "read_file", &long)];
        let t = transcript_from_rows(&rows);
        let result = &t[0].tool_trace[0].result;
        assert_eq!(
            result.chars().count(),
            crate::agent::TOOL_TRACE_RESULT_CAP + 1
        );
        assert!(result.ends_with('…'));
    }

    // ---- compaction divider & system notes ----

    #[test]
    fn summary_row_becomes_a_divider_between_old_and_new() {
        let rows = vec![
            row("user", "old question"),
            row("assistant", "old answer"),
            row("summary", "- the briefing"),
            row("user", "new question"),
            row("assistant", "new answer"),
        ];
        let t = transcript_from_rows(&rows);
        assert_eq!(t.len(), 5);
        // Older messages stay visible above the divider.
        assert_eq!(t[0].role, Role::User);
        assert_eq!(t[1].text, "old answer");
        assert_eq!(t[2].role, Role::System);
        assert_eq!(t[2].summary.as_deref(), Some("- the briefing"));
        assert_eq!(t[3].text, "new question");
        assert_eq!(t[4].text, "new answer");
        // The divider is not an answer (Ctrl+C fallback skips it).
        let mut state = AppState::new(10);
        state.transcript = t;
        assert_eq!(state.last_answer(), Some("new answer"));
    }

    #[test]
    fn push_compaction_inserts_before_an_open_streaming_segment() {
        let mut t = Vec::new();
        push_user(&mut t, "hi");
        begin_assistant(&mut t);
        append_delta(&mut t, "partial");
        push_compaction(&mut t, "Compacted conversation.", "- briefing");
        assert_eq!(t.len(), 3);
        assert_eq!(t[1].role, Role::System);
        assert_eq!(t[1].summary.as_deref(), Some("- briefing"));
        assert!(t[2].streaming, "streaming segment stays last");
        // Deltas keep flowing into the open segment after the divider.
        append_delta(&mut t, " more");
        assert_eq!(t[2].text, "partial more");
        assert_eq!(t.len(), 3);
        // With no streaming segment the divider simply appends.
        finalize(&mut t, None);
        push_compaction(&mut t, "again", "- b2");
        assert_eq!(t.len(), 4);
        assert_eq!(t[3].summary.as_deref(), Some("- b2"));
    }

    #[test]
    fn push_note_appends_a_system_entry() {
        let mut t = Vec::new();
        push_note(&mut t, "Nothing to compact.");
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].role, Role::System);
        assert_eq!(t[0].text, "Nothing to compact.");
        assert!(t[0].summary.is_none());
        assert!(!t[0].streaming);
    }
}
