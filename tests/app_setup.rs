//! M5 integration tests: the extended worker protocol (reconfigure in place,
//! model listing, keyring lifecycle via an injected InMemoryStore) and a
//! headless UI smoke that renders every view and drives the full BYOP
//! pipeline — onboarding → config fallback save → chat turn → settings save
//! — without a window and without touching the live keyring.

mod common;

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::{sse_text, MockReply, MockServer};
use eframe::egui;
use keyai::app::onboarding::Step;
use keyai::app::settings::Tab;
use keyai::app::setup::KeySource;
use keyai::app::worker::{self, WorkerEvent, WorkerRequest, WorkerSpec};
use keyai::app::{chat, history, onboarding, settings, KeyAiApp, View};
use keyai::config::{Config, ProviderProfile};
use keyai::secret::{InMemoryStore, SecretStore};

// ---- helpers ----

fn quiet_config(base_url: &str, model: &str) -> Config {
    let mut config = Config::default();
    config.tools.web_search.enabled = false;
    config.tools.web_fetch.enabled = false;
    config.tools.file_search.enabled = false;
    config.tools.read_file.enabled = false;
    // In-memory by default so tests never touch the real user database;
    // file-backed tests override both retention and db_path together.
    config.app.session_retention_days = 0;
    config.providers.clear();
    config.providers.insert(
        "mock".to_string(),
        ProviderProfile {
            preset: "custom".to_string(),
            base_url: format!("{base_url}/v1"),
            model: model.to_string(),
            ..ProviderProfile::default()
        },
    );
    config.active_provider = "mock".to_string();
    config
}

fn spec(config: &Config, db_path: Option<PathBuf>) -> WorkerSpec {
    WorkerSpec {
        config: config.clone(),
        provider_id: "mock".to_string(),
        profile: config.providers["mock"].clone(),
        api_key: Some("test-key".to_string()),
        db_path,
    }
}

fn recv(rx: &Receiver<WorkerEvent>) -> WorkerEvent {
    rx.recv_timeout(Duration::from_secs(10))
        .expect("worker should emit an event within 10s")
}

fn wait_for(rx: &Receiver<WorkerEvent>, mut pred: impl FnMut(&WorkerEvent) -> bool) -> WorkerEvent {
    loop {
        let event = recv(rx);
        if pred(&event) {
            return event;
        }
    }
}

fn session_id(rx: &Receiver<WorkerEvent>) -> i64 {
    match wait_for(rx, |e| matches!(e, WorkerEvent::SessionCreated { .. })) {
        WorkerEvent::SessionCreated { session_id } => session_id,
        _ => unreachable!(),
    }
}

fn run_turn(
    tx: &Sender<WorkerRequest>,
    rx: &Receiver<WorkerEvent>,
    turn: u64,
    sid: i64,
    prompt: &str,
) {
    tx.send(WorkerRequest::RunTurn {
        turn,
        session_id: sid,
        prompt: prompt.to_string(),
    })
    .unwrap();
    match wait_for(
        rx,
        |e| matches!(e, WorkerEvent::TurnEnded { turn: t, .. } if *t == turn),
    ) {
        WorkerEvent::TurnEnded { error, .. } => assert!(error.is_none(), "turn failed: {error:?}"),
        _ => unreachable!(),
    }
}

fn spawn_worker(
    spec: WorkerSpec,
    store: Arc<InMemoryStore>,
) -> (Sender<WorkerRequest>, Receiver<WorkerEvent>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let w = worker::spawn_with_store(spec, tx, egui::Context::default(), store).unwrap();
    (w.tx, rx, w.handle)
}

fn spawn_setup(
    config: Config,
    db_path: Option<PathBuf>,
    store: Arc<InMemoryStore>,
) -> (Sender<WorkerRequest>, Receiver<WorkerEvent>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let w = worker::spawn_setup_with_store(config, db_path, tx, egui::Context::default(), store)
        .unwrap();
    (w.tx, rx, w.handle)
}

