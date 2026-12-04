//! Settings editor (M5): Providers | Tools | General | About tabs.
//!
//! Edits happen on a draft [`Config`]; nothing is persisted until Save,
//! which validates, writes atomically, and reconfigures the worker in
//! place (the conversation survives). Keyring and network operations go
//! through the worker; this module only renders and mutates drafts.

use eframe::egui::{self, RichText};

use crate::config::{Config, ToolsConfig};
use crate::tools::web_fetch::READER_KEY_ACCOUNT;

use super::presets::{self, PRESETS};
use super::setup::{self, KeySource};
use super::theme::Theme;
use super::{tool_account, KeyAiApp};

/// Project repository. Single source of truth for the About-tab links;
/// the README clone command and CHANGELOG release link mirror this URL.
const REPO_URL: &str = "https://github.com/MonsterV82152/KeyAI";

/// Which settings tab is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Providers,
    Tools,
    General,
    About,
}

/// Tool-key editing state, shared by the settings Tools tab and the
/// onboarding Tools step (web-search provider keys and the web_fetch reader
/// key). The key itself lives in the keyring under `tool:web_search:<provider>`
/// or `tool:web_fetch:reader`; nothing is written to the config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebKeyState {
    pub input: String,
    pub show: bool,
    /// A keyring write succeeded this session.
    pub saved: bool,
    /// A probe found a stored key.
    pub present: bool,
    pub error: Option<String>,
}

/// All settings state. `draft` is re-initialized from the live config every
/// time the view opens; Esc/Back discards unsaved edits.
#[derive(Debug, Clone)]
pub struct SettingsState {
    pub tab: Tab,
    pub draft: Config,
    /// Provider id currently being edited.
    pub selected: String,
    pub adding: bool,
    pub add_preset: String,
    pub key_input: String,
    pub show_key: bool,
    pub key_saved: bool,
    pub key_source: Option<KeySource>,
    pub keyring_error: Option<String>,
    pub use_env_fallback: bool,
    pub insecure_fallback: bool,
    pub confirm_delete: Option<String>,
    pub models: Vec<String>,
    pub model_filter: String,
    pub models_busy: bool,
    pub models_status: Option<String>,
    pub web: WebKeyState,
    /// web_fetch reader key (keyring account `tool:web_fetch:reader`).
    pub reader: WebKeyState,
    pub new_root: String,
    pub saving: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

impl SettingsState {
    pub fn from_config(config: &Config) -> Self {
        let selected = config.active_provider.clone();
        let insecure_fallback = config
            .providers
            .get(&selected)
            .is_some_and(|p| p.api_key.is_some());
        Self {
            tab: Tab::Providers,
            draft: config.clone(),
            selected,
            adding: false,
            add_preset: "openrouter".to_string(),
            key_input: String::new(),
            show_key: false,
            key_saved: false,
            key_source: None,
            keyring_error: None,
            use_env_fallback: false,
            insecure_fallback,
            confirm_delete: None,
            models: Vec::new(),
            model_filter: String::new(),
            models_busy: false,
            models_status: None,
            web: WebKeyState::default(),
            reader: WebKeyState::default(),
            new_root: String::new(),
            saving: false,
            error: None,
            notice: None,
        }
    }
}

/// Actions needing the app after the state clone is written back.
enum Action {
    Close,
    Save,
    Add,
    Delete,
    DeleteKey,
    FetchModels,
    Select(String),
}

pub fn render(ui: &mut egui::Ui, app: &mut KeyAiApp) {
    let theme = app.theme;
    let mut st = app.state.settings.clone();
    let mut action: Option<Action> = None;

    ui.horizontal(|ui| {
        if ui.small_button("← Back").clicked() {
            action = Some(Action::Close);
        }
        ui.label(RichText::new("Settings").size(15.0).strong());
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        for (tab, label) in [
            (Tab::Providers, "Providers"),
            (Tab::Tools, "Tools"),
            (Tab::General, "General"),
            (Tab::About, "About"),
        ] {
            if ui.selectable_label(st.tab == tab, label).clicked() {
                st.tab = tab;
            }
        }
    });
    ui.add_space(6.0);

    egui::ScrollArea::vertical()
        .id_salt("keyai-settings")
        .show(ui, |ui| match st.tab {
            Tab::Providers => providers_tab(ui, &mut st, theme, &mut action),
            Tab::Tools => {
                let mut tools = st.draft.tools.clone();
                let mut web = st.web.clone();
                let mut reader = st.reader.clone();
                let mut new_root = st.new_root.clone();
                tools_editor(
                    ui,
                    app,
                    &mut tools,
                    &mut web,
                    &mut reader,
                    &mut new_root,
                    "set",
                );
                st.draft.tools = tools;
                st.web = web;
                st.reader = reader;
                st.new_root = new_root;
            }
            Tab::General => general_tab(ui, &mut st, theme),
            Tab::About => about_tab(ui, app),
        });

    ui.add_space(6.0);
    if let Some(err) = &st.error {
        theme.error_frame().show(ui, |ui| {
            ui.label(RichText::new(err).small().color(theme.danger()));
        });
        ui.add_space(4.0);
    }
    if let Some(notice) = &st.notice {
        ui.label(RichText::new(notice).small().color(ok_color(ui)));
    }
    if st.tab != Tab::About {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!st.saving, egui::Button::new("Save"))
                .clicked()
            {
                action = Some(Action::Save);
            }
            if st.saving {
                ui.spinner();
            }
            ui.label(
                RichText::new("Save applies changes without losing the conversation.")
                    .small()
                    .color(theme.muted()),
            );
        });
    }

    app.state.settings = st;
    match action {
        Some(Action::Close) => app.close_settings(),
        Some(Action::Save) => app.save_settings(),
        Some(Action::Add) => app.add_settings_provider(),
        Some(Action::Delete) => app.delete_settings_provider(),
        Some(Action::DeleteKey) => app.delete_settings_provider_key(),
        Some(Action::FetchModels) => app.fetch_settings_models(),
        Some(Action::Select(id)) => app.select_settings_provider(id),
        None => {}
    }
}

