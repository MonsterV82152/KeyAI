//! End-to-end tests for the GUI agent worker (M4): the request/event protocol,
//! streaming bridge, tool rounds, cancellation, and session management —
//! driven against the std-only mock provider server, no window required.

mod common;

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use common::{sse_text, sse_tool_call, MockReply, MockServer};
use keyai::app::worker::{self, WorkerEvent, WorkerRequest, WorkerSpec};
use keyai::config::{Config, ProviderProfile};

fn spec(base_url: &str, config: Config) -> WorkerSpec {
    WorkerSpec {
        config,
        provider_id: "mock".to_string(),
        profile: ProviderProfile {
            preset: "custom".to_string(),
            base_url: format!("{base_url}/v1"),
            model: "mock-model".to_string(),
            ..ProviderProfile::default()
        },
        api_key: Some("test-key".to_string()),
        db_path: None, // in-memory storage
    }
}

fn quiet_tools() -> Config {
    let mut config = Config::default();
    config.tools.web_search.enabled = false;
    config.tools.web_fetch.enabled = false;
    config.tools.file_search.enabled = false;
    config
}

fn recv(rx: &Receiver<WorkerEvent>) -> WorkerEvent {
    rx.recv_timeout(Duration::from_secs(10))
        .expect("worker should emit an event within 10s")
}

/// Drain until an event matches, ignoring the rest (with a deadline).
fn wait_for(rx: &Receiver<WorkerEvent>, mut pred: impl FnMut(&WorkerEvent) -> bool) -> WorkerEvent {
    loop {
        let event = recv(rx);
        if pred(&event) {
            return event;
        }
    }
}

fn spawn(
    spec: WorkerSpec,
) -> (
    std::sync::mpsc::Sender<WorkerRequest>,
    Receiver<WorkerEvent>,
    std::thread::JoinHandle<()>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = worker::spawn(spec, tx, eframe::egui::Context::default()).unwrap();
    (worker.tx, rx, worker.handle)
}

#[test]
fn cold_start_creates_session_and_streams_a_turn() {
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["Hel", "lo", " world"]))]);
    let (tx, rx, handle) = spawn(spec(&server.base_url(), quiet_tools()));

    // Ready carries the cancel handle; cold start creates a fresh session.
    let cancel = match recv(&rx) {
        WorkerEvent::Ready { cancel } => cancel,
        other => panic!("expected Ready, got {other:?}"),
    };
    let session_id = match recv(&rx) {
        WorkerEvent::SessionCreated { session_id } => session_id,
        other => panic!("expected SessionCreated, got {other:?}"),
    };

    tx.send(WorkerRequest::RunTurn {
        turn: 1,
        session_id,
        prompt: "say hello".to_string(),
    })
    .unwrap();
    let mut text = String::new();
    loop {
        match recv(&rx) {
            WorkerEvent::Agent {
                turn,
                event: keyai::AgentEvent::AssistantDelta(delta),
            } => {
                assert_eq!(turn, 1);
                text.push_str(&delta);
            }
            WorkerEvent::Agent {
                event: keyai::AgentEvent::Done { full_text },
                ..
            } => {
                assert_eq!(full_text, "Hello world");
            }
            WorkerEvent::TurnEnded { turn, error } => {
                assert_eq!(turn, 1);
                assert!(error.is_none(), "turn failed: {error:?}");
                break;
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert_eq!(text, "Hello world");

    // History: the session is titled from the first prompt.
    tx.send(WorkerRequest::ListSessions).unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionsListed(_))) {
        WorkerEvent::SessionsListed(rows) => {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].title.as_deref(), Some("say hello"));
            assert_eq!(rows[0].model, "mock-model");
        }
        _ => unreachable!(),
    }

    // Load it back: user + assistant rows.
    tx.send(WorkerRequest::LoadSession { session_id }).unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionLoaded { .. })) {
        WorkerEvent::SessionLoaded {
            session_id: loaded,
            rows,
        } => {
            assert_eq!(loaded, session_id);
            let roles: Vec<&str> = rows.iter().map(|r| r.role.as_str()).collect();
            assert_eq!(roles, vec!["user", "assistant"]);
            assert_eq!(rows[1].content, "Hello world");
        }
        _ => unreachable!(),
    }

    // Ctrl+N equivalent: a fresh session with a different id.
    tx.send(WorkerRequest::NewSession).unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionCreated { .. })) {
        WorkerEvent::SessionCreated { session_id: fresh } => assert_ne!(fresh, session_id),
        _ => unreachable!(),
    }

    // Delete + clear-all keep the list consistent.
    tx.send(WorkerRequest::DeleteSession { session_id })
        .unwrap();
    wait_for(&rx, |e| matches!(e, WorkerEvent::SessionDeleted(_)));
    tx.send(WorkerRequest::ClearAll).unwrap();
    wait_for(&rx, |e| matches!(e, WorkerEvent::AllCleared));
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionsListed(_))) {
        WorkerEvent::SessionsListed(rows) => assert!(rows.is_empty()),
        _ => unreachable!(),
    }

    tx.send(WorkerRequest::Shutdown).unwrap();
    assert!(matches!(recv(&rx), WorkerEvent::Stopped));
    handle.join().unwrap();
    drop(cancel);
    server.finish();
}

