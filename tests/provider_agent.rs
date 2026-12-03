//! End-to-end integration tests over a local mock HTTP server (no network):
//! provider streaming/retries/error mapping, the full agent tool loop, and
//! the headless `--ask` CLI.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{
    sse_reasoning_length, sse_text, sse_text_with_usage, sse_tool_call, MockReply, MockServer,
};
use keyai::agent::{Agent, AgentEvent};
use keyai::config::{Config, ProviderProfile};
use keyai::provider::{build_provider, ChatMessage, ProviderEvent};
use keyai::secret::InMemoryStore;
use keyai::storage::Storage;

fn profile(base_url: String) -> ProviderProfile {
    ProviderProfile {
        preset: "custom".to_string(),
        base_url,
        model: "mock-model".to_string(),
        api_key_env: None,
        ..ProviderProfile::default()
    }
}

fn done_stop() -> ProviderEvent {
    ProviderEvent::Done {
        finish_reason: Some("stop".into()),
    }
}

fn collect_events(
    provider: &dyn keyai::provider::ChatProvider,
    messages: &[ChatMessage],
    tools: &[serde_json::Value],
) -> keyai::Result<Vec<ProviderEvent>> {
    let cancel = Arc::new(AtomicBool::new(false));
    let mut events = Vec::new();
    provider.stream_chat(messages, tools, None, &cancel, &mut |e| events.push(e))?;
    Ok(events)
}

#[test]
fn provider_streams_plain_text_and_sends_correct_request() {
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["Hel", "lo!"]))]);
    let provider = build_provider(&profile(server.base_url()), Some("test-key")).unwrap();
    let events = collect_events(provider.as_ref(), &[ChatMessage::user("hi")], &[]).unwrap();
    assert_eq!(
        events,
        vec![
            ProviderEvent::ContentDelta("Hel".into()),
            ProviderEvent::ContentDelta("lo!".into()),
            done_stop(),
        ]
    );
    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/chat/completions");
    assert_eq!(requests[0].header("authorization"), Some("Bearer test-key"));
    assert_eq!(requests[0].header("accept"), Some("text/event-stream"));
    assert_eq!(requests[0].header("x-title"), Some("KeyAI"));
    let body = requests[0].json_body();
    assert_eq!(body["model"], "mock-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(body.get("tools").is_none());
}

#[test]
fn agent_runs_tool_loop_and_produces_final_text() {
    // Real read_file tool over a temp dir; the mock model calls it, then answers.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("answer.txt"), "42\n").unwrap();
    let args = serde_json::json!({"path": tmp.path().join("answer.txt").display().to_string()})
        .to_string();
    // Split the serialized args into three fragments streamed across chunks.
    let third = args.len() / 3;
    let frags = [&args[..third], &args[third..2 * third], &args[2 * third..]];

    let server = MockServer::start(vec![
        MockReply::sse(sse_tool_call("call_1", "read_file", &frags)),
        MockReply::sse(sse_text(&["The answer is 42."])),
    ]);
    let mut config = Config::default();
    config.tools.web_search.enabled = false;
    config.tools.file_search.roots = vec![tmp.path().display().to_string()];

    let provider = build_provider(&profile(server.base_url()), Some("k")).unwrap();
    let storage = Storage::open_in_memory().unwrap();
    let session = storage.create_session("mock", "mock-model").unwrap();
    let agent = Agent::new(provider, config, storage, Arc::new(InMemoryStore::new())).unwrap();

    let mut events = Vec::new();
    let text = agent
        .run_turn(session, "what is the answer?", &mut |e| events.push(e))
        .unwrap();
    assert_eq!(text, "The answer is 42.");
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolStarted { name, .. } if name == "read_file")));
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::ToolFinished { name, ok: true, .. } if name == "read_file")
    ));
    assert_eq!(
        events.last().unwrap(),
        &AgentEvent::Done {
            full_text: "The answer is 42.".into()
        }
    );

    // Persisted exchange: user, assistant(tool_calls), tool, assistant.
    let rows = agent.storage().load_messages(session).unwrap();
    let roles: Vec<&str> = rows.iter().map(|r| r.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    assert!(rows[2].tool_result.as_deref().unwrap().contains("42"));

    // Two provider requests; the second carries the tool result.
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let second = requests[1].json_body();
    let messages = second["messages"].as_array().unwrap();
    assert!(messages.iter().any(|m| m["role"] == "tool"
        && m["tool_call_id"] == "call_1"
        && m["content"].as_str().unwrap().contains("42")));
    assert!(messages
        .iter()
        .any(|m| m["role"] == "assistant" && m["tool_calls"].is_array()));
    assert!(second["tools"].is_array(), "tools offered on both rounds");
}