fn shutdown(tx: &Sender<WorkerRequest>, rx: &Receiver<WorkerEvent>, handle: JoinHandle<()>) {
    tx.send(WorkerRequest::Shutdown).unwrap();
    assert!(matches!(recv(rx), WorkerEvent::Stopped));
    handle.join().unwrap();
}

// ---- worker: reconfigure in place ----

#[test]
fn reconfigure_keeps_file_session_and_switches_model() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("keyai.db");
    let server = MockServer::start(vec![
        MockReply::sse(sse_text(&["one"])),
        MockReply::sse(sse_text(&["two"])),
    ]);
    let mut config = quiet_config(&server.base_url(), "mock-model");
    config.app.session_retention_days = 30; // file-backed, matches db_path
    let (tx, rx, handle) = spawn_worker(spec(&config, Some(db)), Arc::new(InMemoryStore::new()));
    wait_for(&rx, |e| matches!(e, WorkerEvent::Ready { .. }));
    let sid = session_id(&rx);
    run_turn(&tx, &rx, 1, sid, "first");

    let mut config2 = config.clone();
    config2.providers.get_mut("mock").unwrap().model = "mock-model-2".to_string();
    tx.send(WorkerRequest::Reconfigure {
        config: config2,
        provider_id: "mock".to_string(),
        fresh_session: false,
    })
    .unwrap();
    // Same file storage: the session id is kept (no SessionCreated).
    let mut saw_new_session = false;
    loop {
        match recv(&rx) {
            WorkerEvent::Ready { .. } => {}
            WorkerEvent::SessionCreated { .. } => saw_new_session = true,
            WorkerEvent::Reconfigured { provider_id, model } => {
                assert_eq!(provider_id, "mock");
                assert_eq!(model, "mock-model-2");
                break;
            }
            WorkerEvent::Failed(msg) => panic!("reconfigure failed: {msg}"),
            _ => {}
        }
    }
    assert!(!saw_new_session, "settings save must not wipe the session");

    tx.send(WorkerRequest::LoadSession { session_id: sid })
        .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionLoaded { .. })) {
        WorkerEvent::SessionLoaded { rows, .. } => {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].content, "one");
        }
        _ => unreachable!(),
    }

    // The next turn uses the new model.
    run_turn(&tx, &rx, 2, sid, "second");
    shutdown(&tx, &rx, handle);
    let requests = server.finish();
    assert_eq!(requests[1].json_body()["model"], "mock-model-2");
}

#[test]
fn reconfigure_migrates_in_memory_session() {
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["kept"]))]);
    let config = quiet_config(&server.base_url(), "mock-model");
    let (tx, rx, handle) = spawn_worker(spec(&config, None), Arc::new(InMemoryStore::new()));
    wait_for(&rx, |e| matches!(e, WorkerEvent::Ready { .. }));
    let sid = session_id(&rx);
    run_turn(&tx, &rx, 1, sid, "remember this");

    tx.send(WorkerRequest::Reconfigure {
        config: config.clone(),
        provider_id: "mock".to_string(),
        fresh_session: false,
    })
    .unwrap();
    // In-memory storage cannot be reopened: the session is migrated to a
    // new storage instance (ids may coincide) and announced via SessionCreated.
    let sid2 = session_id(&rx);
    wait_for(&rx, |e| matches!(e, WorkerEvent::Reconfigured { .. }));
    tx.send(WorkerRequest::LoadSession { session_id: sid2 })
        .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionLoaded { .. })) {
        WorkerEvent::SessionLoaded { rows, .. } => {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].content, "remember this");
            assert_eq!(rows[1].content, "kept");
        }
        _ => unreachable!(),
    }
    shutdown(&tx, &rx, handle);
    server.finish();
}

