//! BYOP onboarding wizard (M5): Welcome → Provider → Tools → Done.
//!
//! Shown on cold start when no usable provider/key exists. The state is
//! egui-free and the readiness rule lives in [`super::setup`], so the flow
//! is unit-testable; rendering clones the state per frame (the history-view
//! pattern) so widget closures and app actions never fight the borrow
//! checker. All keyring/network work goes through the worker.

use eframe::egui::{self, RichText};

use crate::config::{Config, ProviderProfile, ToolsConfig};

use super::presets::{self, PRESETS};
use super::settings::WebKeyState;
use super::setup::{self, KeySource};
use super::KeyAiApp;

/// Wizard steps, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Provider,
    Tools,
    Done,
}

impl Step {
    fn index(self) -> usize {
        match self {
            Self::Welcome => 0,
            Self::Provider => 1,
            Self::Tools => 2,
            Self::Done => 3,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::Provider => "Provider",
            Self::Tools => "Tools",
            Self::Done => "Done",
        }
    }
}

/// All onboarding state. Secret inputs are never logged; `Debug` is derived
/// but the struct is only ever debug-printed in tests with fake values.
#[derive(Debug, Clone)]
pub struct OnboardingState {
    pub step: Step,
    /// Config provider id this wizard will create/overwrite.
    pub provider_id: String,
    pub preset_id: String,
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    /// Typed API key (pending storage; never logged).
    pub key_input: String,
    pub show_key: bool,
    /// The keyring write succeeded this session.
    pub key_saved: bool,
    /// Probed key source (env/keyring/config), if known.
    pub key_source: Option<KeySource>,
    /// Last keyring failure; shows the env/insecure fallback choices.
    pub keyring_error: Option<String>,
    /// Fallback (a): rely on an environment variable, store nothing.
    pub use_env_fallback: bool,
    /// Fallback (b): explicit opt-in to the plaintext config file.
    pub insecure_fallback: bool,
    pub models: Vec<String>,
    pub model_filter: String,
    pub models_busy: bool,
    pub models_status: Option<String>,
    /// Tools draft, saved into the config on finish.
    pub tools: ToolsConfig,
    pub web: WebKeyState,
    /// web_fetch reader key (keyring account `tool:web_fetch:reader`).
    pub reader: WebKeyState,
    pub new_root: String,
    pub saving: bool,
    pub error: Option<String>,
}

impl Default for OnboardingState {
    fn default() -> Self {
        let profile = presets::profile_for("openrouter");
        Self {
            step: Step::Welcome,
            provider_id: "openrouter".to_string(),
            preset_id: "openrouter".to_string(),
            base_url: profile.base_url,
            model: profile.model,
            api_key_env: profile.api_key_env,
            key_input: String::new(),
            show_key: false,
            key_saved: false,
            key_source: None,
            keyring_error: None,
            use_env_fallback: false,
            insecure_fallback: false,
            models: Vec::new(),
            model_filter: String::new(),
            models_busy: false,
            models_status: None,
            tools: ToolsConfig::default(),
            web: WebKeyState::default(),
            reader: WebKeyState::default(),
            new_root: String::new(),
            saving: false,
            error: None,
        }
    }
}

impl OnboardingState {
    /// Prefill from the existing config so a returning user edits their
    /// setup instead of starting from scratch.
    pub fn from_config(config: &Config) -> Self {
        let mut state = Self::default();
        if let Some(profile) = config.providers.get(&config.active_provider) {
            state.provider_id = config.active_provider.clone();
            state.preset_id = if presets::preset(&profile.preset).is_some() {
                profile.preset.clone()
            } else {
                "custom".to_string()
            };
            state.base_url = profile.base_url.clone();
            state.model = profile.model.clone();
            state.api_key_env = profile.api_key_env.clone();
            state.insecure_fallback = profile.api_key.is_some();
        }
        state.tools = config.tools.clone();
        state
    }