fn ok_color(ui: &egui::Ui) -> egui::Color32 {
    if ui.style().visuals.dark_mode {
        egui::Color32::from_rgb(0x8f, 0xc7, 0x8f)
    } else {
        egui::Color32::from_rgb(0x2e, 0x7d, 0x32)
    }
}

fn providers_tab(
    ui: &mut egui::Ui,
    st: &mut SettingsState,
    theme: Theme,
    action: &mut Option<Action>,
) {
    // Provider list + Add.
    ui.horizontal_wrapped(|ui| {
        let ids: Vec<String> = st.draft.providers.keys().cloned().collect();
        for id in ids {
            let active = st.draft.active_provider == id;
            let label = if active {
                format!("{id} ●")
            } else {
                id.clone()
            };
            if ui.selectable_label(st.selected == id, label).clicked() {
                st.selected = id.clone();
                *action = Some(Action::Select(id));
            }
        }
        if ui.small_button("+ Add").clicked() {
            st.adding = !st.adding;
        }
    });
    if st.adding {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let label = presets::preset(&st.add_preset)
                .map(|p| p.label)
                .unwrap_or("Custom");
            egui::ComboBox::from_id_salt("keyai-set-add-preset")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for p in PRESETS {
                        ui.selectable_value(&mut st.add_preset, p.id.to_string(), p.label);
                    }
                });
            if ui.small_button("Create").clicked() {
                *action = Some(Action::Add);
            }
            if ui.small_button("Cancel").clicked() {
                st.adding = false;
            }
        });
    }
    ui.add_space(8.0);

    let Some(mut profile) = st.draft.providers.get(&st.selected).cloned() else {
        ui.label("No provider selected.");
        return;
    };
    let id = st.selected.clone();

    // Active selection + delete.
    ui.horizontal(|ui| {
        if st.draft.active_provider == id {
            ui.label(
                RichText::new("● Active provider")
                    .small()
                    .color(ok_color(ui)),
            );
        } else if ui.small_button("Use for new sessions").clicked() {
            st.draft.active_provider = id.clone();
        }
        if ui.small_button("Delete").clicked() {
            st.confirm_delete = Some(id.clone());
        }
    });
    if st.confirm_delete.as_deref() == Some(id.as_str()) {
        theme.error_frame().show(ui, |ui| {
            let reassigned = if st.draft.active_provider == id {
                st.draft
                    .providers
                    .keys()
                    .find(|k| *k != &id)
                    .map(|next| format!(" New sessions will use '{next}'."))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!("Delete provider '{id}'?{reassigned}"))
                    .small()
                    .color(theme.danger()),
            );
            ui.horizontal(|ui| {
                if ui.small_button("Confirm").clicked() {
                    *action = Some(Action::Delete);
                }
                if ui.small_button("Cancel").clicked() {
                    st.confirm_delete = None;
                }
            });
        });
        ui.add_space(4.0);
    }
    ui.add_space(6.0);

    // Preset (fills URL/model when changed).
    let mut picked: Option<&'static str> = None;
    let label = presets::preset(&profile.preset)
        .map(|p| p.label)
        .unwrap_or("Custom");
    ui.horizontal(|ui| {
        ui.label("Preset");
        egui::ComboBox::from_id_salt("keyai-set-preset")
            .selected_text(label)
            .show_ui(ui, |ui| {
                for p in PRESETS {
                    if ui
                        .selectable_value(&mut profile.preset, p.id.to_string(), p.label)
                        .clicked()
                    {
                        picked = Some(p.id);
                    }
                }
            });
    });
    if let Some(preset_id) = picked {
        let fill = presets::profile_for(preset_id);
        profile.base_url = fill.base_url;
        profile.model = fill.model;
        profile.api_key_env = fill.api_key_env;
        st.models.clear();
        st.models_status = None;
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Base URL");
        ui.add(
            egui::TextEdit::singleline(&mut profile.base_url)
                .desired_width(f32::INFINITY)
                .hint_text("https://…/v1"),
        );
    });
    ui.add_space(4.0);

    // Model + fetched picker.
    ui.horizontal(|ui| {
        ui.label("Model");
        ui.add(
            egui::TextEdit::singleline(&mut profile.model)
                .desired_width(280.0)
                .hint_text("model id (type or pick)"),
        );
        if !st.models.is_empty() {
            let filtered = setup::filter_models(&st.models, &st.model_filter);
            egui::ComboBox::from_id_salt("keyai-set-model-pick")
                .selected_text("Pick…")
                .show_ui(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Filter");
                        ui.text_edit_singleline(&mut st.model_filter);
                    });
                    egui::ScrollArea::vertical()
                        .id_salt("keyai-set-model-list")
                        .max_height(180.0)
                        .show(ui, |ui| {
                            for m in &filtered {
                                ui.selectable_value(&mut profile.model, m.clone(), m);
                            }
                            if filtered.is_empty() {
                                ui.label("no match");
                            }
                        });
                });
        }
    });
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!st.models_busy, egui::Button::new("Fetch models"))
            .clicked()
        {
            *action = Some(Action::FetchModels);
        }
        if ui
            .add_enabled(!st.models_busy, egui::Button::new("Test connection"))
            .clicked()
        {
            *action = Some(Action::FetchModels);
        }
        if st.models_busy {
            ui.spinner();
        }
    });
    if let Some(status) = &st.models_status {
        let color = if status.starts_with("OK") {
            ok_color(ui)
        } else {
            theme.danger()
        };
        ui.label(RichText::new(status).small().color(color));
    }
    ui.add_space(6.0);

    // Sampling + capabilities.
    ui.horizontal(|ui| {
        ui.label("Temperature");
        ui.add(egui::Slider::new(&mut profile.temperature, 0.0..=2.0).step_by(0.05));
    });
    ui.horizontal(|ui| {
        ui.label("Max tokens");
        ui.add(egui::DragValue::new(&mut profile.max_tokens).range(1..=128_000));
        ui.checkbox(&mut profile.supports_tools, "Supports tools");
    });
    ui.horizontal(|ui| {
        ui.label("Context limit");
        ui.add(
            egui::DragValue::new(&mut profile.context_limit)
                .range(1_000..=4_000_000)
                .speed(1000),
        );
        ui.label(
            RichText::new("model's total context window (tokens) — match your model")
                .small()
                .color(theme.muted()),
        );
    });
    ui.add_space(4.0);

    // Env var override.
    let mut env_var = profile.api_key_env.clone().unwrap_or_default();
    ui.horizontal(|ui| {
        ui.label("Key env var");
        ui.add(
            egui::TextEdit::singleline(&mut env_var)
                .desired_width(240.0)
                .hint_text("e.g. OPENROUTER_API_KEY"),
        );
    });
    profile.api_key_env = Some(env_var.trim().to_string()).filter(|s| !s.is_empty());
    ui.label(
        RichText::new(format!(
            "Env vars take precedence over stored keys: {}, KEYAI_{}_API_KEY{}.",
            profile.api_key_env.as_deref().unwrap_or("(none)"),
            id.to_uppercase(),
            if st.draft.active_provider == id {
                ", KEYAI_API_KEY"
            } else {
                ""
            }
        ))
        .small()
        .color(theme.muted()),
    );
    ui.add_space(6.0);

    // Key section.
    if let Some(source) = &st.key_source {
        ui.label(
            RichText::new(format!("Key source: {}", source.label()))
                .small()
                .color(theme.muted()),
        );
    }
    if st.key_saved {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "✓ Key saved ({})",
                    setup::mask_secret(&st.key_input)
                ))
                .small(),
            );
            if ui.small_button("Replace").clicked() {
                st.key_saved = false;
                st.key_input.clear();
            }
            if ui.small_button("Delete").clicked() {
                *action = Some(Action::DeleteKey);
            }
        });
    } else {
        ui.horizontal(|ui| {
            ui.label("API key");
            ui.add(
                egui::TextEdit::singleline(&mut st.key_input)
                    .password(!st.show_key)
                    .desired_width(300.0)
                    .hint_text("leave empty to keep the stored key"),
            );
            if ui
                .small_button(if st.show_key { "Hide" } else { "Show" })
                .clicked()
            {
                st.show_key = !st.show_key;
            }
        });
        ui.label(
            RichText::new("A typed key goes to the OS keyring when you Save.")
                .small()
                .color(theme.muted()),
        );
    }
    if st.keyring_error.is_some() || st.insecure_fallback {
        ui.add_space(4.0);
        theme.error_frame().show(ui, |ui| {
            if let Some(err) = &st.keyring_error {
                ui.label(
                    RichText::new(format!("Could not store the key in the OS keyring: {err}"))
                        .small()
                        .color(theme.danger()),
                );
                ui.label(RichText::new("Pick a fallback:").small());
            }
            let var = profile
                .api_key_env
                .clone()
                .unwrap_or_else(|| presets::suggested_env_var(&profile.preset));
            if ui
                .small_button(format!("Use environment variable ({var})"))
                .clicked()
            {
                st.use_env_fallback = true;
            }
            if st.use_env_fallback {
                ui.label(
                    RichText::new(format!(
                        "Export {var} before launching KeyAI; nothing will be stored."
                    ))
                    .small(),
                );
            }
            ui.checkbox(
                &mut st.insecure_fallback,
                "Store in the config file (less secure)",
            );
            if st.insecure_fallback {
                ui.label(
                    RichText::new("The key is written to config.toml (file mode 0600).")
                        .small()
                        .color(theme.danger()),
                );
            }
        });
    }

    st.draft.providers.insert(id, profile);
}