#[test]
fn provider_emits_usage_from_stream_end_chunk() {
    let server = MockServer::start(vec![MockReply::sse(sse_text_with_usage(
        &["ok"],
        1234,
        1300,
    ))]);
    let provider = build_provider(&profile(server.base_url()), Some("k")).unwrap();
    let events = collect_events(provider.as_ref(), &[ChatMessage::user("hi")], &[]).unwrap();
    assert_eq!(
        events,
        vec![
            ProviderEvent::ContentDelta("ok".into()),
            done_stop(),
            ProviderEvent::Usage {
                prompt_tokens: 1234,
                total_tokens: 1300
            },
        ]
    );
    let _ = server.finish();
}

#[test]
fn agent_sends_full_history_without_window_or_truncation() {
    // 25 stored turns + a big tool payload: everything must reach the model.
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["ok"]))]);
    let provider = build_provider(&profile(server.base_url()), Some("k")).unwrap();
    let storage = Storage::open_in_memory().unwrap();
    let session = storage.create_session("mock", "mock-model").unwrap();
    for i in 0..25 {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        storage
            .append_message(session, role, &format!("m{i}"), None, None, None)
            .unwrap();
    }
    let calls = vec![keyai::provider::ToolCall {
        id: "c1".into(),
        name: "web_fetch".into(),
        arguments: r#"{"url":"https://example.com"}"#.into(),
    }];
    storage
        .append_message(
            session,
            "assistant",
            "",
            Some("tool_calls"),
            Some(&serde_json::to_string(&calls).unwrap()),
            None,
        )
        .unwrap();
    let long = "x".repeat(20_000);
    storage
        .append_message(
            session,
            "tool",
            "",
            Some("web_fetch"),
            Some("c1"),
            Some(&long),
        )
        .unwrap();
    let mut config = Config::default();
    config.tools.web_search.enabled = false;
    let agent = Agent::new(provider, config, storage, Arc::new(InMemoryStore::new())).unwrap();
    agent.run_turn(session, "next", &mut |_| {}).unwrap();

    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    let messages = requests[0].json_body()["messages"]
        .as_array()
        .unwrap()
        .clone();
    // system + 25 plain + assistant-with-calls + tool + new prompt = 29.
    assert_eq!(messages.len(), 29);
    assert_eq!(messages[1]["content"], "m0");
    let tool = messages.iter().find(|m| m["role"] == "tool").unwrap();
    assert_eq!(tool["content"].as_str().unwrap().len(), 20_000);
}

#[test]
fn provider_maps_401_to_friendly_key_error() {
    let server = MockServer::start(vec![MockReply::json(
        401,
        r#"{"error":{"message":"Invalid API key provided"}}"#,
    )]);
    let provider = build_provider(&profile(server.base_url()), Some("bad")).unwrap();
    let err = collect_events(provider.as_ref(), &[ChatMessage::user("hi")], &[]).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("API key"), "{msg}");
    assert!(msg.contains("Invalid API key provided"), "{msg}");
    assert_eq!(server.finish().len(), 1, "401 must not be retried");
}