    /// The profile this wizard would save (key choice applied, trimmed).
    pub fn draft_profile(&self) -> ProviderProfile {
        let mut profile = ProviderProfile {
            preset: self.preset_id.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key_env: self.api_key_env.clone(),
            ..ProviderProfile::default()
        };
        setup::apply_key_choice(&mut profile, &self.key_input, self.insecure_fallback);
        setup::sanitize_profile(&mut profile);
        profile
    }

    /// The full config this wizard would save: provider inserted/overwritten,
    /// made active, tools draft applied. Everything else is preserved.
    pub fn draft_config(&self, base: &Config) -> Config {
        let mut config = base.clone();
        config
            .providers
            .insert(self.provider_id.clone(), self.draft_profile());
        config.active_provider = self.provider_id.clone();
        config.tools = self.tools.clone();
        config
    }

    /// Env var currently supplying a key (cheap env read, UI-thread safe).
    pub fn env_var(&self) -> Option<String> {
        setup::env_key_var(&self.provider_id, self.api_key_env.as_deref(), true)
    }

    /// The var to suggest for the "use environment variable" fallback.
    pub fn suggested_env(&self) -> String {
        self.api_key_env
            .clone()
            .unwrap_or_else(|| presets::suggested_env_var(&self.preset_id))
    }

    fn stored_key(&self) -> bool {
        self.key_saved || self.key_source.as_ref().is_some_and(KeySource::present)
    }

    /// Whether Save & finish (and leaving the provider step) is allowed.
    pub fn ready(&self) -> bool {
        setup::provider_step_complete(
            presets::needs_key(&self.preset_id),
            &self.base_url,
            &self.model,
            &self.key_input,
            self.env_var().is_some(),
            self.stored_key(),
        )
    }
}

/// Apply a preset selection: fill URL/model/env, pick a config id (reuse
/// the preset's slot when it already holds that preset, else uniquify),
/// and reset key/model transient state.
pub fn select_preset(state: &mut OnboardingState, config: &Config, id: &str) {
    state.preset_id = id.to_string();
    let profile = presets::profile_for(id);
    state.base_url = profile.base_url;
    state.model = profile.model;
    state.api_key_env = profile.api_key_env;
    state.provider_id = match config.providers.get(id) {
        Some(existing) if existing.preset == id => id.to_string(),
        _ => setup::unique_provider_id(&config.providers, id),
    };
    state.key_saved = false;
    state.key_source = None;
    state.keyring_error = None;
    state.use_env_fallback = false;
    state.insecure_fallback = false;
    state.models.clear();
    state.models_status = None;
    state.model_filter.clear();
}

/// Actions that need the app (channels) after the state clone is written back.
enum Action {
    FetchModels,
    Probe,
    DeleteKey,
    Finish,
    Skip,
}

pub fn render(ui: &mut egui::Ui, app: &mut KeyAiApp) {
    let theme = app.theme;
    let mut state = app.state.onboarding.clone();
    let mut action: Option<Action> = None;

    ui.horizontal(|ui| {
        ui.label(RichText::new("KeyAI setup").size(15.0).strong());
        ui.label(
            RichText::new(format!(
                "Step {} of 4 · {}",
                state.step.index() + 1,
                state.step.title()
            ))
            .small()
            .color(theme.muted()),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("Skip for now").clicked() {
                action = Some(Action::Skip);
            }
        });
    });
    ui.add_space(8.0);

    egui::ScrollArea::vertical()
        .id_salt("keyai-onboarding")
        .show(ui, |ui| match state.step {
            Step::Welcome => welcome(ui, &mut state, app.config.app.session_retention_days),
            Step::Provider => provider(ui, &mut state, &app.config, theme, &mut action),
            Step::Tools => tools(ui, app, &mut state),
            Step::Done => done(ui, &mut state, theme, &mut action),
        });

    app.state.onboarding = state;
    match action {
        Some(Action::FetchModels) => app.fetch_onboarding_models(),
        Some(Action::Probe) => app.probe_onboarding_key(),
        Some(Action::DeleteKey) => app.delete_onboarding_key(),
        Some(Action::Finish) => app.finish_onboarding(),
        Some(Action::Skip) => app.skip_onboarding(),
        None => {}
    }
}