/// Shared tools editor (settings Tools tab + onboarding Tools step). The
/// caller passes clones and writes them back, so `app` stays free for
/// key-save actions.
pub(crate) fn tools_editor(
    ui: &mut egui::Ui,
    app: &mut KeyAiApp,
    tools: &mut ToolsConfig,
    web: &mut WebKeyState,
    reader: &mut WebKeyState,
    new_root: &mut String,
    salt: &str,
) {
    let theme = app.theme;

    // ---- web_search ----
    ui.checkbox(&mut tools.web_search.enabled, "Web search");
    if tools.web_search.enabled {
        ui.horizontal(|ui| {
            ui.label("Provider");
            let label = match tools.web_search.provider.as_str() {
                "bing" => "Bing (no key)",
                "duckduckgo" => "DuckDuckGo (no key)",
                "mojeek" => "Mojeek (no key)",
                "brave" => "Brave (key)",
                "tavily" => "Tavily (key)",
                "searxng" => "SearXNG (self-hosted)",
                _ => "Auto (Bing → DuckDuckGo → Mojeek)",
            };
            egui::ComboBox::from_id_salt(format!("{salt}-web-provider"))
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for (id, label) in [
                        ("auto", "Auto (Bing → DuckDuckGo → Mojeek)"),
                        ("bing", "Bing (no key)"),
                        ("duckduckgo", "DuckDuckGo (no key)"),
                        ("mojeek", "Mojeek (no key)"),
                        ("brave", "Brave (key)"),
                        ("tavily", "Tavily (key)"),
                        ("searxng", "SearXNG (self-hosted)"),
                    ] {
                        ui.selectable_value(&mut tools.web_search.provider, id.to_string(), label);
                    }
                });
            ui.label("Max results");
            ui.add(egui::DragValue::new(&mut tools.web_search.max_results).range(1..=20));
        });
        let provider = tools.web_search.provider.clone();
        if matches!(provider.as_str(), "brave" | "tavily") {
            if web.saved || web.present {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("✓ {provider} key stored")).small());
                    if ui.small_button("Delete").clicked() {
                        app.delete_tool_key(&tool_account(&provider));
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut web.input)
                        .password(!web.show)
                        .desired_width(260.0)
                        .hint_text("search API key"),
                );
                if ui
                    .small_button(if web.show { "Hide" } else { "Show" })
                    .clicked()
                {
                    web.show = !web.show;
                }
                let busy = app.state.pending_save.is_some();
                if ui
                    .add_enabled(
                        !busy && !web.input.trim().is_empty(),
                        egui::Button::new("Save key").small(),
                    )
                    .clicked()
                {
                    app.save_tool_key(&tool_account(&provider), web.input.clone());
                }
            });
            if let Some(err) = &web.error {
                ui.label(RichText::new(err).small().color(theme.danger()));
            }
            ui.label(
                RichText::new(format!(
                    "Stored in the OS keyring (tool:web_search:{provider}); keyed search needs a working keyring."
                ))
                .small()
                .color(theme.muted()),
            );
        }
        if provider == "searxng" {
            let mut base = tools.web_search.base_url.clone().unwrap_or_default();
            ui.horizontal(|ui| {
                ui.label("Base URL");
                ui.add(
                    egui::TextEdit::singleline(&mut base)
                        .desired_width(f32::INFINITY)
                        .hint_text("https://searx.example.org"),
                );
            });
            tools.web_search.base_url = Some(base.trim().to_string()).filter(|s| !s.is_empty());
        }
    }
    ui.add_space(8.0);

    // ---- web_fetch ----
    ui.checkbox(&mut tools.web_fetch.enabled, "Web fetch (read full pages)");
    if tools.web_fetch.enabled {
        ui.horizontal(|ui| {
            ui.label("Renderer");
            let label = match tools.web_fetch.renderer.as_str() {
                "static" => "Static only (no JS rendering)",
                "reader" => "Reader (always render JS)",
                _ => "Auto (static → reader for JS pages)",
            };
            egui::ComboBox::from_id_salt(format!("{salt}-web-renderer"))
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for (id, label) in [
                        ("auto", "Auto (static → reader for JS pages)"),
                        ("static", "Static only (no JS rendering)"),
                        ("reader", "Reader (always render JS)"),
                    ] {
                        ui.selectable_value(&mut tools.web_fetch.renderer, id.to_string(), label);
                    }
                });
        });
        ui.horizontal(|ui| {
            ui.label("Max chars");
            ui.add(egui::DragValue::new(&mut tools.web_fetch.max_chars).range(500..=100_000));
            ui.label("Max bytes");
            ui.add(
                egui::DragValue::new(&mut tools.web_fetch.max_bytes)
                    .range(1024..=10_485_760)
                    .speed(4096),
            );
            ui.label("Timeout");
            ui.add(
                egui::DragValue::new(&mut tools.web_fetch.timeout_secs)
                    .range(1..=60)
                    .suffix(" s"),
            );
        });
        if tools.web_fetch.renderer != "static" {
            ui.horizontal(|ui| {
                ui.label("Reader URL");
                ui.add(
                    egui::TextEdit::singleline(&mut tools.web_fetch.reader_url)
                        .desired_width(f32::INFINITY)
                        .hint_text("https://r.jina.ai/"),
                );
            });
            if reader.saved || reader.present {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("✓ reader key stored").small());
                    if ui.small_button("Delete").clicked() {
                        app.delete_tool_key(READER_KEY_ACCOUNT);
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut reader.input)
                        .password(!reader.show)
                        .desired_width(260.0)
                        .hint_text("reader API key (optional)"),
                );
                if ui
                    .small_button(if reader.show { "Hide" } else { "Show" })
                    .clicked()
                {
                    reader.show = !reader.show;
                }
                let busy = app.state.pending_save.is_some();
                if ui
                    .add_enabled(
                        !busy && !reader.input.trim().is_empty(),
                        egui::Button::new("Save key").small(),
                    )
                    .clicked()
                {
                    app.save_tool_key(READER_KEY_ACCOUNT, reader.input.clone());
                }
            });
            if let Some(err) = &reader.error {
                ui.label(RichText::new(err).small().color(theme.danger()));
            }
            ui.label(
                RichText::new(
                    "Optional — the reader works keyless (rate-limited). A key is stored in the OS \
                     keyring (tool:web_fetch:reader), never in the config.",
                )
                .small()
                .color(theme.muted()),
            );
        }
        ui.label(
            RichText::new(
                "Reads the page text behind search results, rendering JavaScript pages (SPAs) via \
                 the reader when the static HTML is an empty shell. Public http/https sites only — \
                 localhost and private-network addresses are always blocked.",
            )
            .small()
            .color(theme.muted()),
        );
    }
    ui.add_space(8.0);

    // ---- file_search ----
    ui.checkbox(&mut tools.file_search.enabled, "File search");
    if tools.file_search.enabled {
        ui.label(RichText::new("Roots (~ expands to your home directory):").small());
        let mut remove: Option<usize> = None;
        for (i, root) in tools.file_search.roots.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(root).desired_width(360.0));
                if ui.small_button("✕").clicked() {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            tools.file_search.roots.remove(i);
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(new_root)
                    .desired_width(360.0)
                    .hint_text("~/another/root"),
            );
            if ui
                .add_enabled(
                    !new_root.trim().is_empty(),
                    egui::Button::new("Add").small(),
                )
                .clicked()
            {
                let root = new_root.trim().to_string();
                if !tools.file_search.roots.contains(&root) {
                    tools.file_search.roots.push(root);
                }
                new_root.clear();
            }
        });
        ui.horizontal(|ui| {
            ui.label("Max results");
            ui.add(egui::DragValue::new(&mut tools.file_search.max_results).range(1..=50));
            ui.label("Max file bytes");
            ui.add(
                egui::DragValue::new(&mut tools.file_search.max_file_bytes)
                    .range(1024..=10_485_760)
                    .speed(4096),
            );
        });
        ui.checkbox(
            &mut tools.file_search.respect_gitignore,
            "Respect .gitignore",
        );
    }
    ui.add_space(8.0);

    // ---- read_file ----
    ui.checkbox(&mut tools.read_file.enabled, "Read file");
    if tools.read_file.enabled {
        ui.horizontal(|ui| {
            ui.label("Max bytes");
            ui.add(
                egui::DragValue::new(&mut tools.read_file.max_bytes)
                    .range(1024..=1_048_576)
                    .speed(4096),
            );
        });
    }
}

