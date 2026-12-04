//! The eframe application: a borderless popup with warm hide/show,
//! streaming chat, history, BYOP onboarding, and settings (M5).
//!
//! eframe 0.38 splits the frame into [`eframe::App::logic`] (runs even while
//! the window is hidden) and [`eframe::App::ui`] (paints). All state changes
//! happen in `logic`; `ui` only renders.
//!
//! Warm semantics: hiding keeps the process, session, and transcript alive;
//! showing resumes them. Once hidden for `warm_minutes` without a stream in
//! flight, the process persists and quits — the next launch is a cold start
//! with a fresh session.
//!
//! BYOP (M5): when no usable provider/key exists, a setup worker runs in
//! onboarding mode (keyring/model operations without an agent). Saving a
//! setup reconfigures the worker in place; settings changes keep the
//! current conversation.

pub mod chat;
pub mod fonts;
pub mod history;
pub mod markdown;
pub mod onboarding;
pub mod presets;
pub mod settings;
pub mod setup;
pub mod state;
pub mod theme;
pub mod worker;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui::{self, ViewportCommand};

use crate::agent::AgentEvent;
use crate::config::Config;
use crate::secret::{provider_account, KeyringStore, SecretStore};
use crate::tools::web_fetch::READER_KEY_ACCOUNT;

use settings::{SettingsState, Tab};
use setup::{PendingSave, SaveFlow};
use state::AppState;
use theme::Theme;
use worker::{WorkerEvent, WorkerRequest, WorkerSpec};

/// Map the `app.always_on_top` config flag to an egui window level.
/// Pure so the mapping is unit-testable without a window.
pub fn window_level(always_on_top: bool) -> egui::WindowLevel {
    if always_on_top {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    }
}

/// Which screen the popup shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Chat,
    History,
    Settings,
    Onboarding,
}

pub struct KeyAiApp {
    pub state: AppState,
    pub theme: Theme,
    pub provider_id: String,
    pub model: String,
    pub md: markdown::MarkdownRenderer,
    /// The last saved config; settings edits live on a draft until Save.
    pub config: Config,
    /// Where Save writes the config (XDG default or `--config` override).
    config_path: Option<PathBuf>,
    /// Secret backend for worker (re)spawns; injectable for headless tests.
    secrets: Arc<dyn SecretStore + Send + Sync>,
    /// Kept for worker respawns and theme application outside the frame.
    ctx: egui::Context,
    events_tx: Sender<WorkerEvent>,
    worker_tx: Option<Sender<WorkerRequest>>,
    events: Receiver<WorkerEvent>,
    commands: Receiver<String>,
    turn_counter: u64,
    quitting: bool,
    worker_handle: Option<JoinHandle<()>>,
    worker_stopped: bool,
    logged_backend: bool,
    /// Window level last applied from `config.app.always_on_top`; tracked so
    /// `logic()` only sends a command when the setting changes, and `show()`
    /// can reassert it (X11 may drop the above-state across hide/show).
    window_level: egui::WindowLevel,
    /// Deadline for re-sending the window level after startup. The
    /// creation-time `_NET_WM_STATE_ABOVE` message can race the initial
    /// window map and get dropped by the WM (observed with mutter), so the
    /// level is reasserted for the first second while the window settles.
    level_reassert_until: Option<Instant>,
}

/// How long after startup the window level keeps being reasserted (covers
/// the WM's initial-map race; see `KeyAiApp::level_reassert_until`).
const STARTUP_LEVEL_REASSERT: Duration = Duration::from_secs(1);

