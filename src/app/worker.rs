//! Agent worker: owns the [`Agent`] (and therefore the SQLite connection) on
//! a dedicated thread and bridges [`AgentEvent`]s to the UI over channels.
//!
//! The agent is `Send` but not `Sync`, so instead of sharing it behind a
//! mutex the UI sends requests and the worker answers with events. Every
//! event send is followed by `ctx.request_repaint()` so the UI drains them
//! promptly — including while the window is hidden (a stream in flight must
//! keep running and keep the warm window alive).
//!
//! M5 extends the protocol with BYOP setup operations: keyring writes and
//! probes, model listing, and in-place agent reconfiguration. All keyring
//! and network work happens here, never on the UI thread. A worker can also
//! run in *setup mode* (no agent yet) so onboarding can fetch models and
//! store keys before the first provider is configured.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use eframe::egui;

use crate::agent::{Agent, AgentEvent};
use crate::config::{Config, ProviderProfile};
use crate::error::{KeyAiError, Result};
use crate::provider::build_provider;
use crate::secret::{resolve_api_key, KeyringStore, SecretStore};
use crate::storage::{MessageRow, SessionRow, Storage};

use super::presets;
use super::setup::{self, KeySource};

/// How many sessions the history view requests.
const HISTORY_LIMIT: u32 = 50;

/// UI -> worker requests, processed sequentially (one turn at a time).
///
/// `Debug` is implemented manually so secrets carried by `SaveKey` and
/// `ListModels` are never printed.
pub enum WorkerRequest {
    /// Create a fresh session (cold start is automatic; this is Ctrl+N).
    NewSession,
    RunTurn {
        turn: u64,
        session_id: i64,
        prompt: String,
    },
    /// Manual `/compact`: summarize the session's older messages instead of
    /// running a model turn. `focus` carries optional emphasis instructions.
    Compact {
        turn: u64,
        session_id: i64,
        focus: Option<String>,
    },
    ListSessions,
    LoadSession {
        session_id: i64,
    },
    DeleteSession {
        session_id: i64,
    },
    ClearAll,
    /// Rebuild the agent from a new config/provider without wiping the
    /// current conversation. `fresh_session` starts a new conversation
    /// (onboarding finish); otherwise the session is kept (or migrated
    /// when the storage backend changes).
    Reconfigure {
        config: Config,
        provider_id: String,
        fresh_session: bool,
    },
    /// List models for a (possibly unsaved) profile. `api_key` overrides
    /// resolution when the user is testing a freshly typed key; `None`
    /// resolves via env/keyring/config on this thread. `token` lets the UI
    /// discard stale results.
    ListModels {
        token: u64,
        provider_id: String,
        profile: ProviderProfile,
        api_key: Option<String>,
    },
    /// Store a secret in the keyring (off the UI thread). Never logged.
    SaveKey {
        account: String,
        secret: String,
    },
    DeleteKey {
        account: String,
    },
    /// Whether the keyring holds a non-empty secret for an account.
    ProbeKey {
        account: String,
    },
    /// Full key-source detection (env/keyring/config) for a provider.
    ProbeProviderKey {
        provider_id: String,
        profile: ProviderProfile,
    },
    /// Drop the agent (closing storage) and exit the thread.
    Shutdown,
}