#[test]
fn reconfigure_fresh_session_starts_empty() {
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["old"]))]);
    let config = quiet_config(&server.base_url(), "mock-model");
    let (tx, rx, handle) = spawn_worker(spec(&config, None), Arc::new(InMemoryStore::new()));
    wait_for(&rx, |e| matches!(e, WorkerEvent::Ready { .. }));
    let sid = session_id(&rx);
    run_turn(&tx, &rx, 1, sid, "old conversation");

    tx.send(WorkerRequest::Reconfigure {
        config: config.clone(),
        provider_id: "mock".to_string(),
        fresh_session: true,
    })
    .unwrap();
    let sid2 = session_id(&rx);
    wait_for(&rx, |e| matches!(e, WorkerEvent::Reconfigured { .. }));
    tx.send(WorkerRequest::LoadSession { session_id: sid2 })
        .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionLoaded { .. })) {
        WorkerEvent::SessionLoaded { rows, .. } => assert!(rows.is_empty()),
        _ => unreachable!(),
    }
    shutdown(&tx, &rx, handle);
    server.finish();
}

#[test]
fn reconfigure_retention_zero_migrates_to_memory() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("keyai.db");
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["persisted"]))]);
    let mut config = quiet_config(&server.base_url(), "mock-model");
    config.app.session_retention_days = 30; // file-backed, matches db_path
    let (tx, rx, handle) = spawn_worker(spec(&config, Some(db)), Arc::new(InMemoryStore::new()));
    wait_for(&rx, |e| matches!(e, WorkerEvent::Ready { .. }));
    let sid = session_id(&rx);
    run_turn(&tx, &rx, 1, sid, "carry me over");

    let mut config2 = config.clone();
    config2.app.session_retention_days = 0;
    tx.send(WorkerRequest::Reconfigure {
        config: config2,
        provider_id: "mock".to_string(),
        fresh_session: false,
    })
    .unwrap();
    let sid2 = session_id(&rx);
    wait_for(&rx, |e| matches!(e, WorkerEvent::Reconfigured { .. }));
    tx.send(WorkerRequest::LoadSession { session_id: sid2 })
        .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::SessionLoaded { .. })) {
        WorkerEvent::SessionLoaded { rows, .. } => {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].content, "persisted");
        }
        _ => unreachable!(),
    }
    shutdown(&tx, &rx, handle);
    server.finish();
}

#[test]
fn reconfigure_failure_keeps_old_agent() {
    let server = MockServer::start(vec![
        MockReply::sse(sse_text(&["before"])),
        MockReply::sse(sse_text(&["after"])),
    ]);
    let config = quiet_config(&server.base_url(), "mock-model");
    let (tx, rx, handle) = spawn_worker(spec(&config, None), Arc::new(InMemoryStore::new()));
    wait_for(&rx, |e| matches!(e, WorkerEvent::Ready { .. }));
    let sid = session_id(&rx);
    run_turn(&tx, &rx, 1, sid, "before");

    tx.send(WorkerRequest::Reconfigure {
        config: config.clone(),
        provider_id: "nope".to_string(),
        fresh_session: false,
    })
    .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::Failed(_))) {
        WorkerEvent::Failed(msg) => assert!(msg.contains("not present")),
        _ => unreachable!(),
    }
    // The old agent still serves turns.
    run_turn(&tx, &rx, 2, sid, "after");
    shutdown(&tx, &rx, handle);
    server.finish();
}

// ---- worker: model listing ----