impl KeyAiApp {
    /// Assemble the app. `spec` is `None` when no provider/key is usable, in
    /// which case onboarding is shown and a setup-mode worker serves
    /// key/model operations until the first `Reconfigure`.
    /// `commands` receives "toggle"/"show"/"quit" from the instance forwarder.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: Config,
        provider_id: String,
        spec: Option<WorkerSpec>,
        commands: Receiver<String>,
    ) -> Self {
        Self::assemble(
            &cc.egui_ctx,
            config,
            provider_id,
            spec,
            commands,
            Arc::new(KeyringStore::new()),
        )
    }

    /// Headless constructor for tests/smoke hooks: same assembly without an
    /// `eframe::CreationContext`, with an injected secret store so automated
    /// runs never touch the live keyring.
    pub fn new_headless(
        ctx: &egui::Context,
        config: Config,
        provider_id: String,
        spec: Option<WorkerSpec>,
        commands: Receiver<String>,
        secrets: Arc<dyn SecretStore + Send + Sync>,
    ) -> Self {
        Self::assemble(ctx, config, provider_id, spec, commands, secrets)
    }

    /// Override the config save path (the `--config` CLI flag).
    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    fn assemble(
        ctx: &egui::Context,
        config: Config,
        provider_id: String,
        spec: Option<WorkerSpec>,
        commands: Receiver<String>,
        secrets: Arc<dyn SecretStore + Send + Sync>,
    ) -> Self {
        // Embed broad-coverage fallback fonts once so dingbats/arrows/symbols
        // (✓ ✗ ✕ ← → • …) render regardless of the host's installed fonts.
        fonts::install(ctx);
        let theme = Theme::from_config(&config.app.theme);
        theme::apply(ctx, theme);
        let mut state = AppState::new(config.app.warm_minutes);
        state.onboarding = onboarding::OnboardingState::from_config(&config);
        let (events_tx, events_rx) = std::sync::mpsc::channel();
        let mut worker_tx = None;
        let mut worker_handle = None;
        let model = spec
            .as_ref()
            .map(|s| s.profile.model.clone())
            .unwrap_or_default();
        match spec {
            Some(spec) => {
                match worker::spawn_with_store(
                    spec,
                    events_tx.clone(),
                    ctx.clone(),
                    secrets.clone(),
                ) {
                    Ok(worker) => {
                        worker_tx = Some(worker.tx);
                        worker_handle = Some(worker.handle);
                    }
                    Err(e) => state.error = Some(format!("agent startup failed: {e}")),
                }
            }
            None => {
                state.view = View::Onboarding;
                match worker::spawn_setup_with_store(
                    config.clone(),
                    db_path_for(&config),
                    events_tx.clone(),
                    ctx.clone(),
                    secrets.clone(),
                ) {
                    Ok(worker) => {
                        worker_tx = Some(worker.tx);
                        worker_handle = Some(worker.handle);
                    }
                    Err(e) => state.error = Some(format!("setup worker failed: {e}")),
                }
            }
        }
        let level = window_level(config.app.always_on_top);
        Self {
            state,
            theme,
            provider_id,
            model,
            md: markdown::MarkdownRenderer::new(),
            config_path: crate::paths::config_file().ok(),
            config,
            secrets,
            ctx: ctx.clone(),
            events_tx,
            worker_tx,
            events: events_rx,
            commands,
            turn_counter: 0,
            quitting: false,
            worker_handle,
            worker_stopped: false,
            logged_backend: false,
            window_level: level,
            level_reassert_until: Some(Instant::now() + STARTUP_LEVEL_REASSERT),
        }
    }

    // ---- actions ----

    /// Send the prompt box contents as a new user turn. A `/compact [focus]`
    /// prompt runs compaction instead of a model turn (no assistant segment
    /// is opened; the compaction divider/note lands in the transcript).
    pub fn send_prompt(&mut self) {
        let prompt = self.state.input.trim().to_string();
        if prompt.is_empty() || !self.state.can_send() {
            return;
        }
        let Some(session_id) = self.state.session_id else {
            return;
        };
        let Some(tx) = &self.worker_tx else {
            return;
        };
        self.turn_counter += 1;
        let turn = self.turn_counter;
        self.state.active_turn = turn;
        self.state.streaming = true;
        self.state.error = None;
        self.state.retry_status = None;
        state::push_user(&mut self.state.transcript, &prompt);
        let compact_focus = crate::agent::parse_compact(&prompt);
        if compact_focus.is_none() {
            state::begin_assistant(&mut self.state.transcript);
        }
        self.state.input.clear();
        self.state.scroll_to_bottom = true;
        self.state.focus_input = true;
        let request = match compact_focus {
            Some(focus) => WorkerRequest::Compact {
                turn,
                session_id,
                focus: (!focus.is_empty()).then_some(focus),
            },
            None => WorkerRequest::RunTurn {
                turn,
                session_id,
                prompt,
            },
        };
        if tx.send(request).is_err() {
            self.state.streaming = false;
            self.state.active_turn = 0;
            self.state.error = Some("the agent worker is not running".to_string());
        }
    }

    /// Ask the agent to stop the current turn (Stop button).
    pub fn stop_stream(&mut self) {
        if let Some(cancel) = &self.state.cancel {
            cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Ctrl+N: cancel any stream and start a fresh session in the same process.
    pub fn new_session(&mut self) {
        self.stop_stream();
        self.state.streaming = false;
        self.state.active_turn = 0;
        self.state.transcript.clear();
        self.state.session_id = None;
        self.state.error = None;
        self.state.retry_status = None;
        self.state.view = View::Chat;
        self.state.focus_input = true;
        self.state.scroll_to_bottom = true;
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::NewSession);
        }
    }

    /// Hide the popup; the conversation stays warm in memory. An in-flight
    /// stream is deliberately not cancelled.
    pub fn hide(&mut self, ctx: &egui::Context) {
        if !self.state.visible {
            return;
        }
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        self.state.hide(Instant::now());
        log::info!(
            "hidden (warm for {} min, session {:?})",
            self.state.warm_minutes,
            self.state.session_id
        );
    }

    /// Show the popup and focus it, resuming the same conversation.
    /// The window level is reasserted from the live config *after*
    /// `Visible(true)`: X11 drops the above-state across hide/show, and
    /// mutter ignores `_NET_WM_STATE` messages for unmapped windows, so the
    /// map request must go out first.
    pub fn show(&mut self, ctx: &egui::Context) {
        let level = window_level(self.config.app.always_on_top);
        self.window_level = level;
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.state.show();
        log::info!(
            "shown (resume session {:?}, window level {level:?})",
            self.state.session_id
        );
    }

    pub fn toggle(&mut self, ctx: &egui::Context) {
        if self.state.visible {
            self.hide(ctx);
        } else {
            self.show(ctx);
        }
    }

    /// Persist + exit: cancel any stream, stop the worker (which closes
    /// storage), and close the window.
    pub fn quit(&mut self, ctx: &egui::Context) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        self.stop_stream();
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::Shutdown);
        }
        log::info!("quit requested; closing window");
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    pub fn open_history(&mut self) {
        self.state.view = View::History;
        self.state.confirm_clear_all = false;
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::ListSessions);
        }
    }

    /// Load a past session and continue it in the chat view.
    pub fn load_session(&mut self, session_id: i64) {
        self.stop_stream();
        self.state.streaming = false;
        self.state.active_turn = 0;
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::LoadSession { session_id });
        }
    }

    pub fn delete_session(&mut self, session_id: i64) {
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::DeleteSession { session_id });
        }
        if self.state.session_id == Some(session_id) {
            // The conversation being deleted is the current one: start fresh.
            self.new_session();
        }
    }

    pub fn clear_all_confirmed(&mut self) {
        self.state.confirm_clear_all = false;
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::ClearAll);
        }
        self.new_session();
    }

    // ---- M5: view transitions ----

    /// Switch views, invalidating any in-flight model listing so a stale
    /// result cannot populate the other view's picker.
    fn set_view(&mut self, view: View) {
        if self.state.view != view {
            self.state.models_token += 1;
            self.state.onboarding.models_busy = false;
            self.state.settings.models_busy = false;
        }
        self.state.view = view;
    }

    /// Ctrl+, : open settings with a fresh draft of the live config.
    pub fn open_settings(&mut self) {
        self.state.settings = SettingsState::from_config(&self.config);
        self.set_view(View::Settings);
        self.probe_settings_key();
        self.probe_tool_key();
    }

    /// Esc/Back from settings: discard the draft and return to chat.
    pub fn close_settings(&mut self) {
        self.set_view(View::Chat);
        self.state.focus_input = true;
    }

    /// "Skip for now": chat with an error banner prompting setup.
    pub fn skip_onboarding(&mut self) {
        self.set_view(View::Chat);
        self.state.error =
            Some("No provider configured yet — press Ctrl+, to set one up.".to_string());
        self.state.focus_input = true;
    }

    // ---- M5: model listing ----

    fn request_models(
        &mut self,
        provider_id: String,
        profile: crate::config::ProviderProfile,
        api_key: Option<String>,
    ) {
        self.state.models_token += 1;
        let token = self.state.models_token;
        match self.state.view {
            View::Onboarding => {
                self.state.onboarding.models_busy = true;
                self.state.onboarding.models_status = None;
            }
            View::Settings => {
                self.state.settings.models_busy = true;
                self.state.settings.models_status = None;
            }
            _ => {}
        }
        let Some(tx) = &self.worker_tx else {
            self.view_error("the agent worker is not running");
            return;
        };
        if tx
            .send(WorkerRequest::ListModels {
                token,
                provider_id,
                profile,
                api_key,
            })
            .is_err()
        {
            self.view_error("the agent worker is not running");
        }
    }

    /// Fetch models / test connection from the onboarding provider step.
    pub fn fetch_onboarding_models(&mut self) {
        let ob = &self.state.onboarding;
        let profile = ob.draft_profile();
        let key = (!ob.key_input.trim().is_empty()).then(|| ob.key_input.clone());
        self.request_models(ob.provider_id.clone(), profile, key);
    }

    /// Fetch models / test connection for the selected settings provider.
    pub fn fetch_settings_models(&mut self) {
        let st = &self.state.settings;
        let Some(profile) = st.draft.providers.get(&st.selected).cloned() else {
            return;
        };
        let key = (!st.key_input.trim().is_empty()).then(|| st.key_input.clone());
        self.request_models(st.selected.clone(), profile, key);
    }

    // ---- M5: key probes ----

    /// Ask the worker where the onboarding provider's key comes from.
    pub fn probe_onboarding_key(&mut self) {
        let ob = &self.state.onboarding;
        let request = WorkerRequest::ProbeProviderKey {
            provider_id: ob.provider_id.clone(),
            profile: ob.draft_profile(),
        };
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(request);
        }
    }

    /// Ask the worker where the selected settings provider's key comes from.
    pub fn probe_settings_key(&mut self) {
        let st = &self.state.settings;
        let Some(profile) = st.draft.providers.get(&st.selected).cloned() else {
            return;
        };
        let request = WorkerRequest::ProbeProviderKey {
            provider_id: st.selected.clone(),
            profile,
        };
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(request);
        }
    }

    /// Probe the keyring for the current draft's web-search key and the
    /// web_fetch reader key (both live under `tool:…` accounts).
    pub fn probe_tool_key(&mut self) {
        let provider = match self.state.view {
            View::Onboarding => self.state.onboarding.tools.web_search.provider.clone(),
            View::Settings => self.state.settings.draft.tools.web_search.provider.clone(),
            _ => return,
        };
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::ProbeKey {
                account: tool_account(&provider),
            });
            let _ = tx.send(WorkerRequest::ProbeKey {
                account: READER_KEY_ACCOUNT.to_string(),
            });
        }
    }

    // ---- M5: key saves/deletes ----

    fn send_key_save(&mut self, account: String, secret: String) {
        let Some(tx) = &self.worker_tx else {
            self.state.pending_save = None;
            self.clear_saving();
            self.view_error("the agent worker is not running");
            return;
        };
        if tx.send(WorkerRequest::SaveKey { account, secret }).is_err() {
            self.state.pending_save = None;
            self.clear_saving();
            self.view_error("the agent worker is not running");
        }
    }

    /// Save a tool key to the keyring by its full account (standalone; no
    /// config write). Accounts: `tool:web_search:<provider>` or
    /// [`READER_KEY_ACCOUNT`] (`tool:web_fetch:reader`).
    pub fn save_tool_key(&mut self, account: &str, key: String) {
        if key.trim().is_empty() || self.state.pending_save.is_some() {
            return;
        }
        let account = account.to_string();
        let is_reader = account == READER_KEY_ACCOUNT;
        match self.state.view {
            View::Onboarding => {
                let ob = &mut self.state.onboarding;
                if is_reader {
                    ob.reader.error = None;
                } else {
                    ob.web.error = None;
                }
            }
            View::Settings => {
                let st = &mut self.state.settings;
                if is_reader {
                    st.reader.error = None;
                } else {
                    st.web.error = None;
                }
            }
            _ => {}
        }
        self.state.pending_save = Some(PendingSave {
            flow: SaveFlow::ToolKeyOnly,
            account: account.clone(),
        });
        self.send_key_save(account, key);
    }

    pub fn delete_tool_key(&mut self, account: &str) {
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::DeleteKey {
                account: account.to_string(),
            });
        }
    }

    /// Delete the onboarding provider's keyring key.
    pub fn delete_onboarding_key(&mut self) {
        let account = provider_account(&self.state.onboarding.provider_id);
        self.state.onboarding.key_saved = false;
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::DeleteKey { account });
        }
    }

    /// Delete the selected settings provider's stored key: the keyring
    /// account now, and any insecure config copy on the next Save.
    pub fn delete_settings_provider_key(&mut self) {
        let id = self.state.settings.selected.clone();
        if let Some(profile) = self.state.settings.draft.providers.get_mut(&id) {
            profile.api_key = None;
        }
        self.state.settings.key_saved = false;
        self.state.settings.insecure_fallback = false;
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::DeleteKey {
                account: provider_account(&id),
            });
        }
    }

    // ---- M5: settings provider management (draft-only until Save) ----

    pub fn select_settings_provider(&mut self, id: String) {
        let insecure = self
            .state
            .settings
            .draft
            .providers
            .get(&id)
            .is_some_and(|p| p.api_key.is_some());
        let st = &mut self.state.settings;
        st.selected = id;
        st.key_input.clear();
        st.show_key = false;
        st.key_saved = false;
        st.key_source = None;
        st.keyring_error = None;
        st.use_env_fallback = false;
        st.insecure_fallback = insecure;
        st.models.clear();
        st.models_status = None;
        st.model_filter.clear();
        st.confirm_delete = None;
        self.probe_settings_key();
    }

    /// Inline "Add": create a profile from the chosen preset with a free id.
    pub fn add_settings_provider(&mut self) {
        let preset_id = self.state.settings.add_preset.clone();
        let id = setup::unique_provider_id(&self.state.settings.draft.providers, &preset_id);
        let mut profile = presets::profile_for(&preset_id);
        setup::sanitize_profile(&mut profile);
        self.state
            .settings
            .draft
            .providers
            .insert(id.clone(), profile);
        self.state.settings.adding = false;
        self.select_settings_provider(id);
    }

    /// Confirmed delete on the draft; the keyring key is removed right away.
    pub fn delete_settings_provider(&mut self) {
        let Some(id) = self.state.settings.confirm_delete.clone() else {
            return;
        };
        match setup::delete_provider(&mut self.state.settings.draft, &id) {
            Ok(()) => {
                self.state.settings.confirm_delete = None;
                if let Some(tx) = &self.worker_tx {
                    let _ = tx.send(WorkerRequest::DeleteKey {
                        account: provider_account(&id),
                    });
                }
                let selected = if self
                    .state
                    .settings
                    .draft
                    .providers
                    .contains_key(&self.state.settings.selected)
                {
                    self.state.settings.selected.clone()
                } else {
                    self.state.settings.draft.active_provider.clone()
                };
                self.select_settings_provider(selected);
                self.state.settings.notice = Some("Deleted — Save to persist.".to_string());
            }
            Err(e) => self.state.settings.error = Some(e.to_string()),
        }
    }

    // ---- M5: save pipelines ----

    /// Onboarding "Save & finish": keyring first (when needed), then config
    /// write + worker reconfigure with a fresh session.
    pub fn finish_onboarding(&mut self) {
        if self.state.onboarding.saving || !self.state.onboarding.ready() {
            return;
        }
        let ob = self.state.onboarding.clone();
        self.state.onboarding.saving = true;
        self.state.onboarding.error = None;
        self.state.onboarding.keyring_error = None;
        let typed = !ob.key_input.trim().is_empty();
        if typed && !ob.insecure_fallback && !ob.use_env_fallback {
            let account = provider_account(&ob.provider_id);
            self.state.pending_save = Some(PendingSave {
                flow: SaveFlow::OnboardingFinish,
                account: account.clone(),
            });
            self.send_key_save(account, ob.key_input.clone());
        } else {
            self.state.pending_save = Some(PendingSave {
                flow: SaveFlow::OnboardingFinish,
                account: String::new(),
            });
            let config = ob.draft_config(&self.config);
            self.apply_config(config, true);
        }
    }

    /// Settings Save (Providers/Tools/General). Providers may need a keyring
    /// write first; the rest commit the draft directly.
    pub fn save_settings(&mut self) {
        if self.state.settings.saving {
            return;
        }
        let tab = self.state.settings.tab;
        self.state.settings.error = None;
        self.state.settings.notice = None;
        self.state.settings.saving = true;
        let flow = match tab {
            Tab::Providers => SaveFlow::SettingsProviders,
            Tab::Tools => SaveFlow::SettingsTools,
            Tab::General => SaveFlow::SettingsGeneral,
            Tab::About => {
                self.state.settings.saving = false;
                return;
            }
        };
        if tab == Tab::Providers {
            let st = self.state.settings.clone();
            let typed = !st.key_input.trim().is_empty();
            if typed && !st.insecure_fallback && !st.use_env_fallback {
                let account = provider_account(&st.selected);
                self.state.pending_save = Some(PendingSave {
                    flow,
                    account: account.clone(),
                });
                self.send_key_save(account, st.key_input.clone());
                return;
            }
        }
        self.state.pending_save = Some(PendingSave {
            flow,
            account: String::new(),
        });
        if tab == Tab::Providers {
            self.commit_settings_providers();
        } else {
            let config = self.state.settings.draft.clone();
            self.apply_config(config, false);
        }
    }

    /// Apply the key choice to the selected profile and commit the draft.
    fn commit_settings_providers(&mut self) {
        let st = &mut self.state.settings;
        let Some(profile) = st.draft.providers.get_mut(&st.selected) else {
            self.save_failed("no provider selected");
            return;
        };
        setup::sanitize_profile(profile);
        setup::apply_key_choice(profile, &st.key_input, st.insecure_fallback);
        let config = st.draft.clone();
        self.apply_config(config, false);
    }

    /// Validate + atomically write the config, then reconfigure the worker.
    /// `fresh_session` starts a new conversation (onboarding finish).
    fn apply_config(&mut self, config: Config, fresh_session: bool) {
        if let Err(e) = config.validate() {
            self.save_failed(&e.to_string());
            return;
        }
        let Some(path) = self.config_path.clone() else {
            self.save_failed("could not determine the config file path");
            return;
        };
        if let Err(e) = Config::save_atomic(&path, &config) {
            self.save_failed(&format!("could not save config: {e}"));
            return;
        }
        log::info!("config saved to {}", path.display());
        self.config = config.clone();
        if !self.ensure_worker() {
            return;
        }
        let provider_id = self.config.active_provider.clone();
        let Some(tx) = &self.worker_tx else {
            self.save_failed("the agent worker is not running");
            return;
        };
        if tx
            .send(WorkerRequest::Reconfigure {
                config,
                provider_id,
                fresh_session,
            })
            .is_err()
        {
            self.save_failed("the agent worker is not running");
        }
    }

    /// (Re)spawn a setup worker if none is running (e.g. the initial spawn
    /// failed). The first Reconfigure assembles the agent.
    fn ensure_worker(&mut self) -> bool {
        if self.worker_tx.is_some() {
            return true;
        }
        match worker::spawn_setup_with_store(
            self.config.clone(),
            db_path_for(&self.config),
            self.events_tx.clone(),
            self.ctx.clone(),
            self.secrets.clone(),
        ) {
            Ok(worker) => {
                self.worker_tx = Some(worker.tx);
                self.worker_handle = Some(worker.handle);
                true
            }
            Err(e) => {
                self.save_failed(&format!("could not start the agent worker: {e}"));
                false
            }
        }
    }

    fn save_failed(&mut self, msg: &str) {
        self.state.pending_save = None;
        self.clear_saving();
        self.view_error(msg);
    }

    fn clear_saving(&mut self) {
        self.state.onboarding.saving = false;
        self.state.settings.saving = false;
    }

    /// Route an error to the visible setup view, or the chat banner.
    fn view_error(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        match self.state.view {
            View::Onboarding => self.state.onboarding.error = Some(msg),
            View::Settings => self.state.settings.error = Some(msg),
            _ => self.state.error = Some(msg),
        }
    }

    fn on_key_saved(&mut self, account: String, result: Result<(), String>) {
        let Some(pending) = self.state.pending_save.clone() else {
            return;
        };
        if pending.account != account {
            return; // stale or unrelated write
        }
        match result {
            Ok(()) => match pending.flow {
                SaveFlow::ToolKeyOnly => {
                    self.state.pending_save = None;
                    let is_reader = pending.account == READER_KEY_ACCOUNT;
                    match self.state.view {
                        View::Onboarding => {
                            let ob = &mut self.state.onboarding;
                            let state = if is_reader {
                                &mut ob.reader
                            } else {
                                &mut ob.web
                            };
                            state.saved = true;
                            state.error = None;
                        }
                        View::Settings => {
                            let st = &mut self.state.settings;
                            let state = if is_reader {
                                &mut st.reader
                            } else {
                                &mut st.web
                            };
                            state.saved = true;
                            state.error = None;
                        }
                        _ => {}
                    }
                }
                SaveFlow::OnboardingFinish => {
                    self.state.onboarding.key_saved = true;
                    self.state.pending_save = Some(PendingSave {
                        flow: pending.flow,
                        account: String::new(),
                    });
                    let config = self.state.onboarding.draft_config(&self.config);
                    self.apply_config(config, true);
                }
                SaveFlow::SettingsProviders => {
                    self.state.settings.key_saved = true;
                    self.state.pending_save = Some(PendingSave {
                        flow: pending.flow,
                        account: String::new(),
                    });
                    self.commit_settings_providers();
                }
                _ => {}
            },
            Err(msg) => {
                self.state.pending_save = None;
                match pending.flow {
                    SaveFlow::ToolKeyOnly => {
                        let is_reader = pending.account == READER_KEY_ACCOUNT;
                        match self.state.view {
                            View::Onboarding => {
                                let ob = &mut self.state.onboarding;
                                if is_reader {
                                    ob.reader.error = Some(msg);
                                } else {
                                    ob.web.error = Some(msg);
                                }
                            }
                            View::Settings => {
                                let st = &mut self.state.settings;
                                if is_reader {
                                    st.reader.error = Some(msg);
                                } else {
                                    st.web.error = Some(msg);
                                }
                            }
                            _ => {}
                        }
                    }
                    SaveFlow::OnboardingFinish => {
                        self.state.onboarding.saving = false;
                        self.state.onboarding.keyring_error = Some(msg);
                    }
                    SaveFlow::SettingsProviders => {
                        self.state.settings.saving = false;
                        self.state.settings.keyring_error = Some(msg);
                    }
                    _ => {}
                }
            }
        }
    }

    fn on_reconfigured(&mut self, provider_id: String, model: String) {
        self.provider_id = provider_id;
        self.model = model;
        let flow = self.state.pending_save.take().map(|p| p.flow);
        self.clear_saving();
        match flow {
            Some(SaveFlow::OnboardingFinish) => {
                self.state.transcript.clear();
                self.state.error = None;
                self.set_view(View::Chat);
                self.state.focus_input = true;
                self.state.scroll_to_bottom = true;
                log::info!("onboarding complete; chat ready");
            }
            Some(
                SaveFlow::SettingsProviders | SaveFlow::SettingsTools | SaveFlow::SettingsGeneral,
            ) => {
                // Refresh the draft from the saved config, keeping the tab
                // and selection, then re-probe key sources.
                let tab = self.state.settings.tab;
                let selected = self.state.settings.selected.clone();
                self.state.settings = SettingsState::from_config(&self.config);
                self.state.settings.tab = tab;
                self.state.settings.selected =
                    if self.state.settings.draft.providers.contains_key(&selected) {
                        selected
                    } else {
                        self.config.active_provider.clone()
                    };
                self.state.settings.notice = Some("Saved".to_string());
                self.probe_settings_key();
                self.probe_tool_key();
            }
            _ => {}
        }
    }

    // ---- frame plumbing ----

    fn drain_commands(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.commands.try_recv() {
            match cmd.as_str() {
                "toggle" => self.toggle(ctx),
                "show" => self.show(ctx),
                "quit" => self.quit(ctx),
                other => log::warn!("ignoring unknown instance command: {other:?}"),
            }
        }
    }

    /// Drain pending worker events. Public so headless smoke tests can pump
    /// the event loop without an eframe frame.
    pub fn drain_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.on_worker_event(event);
        }
    }

    fn on_worker_event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::Ready { cancel } => self.state.cancel = Some(cancel),
            WorkerEvent::SessionCreated { session_id } => {
                self.state.session_id = Some(session_id);
                self.state.focus_input = true;
            }
            WorkerEvent::Agent { turn, event } => {
                // Ignore stale turns (after Ctrl+N / session switch).
                if turn != self.state.active_turn || !self.state.streaming {
                    return;
                }
                let transcript = &mut self.state.transcript;
                match event {
                    AgentEvent::AssistantDelta(text) => {
                        self.state.retry_status = None;
                        state::append_delta(transcript, &text);
                    }
                    AgentEvent::ToolStarted {
                        name,
                        summary,
                        args,
                    } => {
                        self.state.retry_status = None;
                        state::tool_started(transcript, &name, &summary, &args);
                    }
                    AgentEvent::ToolFinished {
                        name,
                        summary,
                        ok,
                        result,
                    } => {
                        self.state.retry_status = None;
                        state::tool_finished(transcript, &name, &summary, ok, &result);
                    }
                    AgentEvent::Retry { attempt, reason } => {
                        // Streaming duplication guard: drop the failed
                        // attempt's partial text; the next attempt re-streams
                        // it. Show a transient "retrying (n/3)…" note.
                        state::retry_reset(transcript);
                        self.state.retry_status = Some(format!(
                            "retrying ({}/{})…",
                            attempt + 1,
                            crate::agent::MAX_PROVIDER_ATTEMPTS
                        ));
                        log::info!("turn {turn}: attempt {attempt} failed ({reason}); retrying");
                    }
                    AgentEvent::Done { full_text } => {
                        self.state.retry_status = None;
                        state::finalize(transcript, Some(&full_text));
                    }
                    AgentEvent::Error(msg) => {
                        self.state.retry_status = None;
                        state::finalize(transcript, None);
                        self.state.error = Some(msg);
                    }
                    AgentEvent::Compacted {
                        messages_summarized,
                        freed_tokens_estimate,
                        summary,
                    } => {
                        let note = format!(
                            "Compacted conversation — summarized {messages_summarized} earlier \
                             messages (~{freed_tokens_estimate} tokens freed)."
                        );
                        state::push_compaction(transcript, &note, &summary);
                    }
                    AgentEvent::Note(text) => {
                        state::push_note(transcript, &text);
                    }
                }
            }
            WorkerEvent::TurnEnded { turn, error } => {
                if turn != self.state.active_turn {
                    return;
                }
                self.state.streaming = false;
                self.state.active_turn = 0;
                self.state.retry_status = None;
                state::finalize(&mut self.state.transcript, None);
                if let Some(err) = error {
                    // User-initiated cancellation is not an error banner.
                    if !err.contains("cancelled") && self.state.error.is_none() {
                        self.state.error = Some(err);
                    }
                }
            }
            WorkerEvent::SessionsListed(rows) => {
                self.state.history = rows;
                self.state.history_loaded = true;
            }
            WorkerEvent::SessionLoaded { session_id, rows } => {
                self.state.transcript = state::transcript_from_rows(&rows);
                self.state.session_id = Some(session_id);
                self.state.view = View::Chat;
                self.state.streaming = false;
                self.state.active_turn = 0;
                self.state.error = None;
                self.state.retry_status = None;
                self.state.focus_input = true;
                self.state.scroll_to_bottom = true;
            }
            WorkerEvent::SessionDeleted(id) => {
                if self.state.session_id == Some(id) {
                    self.new_session();
                }
            }
            WorkerEvent::AllCleared => {
                if self.state.session_id.is_some() {
                    self.new_session();
                }
            }
            WorkerEvent::Reconfigured { provider_id, model } => {
                self.on_reconfigured(provider_id, model);
            }
            WorkerEvent::ModelsResult { token, result } => {
                // Stale listings (view switch / newer request) are dropped.
                if token != self.state.models_token {
                    return;
                }
                let (status, models) = match result {
                    Ok(list) => (format!("OK — {} models", list.len()), Some(list)),
                    Err(e) => (e, None),
                };
                match self.state.view {
                    View::Onboarding => {
                        let ob = &mut self.state.onboarding;
                        ob.models_busy = false;
                        ob.models_status = Some(status);
                        if let Some(models) = models {
                            ob.models = models;
                        }
                    }
                    View::Settings => {
                        let st = &mut self.state.settings;
                        st.models_busy = false;
                        st.models_status = Some(status);
                        if let Some(models) = models {
                            st.models = models;
                        }
                    }
                    _ => {}
                }
            }
            WorkerEvent::KeySaved { account, result } => self.on_key_saved(account, result),
            WorkerEvent::KeyDeleted { account, result } => match result {
                Ok(()) => {
                    match self.state.view {
                        View::Onboarding => {
                            let ob = &mut self.state.onboarding;
                            if account == provider_account(&ob.provider_id) {
                                ob.key_saved = false;
                                ob.key_source = None;
                            } else if account == READER_KEY_ACCOUNT {
                                ob.reader.saved = false;
                                ob.reader.present = false;
                            } else if account == tool_account(&ob.tools.web_search.provider) {
                                ob.web.saved = false;
                                ob.web.present = false;
                            }
                        }
                        View::Settings => {
                            let st = &mut self.state.settings;
                            if account == provider_account(&st.selected) {
                                st.key_saved = false;
                                st.key_source = None;
                            } else if account == READER_KEY_ACCOUNT {
                                st.reader.saved = false;
                                st.reader.present = false;
                            } else if account == tool_account(&st.draft.tools.web_search.provider) {
                                st.web.saved = false;
                                st.web.present = false;
                            }
                        }
                        _ => {}
                    }
                    self.probe_tool_key();
                }
                Err(msg) => self.view_error(msg),
            },
            WorkerEvent::KeyProbed { account, present } => match self.state.view {
                View::Onboarding => {
                    let ob = &mut self.state.onboarding;
                    if account == READER_KEY_ACCOUNT {
                        match present {
                            Ok(p) => ob.reader.present = p,
                            Err(e) => ob.reader.error = Some(e),
                        }
                    } else if account == tool_account(&ob.tools.web_search.provider) {
                        match present {
                            Ok(p) => ob.web.present = p,
                            Err(e) => ob.web.error = Some(e),
                        }
                    }
                }
                View::Settings => {
                    let st = &mut self.state.settings;
                    if account == READER_KEY_ACCOUNT {
                        match present {
                            Ok(p) => st.reader.present = p,
                            Err(e) => st.reader.error = Some(e),
                        }
                    } else if account == tool_account(&st.draft.tools.web_search.provider) {
                        match present {
                            Ok(p) => st.web.present = p,
                            Err(e) => st.web.error = Some(e),
                        }
                    }
                }
                _ => {}
            },
            WorkerEvent::ProviderKeyProbed {
                provider_id,
                source,
            } => match self.state.view {
                View::Onboarding if self.state.onboarding.provider_id == provider_id => {
                    self.state.onboarding.key_source = source.ok();
                }
                View::Settings if self.state.settings.selected == provider_id => {
                    self.state.settings.key_source = source.ok();
                }
                _ => {}
            },
            WorkerEvent::Failed(msg) => {
                if self.state.pending_save.take().is_some()
                    || self.state.onboarding.saving
                    || self.state.settings.saving
                {
                    self.clear_saving();
                    self.view_error(msg);
                } else {
                    self.state.error = Some(msg);
                }
            }
            WorkerEvent::Stopped => self.worker_stopped = true,
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let (esc, new, hist, settings, quit, copy) = ctx.input(|i| {
            let cmd = i.modifiers.command;
            (
                i.key_pressed(egui::Key::Escape),
                cmd && i.key_pressed(egui::Key::N),
                cmd && i.key_pressed(egui::Key::H),
                cmd && i.key_pressed(egui::Key::Comma),
                cmd && i.key_pressed(egui::Key::Q),
                cmd && i.key_pressed(egui::Key::C),
            )
        });
        if esc {
            if self.state.confirm_clear_all {
                self.state.confirm_clear_all = false;
            } else if self.state.view == View::Settings {
                self.close_settings();
            } else if self.state.view == View::History {
                self.state.view = View::Chat;
                self.state.focus_input = true;
            } else {
                self.hide(ctx);
            }
        }
        if new {
            self.new_session();
        }
        if hist {
            if self.state.view == View::History {
                self.state.view = View::Chat;
                self.state.focus_input = true;
            } else {
                self.open_history();
            }
        }
        if settings {
            if self.state.view == View::Settings {
                self.close_settings();
            } else {
                self.open_settings();
            }
        }
        if quit {
            self.quit(ctx);
        }
        if copy {
            self.copy_fallback(ctx);
        }
    }

    /// Ctrl+C: copy the selection, else the last answer. A selection in the
    /// prompt box (or in a selectable label) is copied natively by egui
    /// during the UI pass, which runs after this and wins over the fallback.
    fn copy_fallback(&mut self, ctx: &egui::Context) {
        let input_selection = egui::TextEdit::load_state(ctx, chat::input_id())
            .and_then(|s| s.cursor.char_range())
            .is_some_and(|range| !range.is_empty());
        if input_selection {
            return;
        }
        if let Some(text) = self.state.last_answer() {
            ctx.copy_text(text.to_string());
        }
    }

    /// One-time startup diagnostics: the display backend winit actually chose
    /// and the GL version (proves X11 forcing and GL init worked).
    fn log_backend(&self, frame: &eframe::Frame) {
        use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
        let backend = match frame.display_handle().map(|h| h.as_raw()) {
            Ok(RawDisplayHandle::Wayland(_)) => "wayland",
            Ok(RawDisplayHandle::Xlib(_)) | Ok(RawDisplayHandle::Xcb(_)) => "x11",
            Ok(_) => "other",
            Err(_) => "unknown",
        };
        log::info!("display backend: {backend}");
        if let Some(gl) = frame.gl() {
            // SAFETY: plain glGet string query, no GL state mutation.
            let version = unsafe {
                use eframe::glow::HasContext;
                gl.get_parameter_string(eframe::glow::VERSION)
            };
            log::info!("GL version: {version}");
        }
    }
}