fn welcome(ui: &mut egui::Ui, state: &mut OnboardingState, retention_days: u32) {
    ui.add_space(12.0);
    ui.label(RichText::new("Welcome to KeyAI").size(22.0).strong());
    ui.add_space(8.0);
    ui.label("A popup AI assistant for your desktop. Bring your own provider and key.");
    ui.add_space(8.0);
    let privacy = if retention_days == 0 {
        "No telemetry. Sessions are in-memory only (retention is 0 days). You bring your own provider/key.".to_string()
    } else {
        format!(
            "No telemetry. Sessions stay on this device for {retention_days} days. You bring your own provider/key."
        )
    };
    ui.label(RichText::new(privacy).small());
    ui.add_space(16.0);
    if ui.button("Get started").clicked() {
        state.step = Step::Provider;
    }
}

fn provider(
    ui: &mut egui::Ui,
    state: &mut OnboardingState,
    config: &Config,
    theme: super::theme::Theme,
    action: &mut Option<Action>,
) {
    ui.label(RichText::new("Choose your provider").size(16.0).strong());
    ui.add_space(6.0);

    // Preset dropdown: fills base URL + suggested model + key requirement.
    let mut picked: Option<&'static str> = None;
    let label = presets::preset(&state.preset_id)
        .map(|p| p.label)
        .unwrap_or("Custom");
    egui::ComboBox::from_id_salt("keyai-ob-preset")
        .selected_text(label)
        .show_ui(ui, |ui| {
            for p in PRESETS {
                if ui
                    .selectable_value(&mut state.preset_id, p.id.to_string(), p.label)
                    .clicked()
                {
                    picked = Some(p.id);
                }
            }
        });
    if let Some(id) = picked {
        select_preset(state, config, id);
        *action = Some(Action::Probe);
    }
    ui.add_space(6.0);

    ui.horizontal(|ui| {
        ui.label("Base URL");
        ui.add(
            egui::TextEdit::singleline(&mut state.base_url)
                .desired_width(f32::INFINITY)
                .hint_text("https://…/v1"),
        );
    });
    ui.add_space(4.0);
    model_row(ui, state, "keyai-ob", action);
    ui.add_space(8.0);

    if presets::needs_key(&state.preset_id) {
        key_section(ui, state, theme, action);
    } else {
        ui.label(
            RichText::new("This preset needs no API key (local or custom endpoint).")
                .small()
                .color(theme.muted()),
        );
    }

    ui.add_space(12.0);
    ui.horizontal(|ui| {
        if ui.button("← Back").clicked() {
            state.step = Step::Welcome;
        }
        let ready = state.ready();
        if ui
            .add_enabled(ready, egui::Button::new("Next: Tools →"))
            .clicked()
        {
            state.step = Step::Tools;
        }
        if !ready {
            ui.label(
                RichText::new("Fill in the base URL, model, and key to continue.")
                    .small()
                    .color(theme.muted()),
            );
        }
    });
}