#[test]
fn list_models_reports_ok_and_errors_with_token() {
    let server = MockServer::start(vec![
        MockReply::json(200, r#"{"data":[{"id":"mock-a"},{"id":"mock-b"}]}"#),
        MockReply::json(401, r#"{"error":{"message":"bad key"}}"#),
    ]);
    let config = quiet_config(&server.base_url(), "");
    let (tx, rx, handle) = spawn_setup(config.clone(), None, Arc::new(InMemoryStore::new()));
    // Empty model: the worker substitutes a placeholder for listing.
    tx.send(WorkerRequest::ListModels {
        token: 42,
        provider_id: "mock".to_string(),
        profile: config.providers["mock"].clone(),
        api_key: Some("k".to_string()),
    })
    .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::ModelsResult { .. })) {
        WorkerEvent::ModelsResult { token, result } => {
            assert_eq!(token, 42);
            assert_eq!(result.unwrap(), vec!["mock-a", "mock-b"]);
        }
        _ => unreachable!(),
    }
    tx.send(WorkerRequest::ListModels {
        token: 43,
        provider_id: "mock".to_string(),
        profile: config.providers["mock"].clone(),
        api_key: Some("bad".to_string()),
    })
    .unwrap();
    match wait_for(&rx, |e| {
        matches!(e, WorkerEvent::ModelsResult { token: 43, .. })
    }) {
        WorkerEvent::ModelsResult { result, .. } => {
            let err = result.unwrap_err();
            assert!(err.contains("authentication"), "{err}");
        }
        _ => unreachable!(),
    }
    shutdown(&tx, &rx, handle);
    server.finish();
}

// ---- worker: setup mode + key lifecycle ----

#[test]
fn setup_mode_key_lifecycle_and_first_reconfigure() {
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["ok"]))]);
    let config = quiet_config(&server.base_url(), "mock-model");
    let store = Arc::new(InMemoryStore::new());
    let (tx, rx, handle) = spawn_setup(config.clone(), None, store.clone());

    tx.send(WorkerRequest::SaveKey {
        account: "provider:mock".to_string(),
        secret: "s3cret".to_string(),
    })
    .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::KeySaved { .. })) {
        WorkerEvent::KeySaved { account, result } => {
            assert_eq!(account, "provider:mock");
            result.unwrap();
        }
        _ => unreachable!(),
    }
    assert_eq!(
        store.get("provider:mock").unwrap().as_deref(),
        Some("s3cret")
    );

    tx.send(WorkerRequest::ProbeKey {
        account: "provider:mock".to_string(),
    })
    .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::KeyProbed { .. })) {
        WorkerEvent::KeyProbed { present, .. } => assert!(present.unwrap()),
        _ => unreachable!(),
    }
    tx.send(WorkerRequest::ProbeProviderKey {
        provider_id: "mock".to_string(),
        profile: config.providers["mock"].clone(),
    })
    .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::ProviderKeyProbed { .. })) {
        WorkerEvent::ProviderKeyProbed { source, .. } => {
            assert_eq!(source.unwrap(), KeySource::Keyring);
        }
        _ => unreachable!(),
    }

    // First reconfigure assembles the agent using the stored key.
    tx.send(WorkerRequest::Reconfigure {
        config: config.clone(),
        provider_id: "mock".to_string(),
        fresh_session: false,
    })
    .unwrap();
    wait_for(&rx, |e| matches!(e, WorkerEvent::Ready { .. }));
    let sid = session_id(&rx);
    wait_for(&rx, |e| matches!(e, WorkerEvent::Reconfigured { .. }));
    run_turn(&tx, &rx, 1, sid, "hi");

    tx.send(WorkerRequest::DeleteKey {
        account: "provider:mock".to_string(),
    })
    .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::KeyDeleted { .. })) {
        WorkerEvent::KeyDeleted { result, .. } => result.unwrap(),
        _ => unreachable!(),
    }
    assert_eq!(store.get("provider:mock").unwrap(), None);
    shutdown(&tx, &rx, handle);
    server.finish();
}