#[test]
fn provider_retries_5xx_once_then_succeeds() {
    let server = MockServer::start(vec![
        MockReply::json(503, r#"{"error":"overloaded"}"#),
        MockReply::sse(sse_text(&["back"])),
    ]);
    let provider = build_provider(&profile(server.base_url()), None).unwrap();
    let events = collect_events(provider.as_ref(), &[ChatMessage::user("hi")], &[]).unwrap();
    assert_eq!(
        events,
        vec![ProviderEvent::ContentDelta("back".into()), done_stop()]
    );
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0].header("authorization").is_none(),
        "no key, no header"
    );
}

#[test]
fn provider_retries_network_failure_once() {
    let server = MockServer::start(vec![
        MockReply::dropped(),
        MockReply::sse(sse_text(&["ok"])),
    ]);
    let provider = build_provider(&profile(server.base_url()), None).unwrap();
    let events = collect_events(provider.as_ref(), &[ChatMessage::user("hi")], &[]).unwrap();
    assert_eq!(events.last().unwrap(), &done_stop());
    // The dropped connection is not recorded; only the successful retry is.
    // (Without the retry, collect_events would have returned Err.)
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn provider_falls_back_without_tools_on_tool_related_400() {
    let server = MockServer::start(vec![
        MockReply::json(
            400,
            r#"{"error":{"message":"tools are not supported by this model"}}"#,
        ),
        MockReply::sse(sse_text(&["plain"])),
    ]);
    let provider = build_provider(&profile(server.base_url()), None).unwrap();
    let tools = vec![serde_json::json!({
        "type": "function",
        "function": {"name": "read_file", "description": "d", "parameters": {"type": "object"}}
    })];
    let events = collect_events(provider.as_ref(), &[ChatMessage::user("hi")], &tools).unwrap();
    assert_eq!(events.last().unwrap(), &done_stop());
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].json_body()["tools"].is_array());
    assert!(
        requests[1].json_body().get("tools").is_none(),
        "fallback drops tools"
    );
    assert!(requests[1].json_body().get("tool_choice").is_none());
}

#[test]
fn provider_stops_early_when_cancelled_mid_stream() {
    // 12 deltas at 25ms/line; cancel on the first received delta.
    let deltas: Vec<&str> = vec!["x"; 12];
    let server = MockServer::start(vec![MockReply::slow_sse(
        sse_text(&deltas),
        Duration::from_millis(25),
    )]);
    let provider = build_provider(&profile(server.base_url()), None).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut count = 0usize;
    let flag = cancel.clone();
    provider
        .stream_chat(&[ChatMessage::user("hi")], &[], None, &cancel, &mut |e| {
            if matches!(e, ProviderEvent::ContentDelta(_)) {
                count += 1;
                flag.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();
    assert!(
        (1..12).contains(&count),
        "stopped early after {count} deltas"
    );
    let _ = server.finish();
}

#[test]
fn provider_lists_models() {
    let server = MockServer::start(vec![MockReply::json(
        200,
        r#"{"data":[{"id":"model-a"},{"id":"model-b"}]}"#,
    )]);
    let provider = build_provider(&profile(server.base_url()), Some("k")).unwrap();
    assert_eq!(provider.list_models().unwrap(), vec!["model-a", "model-b"]);
    let requests = server.finish();
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/models");
}

/// Write a config pointing at the mock and run the real binary headlessly.
fn cli_config(dir: &std::path::Path, base_url: &str, extra: &str) -> std::path::PathBuf {
    let path = dir.join("config.toml");
    let text = format!(
        r#"version = 1
active_provider = "mock"
[app]
session_retention_days = 0
[providers.mock]
preset = "custom"
base_url = "{base_url}"
model = "mock-model"
api_key_env = "KEYAI_TEST_MOCK_KEY"
[tools.web_search]
enabled = false
{extra}
"#
    );
    std::fs::write(&path, text).unwrap();
    path
}

fn run_cli(config: &std::path::Path, xdg: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_keyai"))
        .arg("--config")
        .arg(config)
        .args(args)
        .env("XDG_CONFIG_HOME", xdg.join("cfg"))
        .env("XDG_DATA_HOME", xdg.join("data"))
        .env("XDG_STATE_HOME", xdg.join("state"))
        .env("KEYAI_TEST_MOCK_KEY", "test-key")
        .output()
        .expect("run keyai binary")
}

#[test]
fn cli_ask_streams_answer_headlessly() {
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["Hel", "lo"]))]);
    let tmp = tempfile::tempdir().unwrap();
    let config = cli_config(tmp.path(), &server.base_url(), "");
    let out = run_cli(&config, tmp.path(), &["--ask", "say hello"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Hello\n");
    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("authorization"), Some("Bearer test-key"));
}