impl std::fmt::Debug for WorkerRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewSession => write!(f, "NewSession"),
            Self::RunTurn {
                turn,
                session_id,
                prompt,
            } => f
                .debug_struct("RunTurn")
                .field("turn", turn)
                .field("session_id", session_id)
                .field("prompt", prompt)
                .finish(),
            Self::Compact {
                turn,
                session_id,
                focus,
            } => f
                .debug_struct("Compact")
                .field("turn", turn)
                .field("session_id", session_id)
                .field("focus", focus)
                .finish(),
            Self::ListSessions => write!(f, "ListSessions"),
            Self::LoadSession { session_id } => f
                .debug_struct("LoadSession")
                .field("session_id", session_id)
                .finish(),
            Self::DeleteSession { session_id } => f
                .debug_struct("DeleteSession")
                .field("session_id", session_id)
                .finish(),
            Self::ClearAll => write!(f, "ClearAll"),
            Self::Reconfigure {
                config,
                provider_id,
                fresh_session,
            } => f
                .debug_struct("Reconfigure")
                .field("config", config)
                .field("provider_id", provider_id)
                .field("fresh_session", fresh_session)
                .finish(),
            Self::ListModels {
                token,
                provider_id,
                profile,
                api_key,
            } => f
                .debug_struct("ListModels")
                .field("token", token)
                .field("provider_id", provider_id)
                .field("profile", profile)
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::SaveKey { account, .. } => f
                .debug_struct("SaveKey")
                .field("account", account)
                .field("secret", &"<redacted>")
                .finish(),
            Self::DeleteKey { account } => f
                .debug_struct("DeleteKey")
                .field("account", account)
                .finish(),
            Self::ProbeKey { account } => f
                .debug_struct("ProbeKey")
                .field("account", account)
                .finish(),
            Self::ProbeProviderKey {
                provider_id,
                profile,
            } => f
                .debug_struct("ProbeProviderKey")
                .field("provider_id", provider_id)
                .field("profile", profile)
                .finish(),
            Self::Shutdown => write!(f, "Shutdown"),
        }
    }
}

/// Worker -> UI events. Turn-scoped events carry the turn token so the UI can
/// ignore a cancelled/stale turn after Ctrl+N or a session switch; model
/// listings carry their own token for the same reason.
#[derive(Debug)]
pub enum WorkerEvent {
    /// The agent is assembled; here is the shared cancellation flag.
    /// Re-emitted after every successful reconfiguration (new agent, new
    /// flag).
    Ready {
        cancel: Arc<AtomicBool>,
    },
    SessionCreated {
        session_id: i64,
    },
    Agent {
        turn: u64,
        event: AgentEvent,
    },
    /// The turn ended; `error` is the failure message, if any.
    TurnEnded {
        turn: u64,
        error: Option<String>,
    },
    SessionsListed(Vec<SessionRow>),
    SessionLoaded {
        session_id: i64,
        rows: Vec<MessageRow>,
    },
    SessionDeleted(i64),
    AllCleared,
    /// The agent was rebuilt from a new config; the UI should refresh its
    /// provider/model labels and clear any pending save state.
    Reconfigured {
        provider_id: String,
        model: String,
    },
    /// Result of a `ListModels` request, correlated by `token`.
    ModelsResult {
        token: u64,
        result: std::result::Result<Vec<String>, String>,
    },
    KeySaved {
        account: String,
        result: std::result::Result<(), String>,
    },
    KeyDeleted {
        account: String,
        result: std::result::Result<(), String>,
    },
    KeyProbed {
        account: String,
        present: std::result::Result<bool, String>,
    },
    ProviderKeyProbed {
        provider_id: String,
        source: std::result::Result<KeySource, String>,
    },
    /// A request failed outside a turn (storage, session creation, ...).
    Failed(String),
    /// The worker dropped the agent (storage closed) and is exiting.
    Stopped,
}

/// Everything needed to assemble the agent on the worker thread.
pub struct WorkerSpec {
    pub config: Config,
    pub provider_id: String,
    pub profile: ProviderProfile,
    pub api_key: Option<String>,
    /// `None` selects in-memory storage (retention 0).
    pub db_path: Option<PathBuf>,
}

pub struct Worker {
    pub tx: Sender<WorkerRequest>,
    pub handle: JoinHandle<()>,
}

/// Spawn the worker thread with the OS keyring. The initial fresh session is
/// created right after `Ready`, so a cold start lands in a brand-new
/// conversation. A fatal startup error emits `Failed` and exits the thread.
pub fn spawn(spec: WorkerSpec, events: Sender<WorkerEvent>, ctx: egui::Context) -> Result<Worker> {
    spawn_with_store(spec, events, ctx, Arc::new(KeyringStore::new()))
}