/// Model text field + filterable fetched-model dropdown + fetch/test buttons.
/// Shared shape with the settings editor (separate ids via `salt`).
fn model_row(
    ui: &mut egui::Ui,
    state: &mut OnboardingState,
    salt: &str,
    action: &mut Option<Action>,
) {
    ui.horizontal(|ui| {
        ui.label("Model");
        ui.add(
            egui::TextEdit::singleline(&mut state.model)
                .desired_width(280.0)
                .hint_text("model id (type or pick)"),
        );
        if !state.models.is_empty() {
            let filtered = setup::filter_models(&state.models, &state.model_filter);
            egui::ComboBox::from_id_salt(format!("{salt}-model-pick"))
                .selected_text("Pick…")
                .show_ui(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Filter");
                        ui.text_edit_singleline(&mut state.model_filter);
                    });
                    egui::ScrollArea::vertical()
                        .id_salt(format!("{salt}-model-list"))
                        .max_height(180.0)
                        .show(ui, |ui| {
                            for m in &filtered {
                                ui.selectable_value(&mut state.model, m.clone(), m);
                            }
                            if filtered.is_empty() {
                                ui.label("no match");
                            }
                        });
                });
        }
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!state.models_busy, egui::Button::new("Fetch models"))
            .clicked()
        {
            *action = Some(Action::FetchModels);
        }
        if ui
            .add_enabled(!state.models_busy, egui::Button::new("Test connection"))
            .clicked()
        {
            *action = Some(Action::FetchModels);
        }
        if state.models_busy {
            ui.spinner();
        }
    });
    if let Some(status) = &state.models_status {
        let ok = status.starts_with("OK");
        let color = if ok {
            theme_ok(ui)
        } else {
            ui.style().visuals.error_fg_color
        };
        ui.label(RichText::new(status).small().color(color));
    }
}

fn theme_ok(ui: &egui::Ui) -> egui::Color32 {
    // GNOME green, readable on both themes.
    if ui.style().visuals.dark_mode {
        egui::Color32::from_rgb(0x8f, 0xc7, 0x8f)
    } else {
        egui::Color32::from_rgb(0x2e, 0x7d, 0x32)
    }
}

fn key_section(
    ui: &mut egui::Ui,
    state: &mut OnboardingState,
    theme: super::theme::Theme,
    action: &mut Option<Action>,
) {
    if let Some(var) = state.env_var() {
        ui.label(
            RichText::new(format!(
                "Found {var} in the environment — you can leave the key empty."
            ))
            .small()
            .color(theme.muted()),
        );
        ui.add_space(4.0);
    }

    if state.key_saved {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "✓ Key saved ({})",
                    setup::mask_secret(&state.key_input)
                ))
                .small(),
            );
            if ui.small_button("Replace").clicked() {
                state.key_saved = false;
                state.key_input.clear();
            }
            if ui.small_button("Delete").clicked() {
                *action = Some(Action::DeleteKey);
            }
        });
    } else {
        ui.horizontal(|ui| {
            ui.label("API key");
            ui.add(
                egui::TextEdit::singleline(&mut state.key_input)
                    .password(!state.show_key)
                    .desired_width(300.0)
                    .hint_text("paste your key"),
            );
            if ui
                .small_button(if state.show_key { "Hide" } else { "Show" })
                .clicked()
            {
                state.show_key = !state.show_key;
            }
        });
        ui.label(
            RichText::new("Stored in the OS keyring when you finish — never in logs.")
                .small()
                .color(theme.muted()),
        );
    }

    // Fallback choices appear after a keyring failure (or when the config
    // already carries an insecure key from a previous setup).
    if state.keyring_error.is_some() || state.insecure_fallback {
        ui.add_space(6.0);
        theme.error_frame().show(ui, |ui| {
            if let Some(err) = &state.keyring_error {
                ui.label(
                    RichText::new(format!("Could not store the key in the OS keyring: {err}"))
                        .small()
                        .color(theme.danger()),
                );
                ui.label(RichText::new("Pick a fallback:").small());
            }
            let var = state.suggested_env();
            if ui
                .small_button(format!("Use environment variable ({var})"))
                .clicked()
            {
                state.use_env_fallback = true;
            }
            if state.use_env_fallback {
                ui.label(
                    RichText::new(format!(
                        "Export {var} before launching KeyAI; nothing will be stored."
                    ))
                    .small(),
                );
            }
            ui.checkbox(
                &mut state.insecure_fallback,
                "Store in the config file (less secure)",
            );
            if state.insecure_fallback {
                ui.label(
                    RichText::new("The key is written to config.toml (file mode 0600).")
                        .small()
                        .color(theme.danger()),
                );
            }
        });
    }
}