#[test]
fn cli_ask_with_provider_override_and_tool_status() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("answer.txt"), "42\n").unwrap();
    let args = serde_json::json!({"path": tmp.path().join("answer.txt").display().to_string()})
        .to_string();
    let third = args.len() / 3;
    let server = MockServer::start(vec![
        MockReply::sse(sse_tool_call(
            "c1",
            "read_file",
            &[&args[..third], &args[third..2 * third], &args[2 * third..]],
        )),
        MockReply::sse(sse_text(&["42."])),
    ]);
    // Active provider is unreachable; --provider must override it.
    let config_path = tmp.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"version = 1
active_provider = "wrong"
[app]
session_retention_days = 0
[providers.wrong]
preset = "custom"
base_url = "http://127.0.0.1:1"
model = "nope"
[providers.mock]
preset = "custom"
base_url = "{}"
model = "mock-model"
api_key_env = "KEYAI_TEST_MOCK_KEY"
[tools.web_search]
enabled = false
[tools.file_search]
roots = ["{}"]
"#,
            server.base_url(),
            tmp.path().display()
        ),
    )
    .unwrap();
    let out = run_cli(
        &config_path,
        tmp.path(),
        &["--provider", "mock", "--ask", "read the answer"],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "42.\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("[tool] read_file:"), "{stderr}");
    assert!(stderr.contains("[tool] read_file ok:"), "{stderr}");
    assert_eq!(server.finish().len(), 2);
}

#[test]
fn agent_autocompacts_at_80_percent_with_small_limit() {
    // limit 4000 * 0.8 = 3200; 8 turns of ~2000-char messages exceed it.
    let server = MockServer::start(vec![
        MockReply::sse(sse_text(&["- auto briefing"])),
        MockReply::sse(sse_text(&["ok"])),
    ]);
    let mut profile = profile(server.base_url());
    profile.context_limit = 4000;
    let provider = build_provider(&profile, Some("k")).unwrap();
    let storage = Storage::open_in_memory().unwrap();
    let session = storage.create_session("mock", "mock-model").unwrap();
    for i in 0..8 {
        storage
            .append_message(
                session,
                "user",
                &format!("q{i} {}", "x".repeat(2000)),
                None,
                None,
                None,
            )
            .unwrap();
        storage
            .append_message(
                session,
                "assistant",
                &format!("a{i} {}", "y".repeat(2000)),
                None,
                None,
                None,
            )
            .unwrap();
    }
    let mut config = Config::default();
    config.tools.web_search.enabled = false;
    let agent = Agent::new(provider, config, storage, Arc::new(InMemoryStore::new())).unwrap();
    let mut events = Vec::new();
    let text = agent
        .run_turn(session, "next question", &mut |e| events.push(e))
        .unwrap();
    assert_eq!(text, "ok");
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Compacted { .. })));
    let rows = agent.storage().load_messages(session).unwrap();
    assert_eq!(rows.len(), 19); // 16 seeded + summary + prompt + answer
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let summary_body = requests[0].json_body();
    assert_eq!(summary_body["max_tokens"], 3000);
    assert!(summary_body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("You compress conversations"));
    let turn_messages = requests[1].json_body()["messages"]
        .as_array()
        .unwrap()
        .clone();
    assert!(turn_messages[1]["content"]
        .as_str()
        .unwrap()
        .starts_with("[Conversation summary]"));
    assert!(!turn_messages
        .iter()
        .any(|m| m["content"].as_str().unwrap_or("").contains("q0")));
    assert_eq!(turn_messages.last().unwrap()["content"], "next question");
}