/// [`spawn`] with an injected secret store (tests use `InMemoryStore` so
/// they never touch the live keyring).
pub fn spawn_with_store(
    spec: WorkerSpec,
    events: Sender<WorkerEvent>,
    ctx: egui::Context,
    secrets: Arc<dyn SecretStore + Send + Sync>,
) -> Result<Worker> {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = thread::Builder::new()
        .name("keyai-agent".to_string())
        .spawn(move || run(spec, rx, events, ctx, secrets))
        .map_err(|e| KeyAiError::Other(format!("could not spawn agent thread: {e}")))?;
    Ok(Worker { tx, handle })
}

/// Spawn a worker in *setup mode*: no agent yet, but keyring operations,
/// model listing, and `Reconfigure` are served. Used while onboarding is on
/// screen; the first successful `Reconfigure` assembles the agent and
/// creates the initial session.
pub fn spawn_setup(
    config: Config,
    db_path: Option<PathBuf>,
    events: Sender<WorkerEvent>,
    ctx: egui::Context,
) -> Result<Worker> {
    spawn_setup_with_store(config, db_path, events, ctx, Arc::new(KeyringStore::new()))
}

/// [`spawn_setup`] with an injected secret store.
pub fn spawn_setup_with_store(
    config: Config,
    db_path: Option<PathBuf>,
    events: Sender<WorkerEvent>,
    ctx: egui::Context,
    secrets: Arc<dyn SecretStore + Send + Sync>,
) -> Result<Worker> {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = thread::Builder::new()
        .name("keyai-agent".to_string())
        .spawn(move || run_setup(config, db_path, rx, events, ctx, secrets))
        .map_err(|e| KeyAiError::Other(format!("could not spawn agent thread: {e}")))?;
    Ok(Worker { tx, handle })
}

/// Send an event and wake the UI. Returns false once the UI is gone.
fn emit(events: &Sender<WorkerEvent>, ctx: &egui::Context, event: WorkerEvent) -> bool {
    let ok = events.send(event).is_ok();
    ctx.request_repaint();
    ok
}

/// Mutable worker state. The agent is optional so setup mode can serve
/// key/model requests before any provider is configured.
struct WorkerState {
    agent: Option<Agent>,
    config: Config,
    provider_id: String,
    profile: ProviderProfile,
    db_path: Option<PathBuf>,
    current_session: Option<i64>,
    secrets: Arc<dyn SecretStore + Send + Sync>,
}

fn run(
    spec: WorkerSpec,
    requests: Receiver<WorkerRequest>,
    events: Sender<WorkerEvent>,
    ctx: egui::Context,
    secrets: Arc<dyn SecretStore + Send + Sync>,
) {
    serve(spec, requests, events.clone(), ctx.clone(), secrets);
    // Signal shutdown completion so the app can join us before exiting.
    let _ = events.send(WorkerEvent::Stopped);
    ctx.request_repaint();
}

fn serve(
    spec: WorkerSpec,
    requests: Receiver<WorkerRequest>,
    events: Sender<WorkerEvent>,
    ctx: egui::Context,
    secrets: Arc<dyn SecretStore + Send + Sync>,
) {
    let storage = match &spec.db_path {
        Some(path) => Storage::open(path),
        None => Storage::open_in_memory(),
    };
    let storage = match storage {
        Ok(s) => s,
        Err(e) => {
            emit(&events, &ctx, WorkerEvent::Failed(format!("storage: {e}")));
            return;
        }
    };
    let provider = match build_provider(&spec.profile, spec.api_key.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            emit(&events, &ctx, WorkerEvent::Failed(e.to_string()));
            return;
        }
    };
    let agent = match Agent::new(provider, spec.config.clone(), storage, secrets.clone()) {
        Ok(a) => a,
        Err(e) => {
            emit(&events, &ctx, WorkerEvent::Failed(e.to_string()));
            return;
        }
    };
    let cancel = agent.cancel_handle();
    let mut state = WorkerState {
        agent: Some(agent),
        config: spec.config,
        provider_id: spec.provider_id,
        profile: spec.profile,
        db_path: spec.db_path,
        current_session: None,
        secrets,
    };
    if !emit(
        &events,
        &ctx,
        WorkerEvent::Ready {
            cancel: cancel.clone(),
        },
    ) {
        return;
    }
    // Cold start: a fresh session (warm resume happens within this process;
    // after warm expiry the process quits and the next launch lands here).
    match state
        .agent
        .as_ref()
        .expect("assembled above")
        .storage()
        .create_session(&state.provider_id, &state.profile.model)
    {
        Ok(session_id) => {
            state.current_session = Some(session_id);
            if !emit(&events, &ctx, WorkerEvent::SessionCreated { session_id }) {
                return;
            }
        }
        Err(e) => {
            emit(
                &events,
                &ctx,
                WorkerEvent::Failed(format!("new session: {e}")),
            );
        }
    }
    serve_loop(&mut state, requests, events, ctx);
}