fn tools(ui: &mut egui::Ui, app: &mut KeyAiApp, state: &mut OnboardingState) {
    ui.label(RichText::new("Tools").size(16.0).strong());
    ui.label(
        RichText::new("The assistant can use these on your machine. Everything stays local.")
            .small()
            .color(app.theme.muted()),
    );
    ui.add_space(6.0);
    let mut tools = state.tools.clone();
    let mut web = state.web.clone();
    let mut reader = state.reader.clone();
    let mut new_root = state.new_root.clone();
    super::settings::tools_editor(
        ui,
        app,
        &mut tools,
        &mut web,
        &mut reader,
        &mut new_root,
        "ob",
    );
    state.tools = tools;
    state.web = web;
    state.reader = reader;
    state.new_root = new_root;
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        if ui.button("← Back").clicked() {
            state.step = Step::Provider;
        }
        if ui.button("Next: Done →").clicked() {
            state.step = Step::Done;
        }
    });
}

fn done(
    ui: &mut egui::Ui,
    state: &mut OnboardingState,
    theme: super::theme::Theme,
    action: &mut Option<Action>,
) {
    ui.label(RichText::new("Ready to go").size(16.0).strong());
    ui.add_space(6.0);
    let preset_label = presets::preset(&state.preset_id)
        .map(|p| p.label)
        .unwrap_or("Custom");
    ui.label(format!("Provider: {preset_label} ({})", state.provider_id));
    ui.label(format!("Model: {}", state.model));
    let key_line = if let Some(var) = state.env_var() {
        format!("Key: from environment ({var})")
    } else if state.key_saved {
        "Key: stored in the OS keyring".to_string()
    } else if state.insecure_fallback && !state.key_input.trim().is_empty() {
        "Key: stored in the config file (less secure)".to_string()
    } else if state.stored_key() {
        format!(
            "Key: {}",
            state
                .key_source
                .as_ref()
                .map(KeySource::label)
                .unwrap_or_default()
        )
    } else if presets::needs_key(&state.preset_id) {
        "Key: missing — go back and add one".to_string()
    } else {
        "Key: not needed".to_string()
    };
    ui.label(key_line);
    let mut enabled: Vec<&str> = Vec::new();
    if state.tools.web_search.enabled {
        enabled.push("web_search");
    }
    if state.tools.web_fetch.enabled {
        enabled.push("web_fetch");
    }
    if state.tools.file_search.enabled {
        enabled.push("file_search");
    }
    if state.tools.read_file.enabled {
        enabled.push("read_file");
    }
    ui.label(format!(
        "Tools: {}",
        if enabled.is_empty() {
            "none".to_string()
        } else {
            enabled.join(", ")
        }
    ));
    ui.add_space(8.0);
    if let Some(err) = &state.error {
        theme.error_frame().show(ui, |ui| {
            ui.label(RichText::new(err).small().color(theme.danger()));
        });
        ui.add_space(8.0);
    }
    ui.horizontal(|ui| {
        if ui.button("← Back").clicked() {
            state.step = Step::Tools;
        }
        if ui
            .add_enabled(
                state.ready() && !state.saving,
                egui::Button::new("Save & finish"),
            )
            .clicked()
        {
            *action = Some(Action::Finish);
        }
        if state.saving {
            ui.spinner();
            ui.label(RichText::new("Saving…").small().color(theme.muted()));
        }
    });
    if !state.ready() {
        ui.label(
            RichText::new("The provider step is incomplete — go back to fix it.")
                .small()
                .color(theme.muted()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_config_prefills_active_provider() {
        let mut config = Config::default();
        config.providers.get_mut("openrouter").unwrap().model = "my-model".into();
        config.tools.web_search.enabled = false;
        let state = OnboardingState::from_config(&config);
        assert_eq!(state.provider_id, "openrouter");
        assert_eq!(state.preset_id, "openrouter");
        assert_eq!(state.model, "my-model");
        assert!(!state.tools.web_search.enabled);
        assert_eq!(state.step, Step::Welcome);
    }

    #[test]
    fn draft_config_is_valid_and_sets_active() {
        let base = Config::default();
        let mut state = OnboardingState::from_config(&base);
        state.provider_id = "groq".into();
        state.preset_id = "groq".into();
        state.base_url = "https://api.groq.com/openai/v1".into();
        state.model = "llama-3.3-70b".into();
        state.key_input = "sk-test".into();
        state.tools.read_file.enabled = false;
        let config = state.draft_config(&base);
        config.validate().unwrap();
        assert_eq!(config.active_provider, "groq");
        assert_eq!(config.providers["groq"].model, "llama-3.3-70b");
        // Keyring is the default destination: no plaintext in the config.
        assert_eq!(config.providers["groq"].api_key, None);
        assert!(!config.tools.read_file.enabled);
        // Untouched settings survive.
        assert_eq!(config.app.warm_minutes, base.app.warm_minutes);
    }

    #[test]
    fn insecure_fallback_writes_the_key_to_config() {
        let base = Config::default();
        let mut state = OnboardingState::from_config(&base);
        state.key_input = "sk-test".into();
        state.insecure_fallback = true;
        let config = state.draft_config(&base);
        assert_eq!(
            config.providers["openrouter"].api_key.as_deref(),
            Some("sk-test")
        );
    }

    #[test]
    fn preset_selection_fills_and_reuses_slots() {
        let config = Config::default(); // has an openrouter profile
        let mut state = OnboardingState::default();
        select_preset(&mut state, &config, "openrouter");
        assert_eq!(state.provider_id, "openrouter"); // reuse the default slot
        assert_eq!(state.base_url, "https://openrouter.ai/api/v1");

        select_preset(&mut state, &config, "ollama");
        assert_eq!(state.provider_id, "ollama");
        assert_eq!(state.base_url, "http://localhost:11434/v1");
        assert!(!presets::needs_key(&state.preset_id));
        assert!(!state.ready()); // model still empty

        // Slot reuse only applies when the existing profile has the same
        // preset; otherwise a unique id is chosen.
        let mut config2 = config.clone();
        config2.providers.insert(
            "groq".into(),
            ProviderProfile {
                preset: "custom".into(),
                ..presets::profile_for("groq")
            },
        );
        select_preset(&mut state, &config2, "groq");
        assert_eq!(state.provider_id, "groq-2");
        config2
            .providers
            .insert("groq-2".into(), presets::profile_for("groq"));
        select_preset(&mut state, &config2, "groq");
        assert_eq!(state.provider_id, "groq-3");
        // Same-preset slot is reused.
        config2
            .providers
            .insert("groq".into(), presets::profile_for("groq"));
        select_preset(&mut state, &config2, "groq");
        assert_eq!(state.provider_id, "groq");
    }

    #[test]
    fn readiness_gates_the_wizard() {
        let mut state = OnboardingState::default();
        // openrouter needs a key: not ready with nothing.
        assert!(!state.ready());
        state.key_input = "sk-x".into();
        assert!(state.ready());
        // Local preset: ready without any key once a model is chosen.
        let config = Config::default();
        select_preset(&mut state, &config, "ollama");
        state.key_input.clear();
        assert!(!state.ready()); // model empty
        state.model = "llama3".into();
        assert!(state.ready());
        // Missing model blocks even with a key.
        select_preset(&mut state, &config, "openrouter");
        state.key_input = "sk-x".into();
        state.model.clear();
        assert!(!state.ready());
    }
}