#[test]
fn agent_overflow_error_compacts_and_retries() {
    let server = MockServer::start(vec![
        MockReply::json(
            400,
            r#"{"error":{"message":"This model's maximum context length is 4000 tokens. However, your messages resulted in 9000 tokens."}}"#,
        ),
        MockReply::sse(sse_text(&["- overflow briefing"])),
        MockReply::sse(sse_text(&["ok"])),
    ]);
    let mut profile = profile(server.base_url());
    profile.context_limit = 4000;
    let provider = build_provider(&profile, Some("k")).unwrap();
    let storage = Storage::open_in_memory().unwrap();
    let session = storage.create_session("mock", "mock-model").unwrap();
    for i in 0..4 {
        storage
            .append_message(
                session,
                "user",
                &format!("q{i} {}", "x".repeat(2000)),
                None,
                None,
                None,
            )
            .unwrap();
        storage
            .append_message(
                session,
                "assistant",
                &format!("a{i} {}", "y".repeat(2000)),
                None,
                None,
                None,
            )
            .unwrap();
    }
    let mut config = Config::default();
    config.tools.web_search.enabled = false;
    config.app.autocompact = false; // isolate the overflow path
    let agent = Agent::new(provider, config, storage, Arc::new(InMemoryStore::new())).unwrap();
    let mut events = Vec::new();
    let text = agent
        .run_turn(session, "next", &mut |e| events.push(e))
        .unwrap();
    assert_eq!(text, "ok");
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Compacted { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Retry { attempt: 1, .. })));
    let requests = server.finish();
    assert_eq!(requests.len(), 3); // rejected turn, summary call, compacted retry
    let retry_messages = requests[2].json_body()["messages"]
        .as_array()
        .unwrap()
        .clone();
    assert!(retry_messages[1]["content"]
        .as_str()
        .unwrap()
        .starts_with("[Conversation summary]"));
    assert!(!retry_messages
        .iter()
        .any(|m| m["content"].as_str().unwrap_or("").contains("q0")));
}