fn run_setup(
    config: Config,
    db_path: Option<PathBuf>,
    requests: Receiver<WorkerRequest>,
    events: Sender<WorkerEvent>,
    ctx: egui::Context,
    secrets: Arc<dyn SecretStore + Send + Sync>,
) {
    let provider_id = config.active_provider.clone();
    let profile = config
        .providers
        .get(&provider_id)
        .cloned()
        .unwrap_or_default();
    let mut state = WorkerState {
        agent: None,
        config,
        provider_id,
        profile,
        db_path,
        current_session: None,
        secrets,
    };
    serve_loop(&mut state, requests, events.clone(), ctx.clone());
    let _ = events.send(WorkerEvent::Stopped);
    ctx.request_repaint();
}

fn serve_loop(
    state: &mut WorkerState,
    requests: Receiver<WorkerRequest>,
    events: Sender<WorkerEvent>,
    ctx: egui::Context,
) {
    while let Ok(request) = requests.recv() {
        if !handle_request(state, request, &events, &ctx) {
            break; // UI receiver dropped: nothing left to serve.
        }
    }
    // Dropping the agent closes the SQLite connection, which checkpoints the
    // WAL on last-close. All messages were already committed per statement.
}

/// Handle one request. Returns false when the UI channel is gone.
fn handle_request(
    state: &mut WorkerState,
    request: WorkerRequest,
    events: &Sender<WorkerEvent>,
    ctx: &egui::Context,
) -> bool {
    match request {
        WorkerRequest::Shutdown => false,
        WorkerRequest::NewSession => {
            let Some(agent) = &state.agent else {
                return emit(events, ctx, WorkerEvent::Failed(no_provider_message()));
            };
            match agent
                .storage()
                .create_session(&state.provider_id, &state.profile.model)
            {
                Ok(session_id) => {
                    state.current_session = Some(session_id);
                    emit(events, ctx, WorkerEvent::SessionCreated { session_id })
                }
                Err(e) => emit(
                    events,
                    ctx,
                    WorkerEvent::Failed(format!("new session: {e}")),
                ),
            }
        }
        WorkerRequest::RunTurn {
            turn,
            session_id,
            prompt,
        } => {
            let Some(agent) = &state.agent else {
                return emit(
                    events,
                    ctx,
                    WorkerEvent::TurnEnded {
                        turn,
                        error: Some(no_provider_message()),
                    },
                );
            };
            // The worker owns turn starts, so resetting cancel here can
            // never race a still-running previous turn (sequential loop).
            let cancel = agent.cancel_handle();
            cancel.store(false, Ordering::SeqCst);
            state.current_session = Some(session_id);
            let ev_tx = events.clone();
            let ev_ctx = ctx.clone();
            let result = agent.run_turn(session_id, &prompt, &mut |event| {
                let _ = ev_tx.send(WorkerEvent::Agent { turn, event });
                ev_ctx.request_repaint();
            });
            emit(
                events,
                ctx,
                WorkerEvent::TurnEnded {
                    turn,
                    error: result.err().map(|e| e.to_string()),
                },
            )
        }
        WorkerRequest::Compact {
            turn,
            session_id,
            focus,
        } => {
            let Some(agent) = &state.agent else {
                return emit(
                    events,
                    ctx,
                    WorkerEvent::TurnEnded {
                        turn,
                        error: Some(no_provider_message()),
                    },
                );
            };
            let cancel = agent.cancel_handle();
            cancel.store(false, Ordering::SeqCst);
            state.current_session = Some(session_id);
            let ev_tx = events.clone();
            let ev_ctx = ctx.clone();
            let result = agent
                .compact(session_id, focus.as_deref(), &mut |event| {
                    let _ = ev_tx.send(WorkerEvent::Agent { turn, event });
                    ev_ctx.request_repaint();
                })
                .map(|info| {
                    if info.messages_summarized == 0 {
                        // Nothing folded away: still tell the user.
                        let _ = events.send(WorkerEvent::Agent {
                            turn,
                            event: AgentEvent::Note(info.note()),
                        });
                        ctx.request_repaint();
                    }
                });
            emit(
                events,
                ctx,
                WorkerEvent::TurnEnded {
                    turn,
                    error: result.err().map(|e| e.to_string()),
                },
            )
        }
        WorkerRequest::ListSessions => {
            let Some(agent) = &state.agent else {
                return emit(events, ctx, WorkerEvent::Failed(no_provider_message()));
            };
            match agent.storage().list_sessions(HISTORY_LIMIT) {
                Ok(rows) => emit(events, ctx, WorkerEvent::SessionsListed(rows)),
                Err(e) => emit(
                    events,
                    ctx,
                    WorkerEvent::Failed(format!("list sessions: {e}")),
                ),
            }
        }
        WorkerRequest::LoadSession { session_id } => {
            let Some(agent) = &state.agent else {
                return emit(events, ctx, WorkerEvent::Failed(no_provider_message()));
            };
            match agent.storage().load_messages(session_id) {
                Ok(rows) => {
                    state.current_session = Some(session_id);
                    emit(events, ctx, WorkerEvent::SessionLoaded { session_id, rows })
                }
                Err(e) => emit(
                    events,
                    ctx,
                    WorkerEvent::Failed(format!("load session: {e}")),
                ),
            }
        }
        WorkerRequest::DeleteSession { session_id } => {
            let Some(agent) = &state.agent else {
                return emit(events, ctx, WorkerEvent::Failed(no_provider_message()));
            };
            match agent.storage().delete_session(session_id) {
                Ok(()) => {
                    if state.current_session == Some(session_id) {
                        state.current_session = None;
                    }
                    if !emit(events, ctx, WorkerEvent::SessionDeleted(session_id)) {
                        return false;
                    }
                    // Refresh the cached list after a deletion.
                    match agent.storage().list_sessions(HISTORY_LIMIT) {
                        Ok(rows) => emit(events, ctx, WorkerEvent::SessionsListed(rows)),
                        Err(e) => emit(
                            events,
                            ctx,
                            WorkerEvent::Failed(format!("list sessions: {e}")),
                        ),
                    }
                }
                Err(e) => emit(
                    events,
                    ctx,
                    WorkerEvent::Failed(format!("delete session: {e}")),
                ),
            }
        }
        WorkerRequest::ClearAll => {
            let Some(agent) = &state.agent else {
                return emit(events, ctx, WorkerEvent::Failed(no_provider_message()));
            };
            match agent.storage().clear_all() {
                Ok(()) => {
                    state.current_session = None;
                    if !emit(events, ctx, WorkerEvent::AllCleared) {
                        return false;
                    }
                    emit(events, ctx, WorkerEvent::SessionsListed(Vec::new()))
                }
                Err(e) => emit(events, ctx, WorkerEvent::Failed(format!("clear all: {e}"))),
            }
        }
        WorkerRequest::Reconfigure {
            config,
            provider_id,
            fresh_session,
        } => reconfigure(state, config, provider_id, fresh_session, events, ctx),
        WorkerRequest::ListModels {
            token,
            provider_id,
            profile,
            api_key,
        } => {
            let key = match api_key.filter(|k| !k.trim().is_empty()) {
                Some(k) => Some(k),
                None => resolve_api_key(&provider_id, &profile, state.secrets.as_ref(), true)
                    .unwrap_or_else(|e| {
                        log::warn!("key resolution for model listing failed: {e}");
                        None
                    }),
            };
            // build_provider requires a model; listing does not use it.
            let mut listing = profile;
            if listing.model.trim().is_empty() {
                listing.model = "model-listing".to_string();
            }
            let result = build_provider(&listing, key.as_deref()).and_then(|p| p.list_models());
            emit(
                events,
                ctx,
                WorkerEvent::ModelsResult {
                    token,
                    result: result.map_err(|e| e.to_string()),
                },
            )
        }
        WorkerRequest::SaveKey { account, secret } => {
            // The secret is never logged; only the account name is.
            let result = state.secrets.set(&account, &secret);
            if let Err(e) = &result {
                log::warn!("keyring write for '{account}' failed: {e}");
            }
            emit(
                events,
                ctx,
                WorkerEvent::KeySaved {
                    account,
                    result: result.map_err(|e| e.to_string()),
                },
            )
        }
        WorkerRequest::DeleteKey { account } => {
            let result = state.secrets.delete(&account);
            emit(
                events,
                ctx,
                WorkerEvent::KeyDeleted {
                    account,
                    result: result.map_err(|e| e.to_string()),
                },
            )
        }
        WorkerRequest::ProbeKey { account } => {
            let present = state
                .secrets
                .get(&account)
                .map(|opt| opt.is_some_and(|k| !k.trim().is_empty()));
            emit(
                events,
                ctx,
                WorkerEvent::KeyProbed {
                    account,
                    present: present.map_err(|e| e.to_string()),
                },
            )
        }
        WorkerRequest::ProbeProviderKey {
            provider_id,
            profile,
        } => {
            let source = setup::key_source(&provider_id, &profile, state.secrets.as_ref(), true);
            emit(
                events,
                ctx,
                WorkerEvent::ProviderKeyProbed {
                    provider_id,
                    source: source.map_err(|e| e.to_string()),
                },
            )
        }
    }
}