#[test]
fn setup_mode_session_requests_fail_gracefully() {
    let config = quiet_config("http://127.0.0.1:1", "m");
    let (tx, rx, handle) = spawn_setup(config, None, Arc::new(InMemoryStore::new()));
    tx.send(WorkerRequest::RunTurn {
        turn: 9,
        session_id: 1,
        prompt: "hi".to_string(),
    })
    .unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::TurnEnded { turn: 9, .. })) {
        WorkerEvent::TurnEnded { error, .. } => {
            assert!(error.unwrap().contains("no provider configured"));
        }
        _ => unreachable!(),
    }
    tx.send(WorkerRequest::NewSession).unwrap();
    match wait_for(&rx, |e| matches!(e, WorkerEvent::Failed(_))) {
        WorkerEvent::Failed(msg) => assert!(msg.contains("no provider configured")),
        _ => unreachable!(),
    }
    shutdown(&tx, &rx, handle);
}

// ---- headless UI smoke ----

fn render_view(ctx: &egui::Context, app: &mut KeyAiApp) {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        ..Default::default()
    };
    let output = ctx.run_ui(input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| match app.state.view {
            View::Chat => chat::render(ui, app),
            View::History => history::render(ui, app),
            View::Settings => settings::render(ui, app),
            View::Onboarding => onboarding::render(ui, app),
        });
    });
    assert!(!output.shapes.is_empty(), "view rendered nothing");
    // Headless: no renderer consumes texture deltas; drop them explicitly.
    output.drop_without_applying_deltas();
}