/// Headless compaction over a persistent file DB: `/compact` targets the
/// most recent session, `--continue` chains turns, and a tiny context limit
/// makes autocompact fire on a later turn.
#[test]
fn cli_compact_and_continue_headlessly() {
    let server = MockServer::start(vec![
        MockReply::sse(sse_text(&["answer zero"])),
        MockReply::sse(sse_text(&["answer one"])),
        MockReply::sse(sse_text(&["answer two"])),
        MockReply::sse(sse_text(&["- briefing one"])),
        MockReply::sse(sse_text(&["- briefing two"])),
        MockReply::sse(sse_text(&["answer three"])),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"version = 1
active_provider = "mock"
[app]
session_retention_days = 30
[providers.mock]
preset = "custom"
base_url = "{}"
model = "mock-model"
context_limit = 40
api_key_env = "KEYAI_TEST_MOCK_KEY"
[tools.web_search]
enabled = false
"#,
            server.base_url()
        ),
    )
    .unwrap();
    let run = |args: &[&str]| run_cli(&config_path, tmp.path(), args);

    // No previous session: a friendly note, no provider call.
    let out = run(&["--ask", "/compact"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Nothing to compact"));

    // Three chained turns (autocompact checks are no-ops: too few turns).
    for (prompt, answer) in [
        ("question zero", "answer zero"),
        ("question one", "answer one"),
        ("question two", "answer two"),
    ] {
        let out = run(&["--ask", prompt, "--continue"]);
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{answer}\n"));
    }

    // Manual /compact with focus: folds the oldest turn, prints the note.
    let out = run(&["--ask", "/compact keep facts"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Compacted conversation — summarized 2 earlier messages"),
        "{stdout}"
    );

    // Next turn: recorded usage is gone (new process), the estimate exceeds
    // 80% of the tiny limit -> autocompact fires, then the answer streams.
    let out = run(&["--ask", "question three", "--continue"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "answer three\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[compact] summarized 3 earlier messages"),
        "{stderr}"
    );

    let requests = server.finish();
    assert_eq!(requests.len(), 6);
    // The manual summarizer got the focus instructions.
    assert!(requests[3].json_body()["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("Emphasize: keep facts"));
    // The final turn carries only the latest summary + kept tail.
    let last = requests[5].json_body()["messages"]
        .as_array()
        .unwrap()
        .clone();
    assert!(last[1]["content"]
        .as_str()
        .unwrap()
        .contains("- briefing two"));
    assert!(!last.iter().any(|m| m["content"]
        .as_str()
        .unwrap_or("")
        .contains("question zero")));
}

#[test]
fn cli_ask_reports_provider_errors_nonzero() {
    let server = MockServer::start(vec![MockReply::json(
        401,
        r#"{"error":{"message":"nope"}}"#,
    )]);
    let tmp = tempfile::tempdir().unwrap();
    let config = cli_config(tmp.path(), &server.base_url(), "");
    let out = run_cli(&config, tmp.path(), &["--ask", "hi"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("keyai:") && stderr.contains("API key"),
        "{stderr}"
    );
    let _ = server.finish();
}

#[test]
fn agent_retries_length_empty_round_with_doubled_budget() {
    // The reasoning-model failure shape: thinking deltas, finish=length,
    // zero content. The agent must retry with a doubled max_tokens and
    // return the second attempt's answer.
    let server = MockServer::start(vec![
        MockReply::sse(sse_reasoning_length(&["thinking ", "hard"])),
        MockReply::sse(sse_text(&["full answer"])),
    ]);
    let provider = build_provider(&profile(server.base_url()), Some("k")).unwrap();
    let storage = Storage::open_in_memory().unwrap();
    let session = storage.create_session("mock", "mock-model").unwrap();
    let mut config = Config::default();
    config.tools.web_search.enabled = false;
    let agent = Agent::new(provider, config, storage, Arc::new(InMemoryStore::new())).unwrap();

    let mut events = Vec::new();
    let text = agent
        .run_turn(session, "explain transformers", &mut |e| events.push(e))
        .unwrap();
    assert_eq!(text, "full answer");
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Retry { attempt: 1, .. })));
    // Reasoning never leaks into the answer stream.
    assert!(!events
        .iter()
        .any(|e| matches!(e, AgentEvent::AssistantDelta(d) if d.contains("thinking"))));

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].json_body()["max_tokens"], 8192);
    assert_eq!(
        requests[1].json_body()["max_tokens"],
        16384,
        "the retry doubles the token budget"
    );
}

#[test]
fn cli_ask_retries_transient_network_failure() {
    // Two dropped connections exhaust the provider-internal single retry;
    // the agent-level loop must recover on its second attempt.
    let server = MockServer::start(vec![
        MockReply::dropped(),
        MockReply::dropped(),
        MockReply::sse(sse_text(&["ok"])),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let config = cli_config(tmp.path(), &server.base_url(), "");
    let out = run_cli(&config, tmp.path(), &["--ask", "hi"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("[retry]"), "{stderr}");
    // Dropped connections are not recorded; only the successful request is.
    assert_eq!(server.finish().len(), 1);
}