#[test]
fn tool_round_emits_started_and_finished() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("answer.txt"), "42\n").unwrap();
    let mut config = quiet_tools();
    config.tools.file_search.enabled = true;
    config.tools.file_search.roots = vec![tmp.path().display().to_string()];

    let args = format!("{{\"path\":\"{}/answer.txt\"}}", tmp.path().display());
    // Fragmented arguments exercise the SSE accumulation path.
    let split = args.len() / 2;
    let server = MockServer::start(vec![
        MockReply::sse(sse_tool_call(
            "c1",
            "read_file",
            &[&args[..split], &args[split..]],
        )),
        MockReply::sse(sse_text(&["The answer is 42."])),
    ]);
    let (tx, rx, handle) = spawn(spec(&server.base_url(), config));
    let session_id = match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionCreated { .. })) {
        WorkerEvent::SessionCreated { session_id } => session_id,
        _ => unreachable!(),
    };

    tx.send(WorkerRequest::RunTurn {
        turn: 7,
        session_id,
        prompt: "read the answer".to_string(),
    })
    .unwrap();
    let mut started = false;
    let mut finished_ok = false;
    let mut trace_args = String::new();
    let mut trace_result = String::new();
    loop {
        match recv(&rx) {
            WorkerEvent::Agent {
                turn,
                event: keyai::AgentEvent::ToolStarted { name, args, .. },
            } => {
                assert_eq!(turn, 7);
                assert_eq!(name, "read_file");
                trace_args = args;
                started = true;
            }
            WorkerEvent::Agent {
                event:
                    keyai::AgentEvent::ToolFinished {
                        name, ok, result, ..
                    },
                ..
            } => {
                assert_eq!(name, "read_file");
                trace_result = result;
                finished_ok = ok;
            }
            WorkerEvent::TurnEnded { error, .. } => {
                assert!(error.is_none(), "turn failed: {error:?}");
                break;
            }
            _ => {}
        }
    }
    assert!(started && finished_ok);
    // Expandable-trace data crosses the bridge: pretty args + tool output.
    assert!(trace_args.contains("\"path\""));
    assert!(trace_args.contains('\n'));
    assert!(trace_result.contains("42"));
    tx.send(WorkerRequest::Shutdown).unwrap();
    handle.join().unwrap();
    server.finish();
}