fn general_tab(ui: &mut egui::Ui, st: &mut SettingsState, theme: Theme) {
    let app_cfg = &mut st.draft.app;
    ui.horizontal(|ui| {
        ui.label("Theme");
        egui::ComboBox::from_id_salt("keyai-set-theme")
            .selected_text(app_cfg.theme.clone())
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut app_cfg.theme, "dark".to_string(), "dark");
                ui.selectable_value(&mut app_cfg.theme, "light".to_string(), "light");
            });
    });
    ui.horizontal(|ui| {
        ui.label("Warm window");
        ui.add(
            egui::DragValue::new(&mut app_cfg.warm_minutes)
                .range(0..=240)
                .suffix(" min"),
        );
        ui.label(
            RichText::new("hidden minutes before the process persists and quits")
                .small()
                .color(theme.muted()),
        );
    });
    ui.horizontal(|ui| {
        ui.label("Session retention");
        ui.add(
            egui::DragValue::new(&mut app_cfg.session_retention_days)
                .range(0..=365)
                .suffix(" days"),
        );
        ui.label(
            RichText::new("0 = in-memory only (no history on disk)")
                .small()
                .color(theme.muted()),
        );
    });
    ui.checkbox(&mut app_cfg.autocompact, "Autocompact long conversations");
    ui.horizontal(|ui| {
        ui.label("Compact threshold");
        ui.add_enabled(
            app_cfg.autocompact,
            egui::DragValue::new(&mut app_cfg.compact_threshold)
                .range(0.5..=0.95)
                .speed(0.01),
        );
        ui.label(
            RichText::new("fraction of the context limit that triggers compaction (0.8 = 80%)")
                .small()
                .color(theme.muted()),
        );
    });
    ui.label(
        RichText::new(
            "Type /compact in the prompt to compact manually (optionally /compact <focus>). \
             Compaction shrinks the model context; the full history stays in the database.",
        )
        .small()
        .color(theme.muted()),
    );
    ui.horizontal(|ui| {
        ui.label("Tool round cap");
        ui.add(
            egui::DragValue::new(&mut app_cfg.max_tool_rounds)
                .range(0..=1000)
                .speed(1),
        );
        ui.label(
            RichText::new("0 = unlimited; a cap forces a final answer without tools")
                .small()
                .color(theme.muted()),
        );
    });
    ui.horizontal(|ui| {
        ui.label("Wrap-up reminder");
        ui.add(
            egui::DragValue::new(&mut app_cfg.tool_round_reminder)
                .range(0..=1000)
                .speed(1),
        );
        ui.label(
            RichText::new("tool rounds before nudging the model to conclude (0 = off)")
                .small()
                .color(theme.muted()),
        );
    });
    ui.checkbox(&mut app_cfg.native_decorations, "Native window decorations");
    ui.checkbox(&mut app_cfg.always_on_top, "Always on top");
    ui.label(
        RichText::new("keep the popup above other windows (honored on x11/XWayland)")
            .small()
            .color(theme.muted()),
    );
    ui.horizontal(|ui| {
        ui.label("Backend");
        egui::ComboBox::from_id_salt("keyai-set-backend")
            .selected_text(app_cfg.backend.clone())
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut app_cfg.backend, "x11".to_string(), "x11");
                ui.selectable_value(&mut app_cfg.backend, "wayland".to_string(), "wayland");
            });
    });
    ui.label(
        RichText::new("Hide/show needs x11 (XWayland); native Wayland cannot hide the window.")
            .small()
            .color(theme.muted()),
    );
    ui.horizontal(|ui| {
        ui.label("Window size");
        ui.add(
            egui::DragValue::new(&mut app_cfg.window_width)
                .range(320.0..=3840.0)
                .suffix(" px"),
        );
        ui.label("×");
        ui.add(
            egui::DragValue::new(&mut app_cfg.window_height)
                .range(240.0..=2160.0)
                .suffix(" px"),
        );
    });
    ui.add_space(6.0);
    ui.label(
        RichText::new("Backend, decorations, and window size apply on next launch. Theme, warm window, retention, and always-on-top apply immediately (the level is reasserted on every show).")
            .small()
            .color(theme.muted()),
    );
}