fn no_provider_message() -> String {
    "no provider configured yet — finish setup first (Ctrl+,)".to_string()
}

/// Rebuild the agent in place from a new config. The current conversation
/// survives: with unchanged file storage the session id is kept; when the
/// storage backend changes (or is in-memory), the session rows are migrated
/// to the new storage and the UI is told the new id via `SessionCreated`.
/// Any failure leaves the old agent untouched and reports `Failed`.
fn reconfigure(
    state: &mut WorkerState,
    config: Config,
    provider_id: String,
    fresh_session: bool,
    events: &Sender<WorkerEvent>,
    ctx: &egui::Context,
) -> bool {
    let fail = |events: &Sender<WorkerEvent>, ctx: &egui::Context, msg: String| {
        emit(events, ctx, WorkerEvent::Failed(msg))
    };

    let Some(profile) = config.providers.get(&provider_id).cloned() else {
        return fail(
            events,
            ctx,
            format!("provider '{provider_id}' is not present in [providers]"),
        );
    };
    let api_key = match resolve_api_key(&provider_id, &profile, state.secrets.as_ref(), true) {
        Ok(k) => k,
        Err(e) => return fail(events, ctx, format!("could not resolve API key: {e}")),
    };
    if presets::needs_key(&profile.preset) && api_key.is_none() {
        return fail(
            events,
            ctx,
            format!(
                "no API key for '{provider_id}': store one in the keyring, set {}, or use the config fallback",
                presets::suggested_env_var(&profile.preset)
            ),
        );
    }
    let provider = match build_provider(&profile, api_key.as_deref()) {
        Ok(p) => p,
        Err(e) => return fail(events, ctx, e.to_string()),
    };

    // Target storage: retention 0 means in-memory; otherwise the process's
    // db file (sticky once chosen at spawn, so reconfigure never relocates
    // an open database).
    let target_db: Option<PathBuf> = if config.app.session_retention_days == 0 {
        None
    } else {
        match &state.db_path {
            Some(p) => Some(p.clone()),
            None => match crate::paths::db_file() {
                Ok(p) => Some(p),
                Err(e) => return fail(events, ctx, format!("db path: {e}")),
            },
        }
    };
    let same_file = matches!((&target_db, &state.db_path), (Some(a), Some(b)) if a == b);
    let new_storage = match &target_db {
        Some(path) => Storage::open(path),
        None => Storage::open_in_memory(),
    };
    let new_storage = match new_storage {
        Ok(s) => s,
        Err(e) => return fail(events, ctx, format!("storage: {e}")),
    };

    // Migrate the live conversation when the storage instance changes —
    // unless a fresh session was explicitly requested (onboarding finish).
    let mut migrated: Option<i64> = None;
    if !same_file && !fresh_session {
        if let (Some(old_agent), Some(session_id)) = (&state.agent, state.current_session) {
            match migrate_session(
                old_agent.storage(),
                &new_storage,
                session_id,
                &provider_id,
                &profile.model,
            ) {
                Ok(new_id) => migrated = Some(new_id),
                Err(e) => return fail(events, ctx, format!("session migration: {e}")),
            }
        }
    }

    let new_agent = match Agent::new(provider, config.clone(), new_storage, state.secrets.clone()) {
        Ok(a) => a,
        Err(e) => return fail(events, ctx, e.to_string()),
    };

    // Commit: everything below this point cannot fail back to the old agent.
    let cancel = new_agent.cancel_handle();
    let session_to_emit = if let Some(id) = migrated {
        Some(id)
    } else if fresh_session || state.current_session.is_none() {
        match new_agent
            .storage()
            .create_session(&provider_id, &profile.model)
        {
            Ok(id) => Some(id),
            Err(e) => return fail(events, ctx, format!("new session: {e}")),
        }
    } else {
        None
    };
    let model = profile.model.clone();
    state.agent = Some(new_agent); // drops the old agent (closes its connection)
    state.config = config;
    state.provider_id = provider_id.clone();
    state.profile = profile;
    state.db_path = target_db;
    if let Some(id) = session_to_emit {
        state.current_session = Some(id);
    }

    if !emit(events, ctx, WorkerEvent::Ready { cancel }) {
        return false;
    }
    if let Some(session_id) = session_to_emit {
        if !emit(events, ctx, WorkerEvent::SessionCreated { session_id }) {
            return false;
        }
    }
    emit(
        events,
        ctx,
        WorkerEvent::Reconfigured { provider_id, model },
    )
}