#[test]
fn retry_event_is_forwarded_and_turn_recovers() {
    // Two dropped connections exhaust the provider-internal retry; the
    // agent-level loop emits Retry and recovers on its second attempt.
    let server = MockServer::start(vec![
        MockReply::dropped(),
        MockReply::dropped(),
        MockReply::sse(sse_text(&["ok"])),
    ]);
    let (tx, rx, handle) = spawn(spec(&server.base_url(), quiet_tools()));
    let session_id = match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionCreated { .. })) {
        WorkerEvent::SessionCreated { session_id } => session_id,
        _ => unreachable!(),
    };

    tx.send(WorkerRequest::RunTurn {
        turn: 3,
        session_id,
        prompt: "hi".to_string(),
    })
    .unwrap();
    match wait_for(&rx, |e| {
        matches!(
            e,
            WorkerEvent::Agent {
                event: keyai::AgentEvent::Retry { .. },
                ..
            }
        )
    }) {
        WorkerEvent::Agent {
            turn,
            event: keyai::AgentEvent::Retry { attempt, reason },
        } => {
            assert_eq!(turn, 3);
            assert_eq!(attempt, 1);
            assert!(!reason.is_empty());
        }
        _ => unreachable!(),
    }
    // The retry's deltas rebuild the answer and the turn ends clean.
    let mut text = String::new();
    loop {
        match recv(&rx) {
            WorkerEvent::Agent {
                event: keyai::AgentEvent::AssistantDelta(delta),
                ..
            } => text.push_str(&delta),
            WorkerEvent::TurnEnded { error, .. } => {
                assert!(error.is_none(), "turn failed: {error:?}");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(text, "ok");
    tx.send(WorkerRequest::Shutdown).unwrap();
    handle.join().unwrap();
    server.finish();
}

#[test]
fn cancel_stops_the_turn_and_the_next_turn_runs_clean() {
    // A slow stream so cancellation lands mid-flight.
    let long = vec!["x"; 40];
    let server = MockServer::start(vec![
        MockReply::slow_sse(sse_text(&long), Duration::from_millis(30)),
        MockReply::sse(sse_text(&["ok"])),
    ]);
    let (tx, rx, handle) = spawn(spec(&server.base_url(), quiet_tools()));
    let cancel = match recv(&rx) {
        WorkerEvent::Ready { cancel } => cancel,
        other => panic!("expected Ready, got {other:?}"),
    };
    let session_id = match recv(&rx) {
        WorkerEvent::SessionCreated { session_id } => session_id,
        other => panic!("expected SessionCreated, got {other:?}"),
    };

    tx.send(WorkerRequest::RunTurn {
        turn: 1,
        session_id,
        prompt: "slow".to_string(),
    })
    .unwrap();
    // Cancel after the first delta arrives.
    wait_for(&rx, |e| {
        matches!(
            e,
            WorkerEvent::Agent {
                event: keyai::AgentEvent::AssistantDelta(_),
                ..
            }
        )
    });
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    match wait_for(&rx, |e| matches!(e, WorkerEvent::TurnEnded { .. })) {
        WorkerEvent::TurnEnded { error, .. } => {
            assert!(error.unwrap().contains("cancelled"));
        }
        _ => unreachable!(),
    }

    // The worker resets the flag at the next turn start: no stale cancel.
    tx.send(WorkerRequest::RunTurn {
        turn: 2,
        session_id,
        prompt: "fast".to_string(),
    })
    .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::TurnEnded { turn: 2, .. })) {
        WorkerEvent::TurnEnded { error, .. } => assert!(error.is_none(), "{error:?}"),
        _ => unreachable!(),
    }

    tx.send(WorkerRequest::Shutdown).unwrap();
    handle.join().unwrap();
    server.finish();
}