fn pump_until(app: &mut KeyAiApp, pred: impl Fn(&KeyAiApp) -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        app.drain_events();
        if pred(app) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

/// Full BYOP pipeline without a window: onboarding renders, a model fetch
/// succeeds, the insecure config fallback writes a 0600 config, the worker
/// reconfigures into a live chat turn, and a settings save keeps the
/// conversation. Uses an injected InMemoryStore (no live keyring) and a
/// scratch XDG dir. This test sets process env vars; no other test in this
/// binary reads XDG paths.
#[test]
fn headless_byop_smoke() {
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("XDG_CONFIG_HOME", tmp.path().join("cfg"));
    std::env::set_var("XDG_DATA_HOME", tmp.path().join("data"));
    std::env::set_var("XDG_STATE_HOME", tmp.path().join("state"));

    let server = MockServer::start(vec![
        MockReply::json(200, r#"{"data":[{"id":"mock-a"},{"id":"mock-b"}]}"#),
        MockReply::sse(sse_text(&["Hello", " from", " mock"])),
    ]);
    let mut config = Config::default();
    config.tools.web_search.enabled = false;
    config.tools.web_fetch.enabled = false;
    config.tools.file_search.enabled = false;
    config.tools.read_file.enabled = false;

    let ctx = egui::Context::default();
    let (_cmd_tx, cmd_rx) = mpsc::channel();
    let config_path = tmp.path().join("config.toml");
    let mut app = KeyAiApp::new_headless(
        &ctx,
        config,
        "openrouter".to_string(),
        None,
        cmd_rx,
        Arc::new(InMemoryStore::new()),
    )
    .with_config_path(config_path.clone());
    assert_eq!(app.state.view, View::Onboarding);

    // Every wizard step renders, including the fallback branches.
    for step in [Step::Welcome, Step::Provider, Step::Tools, Step::Done] {
        app.state.onboarding.step = step;
        render_view(&ctx, &mut app);
    }
    app.state.onboarding.step = Step::Provider;
    app.state.onboarding.keyring_error = Some("no secret service".to_string());
    render_view(&ctx, &mut app);
    app.state.onboarding.keyring_error = None;
    app.state.onboarding.key_saved = true;
    app.state.onboarding.key_input = "sk-smoke-123456789".to_string();
    render_view(&ctx, &mut app);
    app.state.onboarding.key_saved = false;
    app.state.onboarding.models = vec!["mock-a".to_string(), "mock-b".to_string()];
    app.state.onboarding.model_filter = "mock".to_string();
    render_view(&ctx, &mut app);

    // Skip lands in chat with a setup banner.
    app.skip_onboarding();
    assert_eq!(app.state.view, View::Chat);
    assert!(app.state.error.as_deref().unwrap().contains("Ctrl+,"));
    render_view(&ctx, &mut app);

    // Drive a real finish through the insecure config fallback.
    app.state.view = View::Onboarding;
    {
        let ob = &mut app.state.onboarding;
        ob.step = Step::Done;
        ob.preset_id = "custom".to_string();
        ob.provider_id = "mock".to_string();
        ob.base_url = format!("{}/v1", server.base_url());
        ob.model = "mock-model".to_string();
        ob.api_key_env = None;
        ob.key_input = "sk-smoke-123456789".to_string();
        ob.insecure_fallback = true;
        ob.models.clear();
        ob.models_status = None;
    }
    app.fetch_onboarding_models();
    pump_until(
        &mut app,
        |a| !a.state.onboarding.models_busy && a.state.onboarding.models_status.is_some(),
        "model listing",
    );
    assert_eq!(app.state.onboarding.models, vec!["mock-a", "mock-b"]);
    assert!(app
        .state
        .onboarding
        .models_status
        .as_deref()
        .unwrap()
        .starts_with("OK"));
    render_view(&ctx, &mut app);

    app.finish_onboarding();
    pump_until(
        &mut app,
        |a| a.state.view == View::Chat,
        "onboarding finish",
    );
    assert!(app.state.session_id.is_some());
    assert_eq!(app.provider_id, "mock");
    assert_eq!(app.model, "mock-model");

    // Config written atomically with 0600 and the explicit insecure key.
    let text = std::fs::read_to_string(&config_path).unwrap();
    assert!(text.contains("sk-smoke-123456789"));
    assert!(text.contains("active_provider = \"mock\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&config_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // A chat turn flows through the reconfigured agent.
    app.state.input = "hello".to_string();
    app.send_prompt();
    pump_until(
        &mut app,
        |a| !a.state.streaming && a.state.last_answer().is_some(),
        "chat answer",
    );
    assert_eq!(app.state.last_answer(), Some("Hello from mock"));
    render_view(&ctx, &mut app);

    // Settings: every tab renders, plus the add/delete/fallback branches.
    app.open_settings();
    assert_eq!(app.state.view, View::Settings);
    for tab in [Tab::Providers, Tab::Tools, Tab::General, Tab::About] {
        app.state.settings.tab = tab;
        render_view(&ctx, &mut app);
    }
    app.state.settings.tab = Tab::Providers;
    app.state.settings.adding = true;
    render_view(&ctx, &mut app);
    app.state.settings.adding = false;
    app.state.settings.confirm_delete = Some(app.state.settings.selected.clone());
    render_view(&ctx, &mut app);
    app.state.settings.confirm_delete = None;
    app.state.settings.keyring_error = Some("locked".to_string());
    render_view(&ctx, &mut app);
    app.state.settings.keyring_error = None;

    // Add a provider to the draft, then save; the conversation survives.
    app.add_settings_provider();
    assert!(app
        .state
        .settings
        .draft
        .providers
        .contains_key("openrouter-2"));
    app.select_settings_provider("mock".to_string());
    let session_before = app.state.session_id;
    let transcript_len = app.state.transcript.len();
    app.save_settings();
    pump_until(
        &mut app,
        |a| a.state.settings.notice.as_deref() == Some("Saved"),
        "settings save",
    );
    assert_eq!(app.state.session_id, session_before);
    assert_eq!(app.state.transcript.len(), transcript_len);
    assert!(app
        .state
        .settings
        .draft
        .providers
        .contains_key("openrouter-2"));

    // History renders too.
    app.open_history();
    render_view(&ctx, &mut app);

    app.state.view = View::Chat;
    app.quit(&ctx);
    std::thread::sleep(Duration::from_millis(200));
    app.drain_events();
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/v1/models");
    assert_eq!(requests[1].path, "/v1/chat/completions");
}

#[test]
fn headless_cold_start_with_key_goes_straight_to_chat() {
    let server = MockServer::start(vec![MockReply::sse(sse_text(&["hi"]))]);
    let mut config = quiet_config(&server.base_url(), "mock-model");
    config.app.session_retention_days = 0;
    let ctx = egui::Context::default();
    let (_cmd_tx, cmd_rx) = mpsc::channel();
    let mut app = KeyAiApp::new_headless(
        &ctx,
        config.clone(),
        "mock".to_string(),
        Some(spec(&config, None)),
        cmd_rx,
        Arc::new(InMemoryStore::new()),
    );
    assert_eq!(app.state.view, View::Chat);
    pump_until(&mut app, |a| a.state.session_id.is_some(), "session");
    render_view(&ctx, &mut app);
    // One turn so the mock reply is consumed and the server can be joined.
    app.state.input = "hi".to_string();
    app.send_prompt();
    pump_until(
        &mut app,
        |a| !a.state.streaming && a.state.last_answer().is_some(),
        "answer",
    );
    assert_eq!(app.state.last_answer(), Some("hi"));
    app.quit(&ctx);
    std::thread::sleep(Duration::from_millis(200));
    app.drain_events();
    server.finish();
}

/// `/compact` typed into the prompt box runs compaction instead of a model
/// turn: the transcript gets the user command plus a compaction divider
/// (no empty assistant segment), and the chat view renders it.
#[test]
fn headless_slash_compact_renders_divider() {
    let server = MockServer::start(vec![
        MockReply::sse(sse_text(&["one"])),
        MockReply::sse(sse_text(&["two"])),
        MockReply::sse(sse_text(&["three"])),
        MockReply::sse(sse_text(&["- gui briefing"])),
    ]);
    let mut config = quiet_config(&server.base_url(), "mock-model");
    config.app.autocompact = false; // manual path under test
    config.providers.get_mut("mock").unwrap().context_limit = 12;
    let ctx = egui::Context::default();
    let (_cmd_tx, cmd_rx) = mpsc::channel();
    let mut app = KeyAiApp::new_headless(
        &ctx,
        config.clone(),
        "mock".to_string(),
        Some(spec(&config, None)),
        cmd_rx,
        Arc::new(InMemoryStore::new()),
    );
    pump_until(&mut app, |a| a.state.session_id.is_some(), "session");
    for prompt in ["q0", "q1", "q2"] {
        app.state.input = prompt.to_string();
        app.send_prompt();
        pump_until(
            &mut app,
            |a| !a.state.streaming && a.state.last_answer().is_some(),
            "answer",
        );
    }
    app.state.input = "/compact keep facts".to_string();
    app.send_prompt();
    pump_until(
        &mut app,
        |a| {
            !a.state.streaming
                && a.state
                    .transcript
                    .last()
                    .is_some_and(|m| m.summary.is_some())
        },
        "compaction divider",
    );
    let divider = app.state.transcript.last().unwrap();
    assert_eq!(divider.summary.as_deref(), Some("- gui briefing"));
    assert!(divider.text.contains("summarized 2 earlier messages"));
    // The command is visible as a user entry; no assistant segment opened.
    let roles: Vec<_> = app.state.transcript.iter().map(|m| m.role).collect();
    use keyai::app::state::Role;
    assert_eq!(
        roles,
        vec![
            Role::User,
            Role::Assistant,
            Role::User,
            Role::Assistant,
            Role::User,
            Role::Assistant,
            Role::User,
            Role::System,
        ]
    );
    assert_eq!(app.state.transcript[6].text, "/compact keep facts");
    assert!(app.state.error.is_none());
    render_view(&ctx, &mut app);
    app.quit(&ctx);
    std::thread::sleep(Duration::from_millis(200));
    app.drain_events();
    let requests = server.finish();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].json_body()["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("Emphasize: keep facts"));
}