impl eframe::App for KeyAiApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if !self.logged_backend {
            self.log_backend(frame);
            self.logged_backend = true;
        }
        self.drain_commands(ctx);
        self.drain_events();
        // General settings that apply without a restart: theme, warm window,
        // and the always-on-top window level.
        let theme = Theme::from_config(&self.config.app.theme);
        if theme != self.theme {
            self.theme = theme;
            theme::apply(ctx, theme);
        }
        let level = window_level(self.config.app.always_on_top);
        if level != self.window_level {
            self.window_level = level;
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
            log::info!("window level changed to {level:?}");
        }
        if let Some(deadline) = self.level_reassert_until {
            if Instant::now() < deadline {
                // Re-send until the WM has certainly mapped the window; keep
                // frames ticking so an idle popup still covers the window.
                ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
                ctx.request_repaint_after(Duration::from_millis(16));
            } else {
                self.level_reassert_until = None;
            }
        }
        self.state.warm_minutes = self.config.app.warm_minutes;
        if !self.quitting && self.state.warm_expired(Instant::now()) {
            log::info!(
                "warm window ({} min) expired; persisting and quitting",
                self.state.warm_minutes
            );
            self.quit(ctx);
        }
        if self.state.visible {
            self.handle_shortcuts(ctx);
        } else {
            // Keep logic ticking while hidden so warm expiry fires on time
            // even with no input events (stream events also wake us).
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let panel = self.theme.panel_frame();
        egui::CentralPanel::default()
            .frame(panel)
            .show(ui, |ui| match self.state.view {
                View::Chat => chat::render(ui, self),
                View::History => history::render(ui, self),
                View::Settings => settings::render(ui, self),
                View::Onboarding => onboarding::render(ui, self),
            });
    }

    /// Transparent clear so the rounded panel corners show the desktop.
    /// If the GL config lacks alpha, eframe logs a warning and falls back to
    /// an opaque window (surfaced by our stderr logger).
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_stream();
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerRequest::Shutdown);
        }
        // Wait (bounded) for the worker to drop the agent, which closes the
        // SQLite connection and checkpoints the WAL. `Stopped` may already
        // have been drained by logic(); a disconnected channel also means
        // the worker finished. If a network read is stuck, detach instead of
        // hanging the exit: committed messages are already durable in the
        // WAL and recover on next open.
        let mut stopped = self.worker_stopped;
        if !stopped {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match self.events.recv_timeout(remaining) {
                    Ok(WorkerEvent::Stopped) => {
                        stopped = true;
                        break;
                    }
                    Ok(_) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        stopped = true;
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                }
            }
        }
        if stopped {
            if let Some(handle) = self.worker_handle.take() {
                let _ = handle.join();
            }
            log::info!("agent worker stopped; storage closed");
        } else {
            self.worker_handle.take();
            log::warn!("agent worker did not stop within 3s; detaching (WAL is crash-safe)");
        }
    }
}