#[test]
fn compact_request_bridges_divider_and_keeps_history() {
    // Tiny context limit so three short turns already overflow the keep
    // budget; the manual Compact request folds the oldest turn away.
    let server = MockServer::start(vec![
        MockReply::sse(sse_text(&["one"])),
        MockReply::sse(sse_text(&["two"])),
        MockReply::sse(sse_text(&["three"])),
        MockReply::sse(sse_text(&["- worker briefing"])),
    ]);
    let mut config = quiet_tools();
    config.app.autocompact = false; // manual path under test
    let mut spec = spec(&server.base_url(), config);
    spec.profile.context_limit = 12; // keep budget 3 tokens: oldest turn folds
    let (tx, rx, handle) = spawn(spec);
    let session_id = match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionCreated { .. })) {
        WorkerEvent::SessionCreated { session_id } => session_id,
        _ => unreachable!(),
    };
    for (turn, prompt) in [(1, "q0"), (2, "q1"), (3, "q2")] {
        tx.send(WorkerRequest::RunTurn {
            turn,
            session_id,
            prompt: prompt.to_string(),
        })
        .unwrap();
        wait_for(
            &rx,
            |e| matches!(e, WorkerEvent::TurnEnded { turn: t, .. } if *t == turn),
        );
    }
    tx.send(WorkerRequest::Compact {
        turn: 4,
        session_id,
        focus: Some("keep facts".to_string()),
    })
    .unwrap();
    match wait_for(&rx, |e| {
        matches!(
            e,
            WorkerEvent::Agent {
                event: keyai::AgentEvent::Compacted { .. },
                ..
            }
        )
    }) {
        WorkerEvent::Agent {
            turn,
            event:
                keyai::AgentEvent::Compacted {
                    messages_summarized,
                    summary,
                    ..
                },
        } => {
            assert_eq!(turn, 4);
            assert_eq!(messages_summarized, 2); // the oldest turn
            assert_eq!(summary, "- worker briefing");
        }
        _ => unreachable!(),
    }
    match wait_for(&rx, |e| matches!(e, WorkerEvent::TurnEnded { turn: 4, .. })) {
        WorkerEvent::TurnEnded { error, .. } => assert!(error.is_none(), "{error:?}"),
        _ => unreachable!(),
    }
    // History keeps every row plus the summary; the summarizer saw the focus.
    tx.send(WorkerRequest::LoadSession { session_id }).unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionLoaded { .. })) {
        WorkerEvent::SessionLoaded { rows, .. } => {
            assert_eq!(rows.len(), 7);
            assert_eq!(rows.last().unwrap().role, "summary");
            assert_eq!(rows[0].content, "q0");
        }
        _ => unreachable!(),
    }
    let requests = server.finish();
    assert_eq!(requests.len(), 4);
    let summary_body = requests[3].json_body();
    assert_eq!(summary_body["max_tokens"], 3000);
    assert!(summary_body.get("tools").is_none());
    let messages = summary_body["messages"].as_array().unwrap();
    assert!(messages[0]["content"]
        .as_str()
        .unwrap()
        .contains("You compress conversations"));
    assert!(messages[1]["content"]
        .as_str()
        .unwrap()
        .contains("Emphasize: keep facts"));
    tx.send(WorkerRequest::Shutdown).unwrap();
    handle.join().unwrap();
}

#[test]
fn compact_with_nothing_to_fold_emits_a_note() {
    let server = MockServer::start(vec![]);
    let (tx, rx, handle) = spawn(spec(&server.base_url(), quiet_tools()));
    let session_id = match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionCreated { .. })) {
        WorkerEvent::SessionCreated { session_id } => session_id,
        _ => unreachable!(),
    };
    tx.send(WorkerRequest::Compact {
        turn: 1,
        session_id,
        focus: None,
    })
    .unwrap();
    match wait_for(&rx, |e| {
        matches!(
            e,
            WorkerEvent::Agent {
                event: keyai::AgentEvent::Note(_),
                ..
            }
        )
    }) {
        WorkerEvent::Agent {
            event: keyai::AgentEvent::Note(text),
            ..
        } => assert!(text.contains("Nothing to compact"), "{text}"),
        _ => unreachable!(),
    }
    match wait_for(&rx, |e| matches!(e, WorkerEvent::TurnEnded { .. })) {
        WorkerEvent::TurnEnded { error, .. } => assert!(error.is_none(), "{error:?}"),
        _ => unreachable!(),
    }
    assert!(server.finish().is_empty(), "no provider call");
    tx.send(WorkerRequest::Shutdown).unwrap();
    handle.join().unwrap();
}

#[test]
fn storage_failure_is_reported_not_panicked() {
    let mut spec = spec("http://127.0.0.1:1/v1", quiet_tools());
    // A directory where the db file should be: open() must fail gracefully.
    let tmp = tempfile::tempdir().unwrap();
    spec.db_path = Some(tmp.path().to_path_buf());
    let (tx, rx, handle) = spawn(spec);
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(WorkerEvent::Failed(msg)) => assert!(msg.contains("storage")),
        Ok(other) => panic!("expected Failed, got {other:?}"),
        Err(RecvTimeoutError::Timeout) => panic!("worker should report failure"),
        Err(RecvTimeoutError::Disconnected) => panic!("worker died without reporting"),
    }
    // The thread exits after a fatal startup error.
    handle.join().unwrap();
    drop(tx);
}