/// Copy one session's rows into a fresh storage instance (in-memory or a
/// different backend), preserving tool-call structure and the title.
fn migrate_session(
    old: &Storage,
    new: &Storage,
    session_id: i64,
    provider: &str,
    model: &str,
) -> Result<i64> {
    let rows = old.load_messages(session_id)?;
    let new_id = new.create_session(provider, model)?;
    for row in &rows {
        new.append_message(
            new_id,
            &row.role,
            &row.content,
            row.tool_name.as_deref(),
            row.tool_args.as_deref(),
            row.tool_result.as_deref(),
        )?;
    }
    new.set_title_from_first_prompt(new_id)?;
    new.touch_session(new_id, crate::storage::now_ts())?;
    Ok(new_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_secrets_in_requests() {
        let save = WorkerRequest::SaveKey {
            account: "provider:openrouter".into(),
            secret: "super-secret-value".into(),
        };
        let text = format!("{save:?}");
        assert!(!text.contains("super-secret-value"));
        assert!(text.contains("<redacted>"));
        assert!(text.contains("provider:openrouter"));

        let list = WorkerRequest::ListModels {
            token: 1,
            provider_id: "openrouter".into(),
            profile: ProviderProfile::openrouter(),
            api_key: Some("super-secret-value".into()),
        };
        let text = format!("{list:?}");
        assert!(!text.contains("super-secret-value"));
        assert!(text.contains("<redacted>"));

        // Reconfigure redacts transitively via Config/ProviderProfile Debug.
        let mut config = Config::default();
        config.providers.get_mut("openrouter").unwrap().api_key = Some("super-secret-value".into());
        let rec = WorkerRequest::Reconfigure {
            config,
            provider_id: "openrouter".into(),
            fresh_session: false,
        };
        assert!(!format!("{rec:?}").contains("super-secret-value"));
    }
}