fn about_tab(ui: &mut egui::Ui, app: &mut KeyAiApp) {
    let theme = app.theme;
    ui.label(
        RichText::new(format!("KeyAI {}", env!("CARGO_PKG_VERSION")))
            .size(16.0)
            .strong(),
    );
    ui.label("A popup AI chatbot for your desktop. Bring your own provider.");
    ui.add_space(8.0);
    ui.label(RichText::new("Paths").strong());
    for (label, path) in [
        ("Config", crate::paths::config_file()),
        ("Database", crate::paths::db_file()),
        ("Log", crate::paths::log_file()),
    ] {
        let text = path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "unavailable".to_string());
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{label}:")).small());
            ui.add(egui::Label::new(RichText::new(text).monospace().small()).selectable(true));
        });
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.hyperlink_to("Repository", REPO_URL);
        ui.hyperlink_to("Docs", format!("{REPO_URL}#readme"));
    });
    ui.label(RichText::new("License: MIT").small().color(theme.muted()));
    ui.add_space(12.0);
    if ui.button("Quit KeyAI").clicked() {
        app.quit(ui.ctx());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_config_selects_active_and_detects_insecure_key() {
        let mut config = Config::default();
        config.providers.get_mut("openrouter").unwrap().api_key = Some("k".into());
        let st = SettingsState::from_config(&config);
        assert_eq!(st.selected, "openrouter");
        assert_eq!(st.tab, Tab::Providers);
        assert!(st.insecure_fallback);
        assert_eq!(st.draft, config);
        assert!(st.key_input.is_empty());

        let st = SettingsState::from_config(&Config::default());
        assert!(!st.insecure_fallback);
    }

    #[test]
    fn draft_edits_are_isolated_until_saved() {
        let config = Config::default();
        let mut st = SettingsState::from_config(&config);
        st.draft.app.theme = "light".into();
        st.draft.providers.get_mut("openrouter").unwrap().model = "edited".into();
        // The live config is untouched (it is a separate value).
        assert_eq!(config.app.theme, "dark");
        assert_eq!(
            config.providers["openrouter"].model,
            "anthropic/claude-haiku-5.5"
        );
    }

    #[test]
    fn web_key_state_defaults() {
        let web = WebKeyState::default();
        assert!(web.input.is_empty());
        assert!(!web.saved && !web.present);
        assert_eq!(web.error, None);
    }
}