/// Storage selection for a config: retention 0 means in-memory only.
fn db_path_for(config: &Config) -> Option<PathBuf> {
    if config.app.session_retention_days == 0 {
        None
    } else {
        crate::paths::db_file().ok()
    }
}

/// Keyring account for a web-search adapter key.
pub(crate) fn tool_account(provider: &str) -> String {
    format!("tool:web_search:{provider}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::InMemoryStore;
    use crate::testutil::{env_lock, EnvGuard};

    #[test]
    fn window_level_maps_always_on_top_flag() {
        assert_eq!(window_level(true), egui::WindowLevel::AlwaysOnTop);
        assert_eq!(window_level(false), egui::WindowLevel::Normal);
    }

    #[test]
    fn show_reasserts_window_level_from_config() {
        let _lock = env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::new(&["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"]);
        std::env::set_var("XDG_CONFIG_HOME", tmp.path().join("cfg"));
        std::env::set_var("XDG_DATA_HOME", tmp.path().join("data"));
        std::env::set_var("XDG_STATE_HOME", tmp.path().join("state"));

        let ctx = egui::Context::default();
        let (_cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let mut app = KeyAiApp::new_headless(
            &ctx,
            Config::default(),
            "openrouter".to_string(),
            None,
            cmd_rx,
            Arc::new(InMemoryStore::new()),
        );
        assert_eq!(app.window_level, egui::WindowLevel::AlwaysOnTop);

        // Viewport commands accumulate on the (pass-less) headless context;
        // slice off what each action appended.
        let commands_since =
            |ctx: &egui::Context, from: usize| ctx.viewport(|v| v.commands[from..].to_vec());

        // hide → show reasserts AlwaysOnTop alongside Visible(true)+Focus.
        app.hide(&ctx);
        let n = ctx.viewport(|v| v.commands.len());
        app.show(&ctx);
        let cmds = commands_since(&ctx, n);
        assert!(cmds.contains(&ViewportCommand::WindowLevel(
            egui::WindowLevel::AlwaysOnTop
        )));
        assert!(cmds.contains(&ViewportCommand::Visible(true)));
        assert!(cmds.contains(&ViewportCommand::Focus));
        // The map request must precede the level message: mutter ignores
        // _NET_WM_STATE for unmapped windows.
        let visible = cmds
            .iter()
            .position(|c| *c == ViewportCommand::Visible(true))
            .unwrap();
        let level_cmd = cmds
            .iter()
            .position(|c| matches!(c, ViewportCommand::WindowLevel(_)))
            .unwrap();
        assert!(visible < level_cmd);

        // With the flag off, show reasserts Normal instead.
        app.config.app.always_on_top = false;
        app.hide(&ctx);
        let n = ctx.viewport(|v| v.commands.len());
        app.show(&ctx);
        let cmds = commands_since(&ctx, n);
        assert!(cmds.contains(&ViewportCommand::WindowLevel(egui::WindowLevel::Normal)));
        assert!(!cmds.contains(&ViewportCommand::WindowLevel(
            egui::WindowLevel::AlwaysOnTop
        )));
    }
}
