//! Provider presets for BYOP onboarding and settings (M5).
//!
//! A preset is a starting point, not a lock-in: selecting one fills the
//! base URL and a suggested model, and every field stays editable. All
//! presets speak the OpenAI-compatible wire format (see
//! [`crate::provider::build_provider`]). Local presets (Ollama, LM Studio)
//! need no key and use plain http on loopback, which [`Config::validate`]
//! explicitly allows.

use crate::config::ProviderProfile;

/// One selectable provider starting point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    /// Stable id, also used as the default config provider id.
    pub id: &'static str,
    /// Human-readable label for dropdowns.
    pub label: &'static str,
    /// Default OpenAI-compatible base URL; empty for `custom` (user enters).
    pub base_url: &'static str,
    /// Whether an API key is required to use this provider.
    pub needs_key: bool,
    /// Model pre-filled on selection; empty means "fetch or type one".
    pub suggested_model: &'static str,
}

/// The preset table, in dropdown order.
pub const PRESETS: &[Preset] = &[
    Preset {
        id: "openrouter",
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        needs_key: true,
        suggested_model: "anthropic/claude-haiku-5.5",
    },
    Preset {
        id: "openai",
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        needs_key: true,
        suggested_model: "",
    },
    Preset {
        id: "anthropic",
        label: "Anthropic (OpenAI-compatible)",
        base_url: "https://api.anthropic.com/v1",
        needs_key: true,
        suggested_model: "",
    },
    Preset {
        id: "gemini",
        label: "Google Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai/",
        needs_key: true,
        suggested_model: "",
    },
    Preset {
        id: "groq",
        label: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        needs_key: true,
        suggested_model: "",
    },
    Preset {
        id: "deepseek",
        label: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        needs_key: true,
        suggested_model: "deepseek-chat",
    },
    Preset {
        id: "mistral",
        label: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        needs_key: true,
        suggested_model: "",
    },
    Preset {
        id: "together",
        label: "Together",
        base_url: "https://api.together.xyz/v1",
        needs_key: true,
        suggested_model: "",
    },
    Preset {
        id: "alibaba-token-plan",
        label: "Alibaba Token Plan",
        base_url: "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1",
        needs_key: true,
        suggested_model: "qwen4-max",
    },
    Preset {
        id: "alibaba-coding-plan",
        label: "Alibaba Coding Plan",
        base_url: "https://coding-intl.dashscope.aliyuncs.com/v1",
        needs_key: true,
        suggested_model: "",
    },
    Preset {
        id: "ollama",
        label: "Ollama (local)",
        base_url: "http://localhost:11434/v1",
        needs_key: false,
        suggested_model: "",
    },
    Preset {
        id: "lmstudio",
        label: "LM Studio (local)",
        base_url: "http://localhost:1234/v1",
        needs_key: false,
        suggested_model: "",
    },
    Preset {
        id: "custom",
        label: "Custom (OpenAI-compatible)",
        base_url: "",
        needs_key: false,
        suggested_model: "",
    },
];

/// Look up a preset by id.
pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// Whether the preset requires an API key. Unknown ids (and `custom`) are
/// permissive: the provider itself will reject unauthenticated requests.
pub fn needs_key(id: &str) -> bool {
    preset(id).is_some_and(|p| p.needs_key)
}

/// The conventional env var for a preset's key, suggested to the user when
/// they choose the "use environment variable" fallback. Falls back to the
/// generic `KEYAI_API_KEY` (honored for the active provider).
pub fn suggested_env_var(id: &str) -> String {
    match id {
        "openrouter" => "OPENROUTER_API_KEY",
        "openai" => "OPENAI_API_KEY",
        "anthropic" => "ANTHROPIC_API_KEY",
        "gemini" => "GEMINI_API_KEY",
        "groq" => "GROQ_API_KEY",
        "deepseek" => "DEEPSEEK_API_KEY",
        "mistral" => "MISTRAL_API_KEY",
        "together" => "TOGETHER_API_KEY",
        "alibaba-token-plan" => "ALIBABA_TOKEN_PLAN_API_KEY",
        "alibaba-coding-plan" => "ALIBABA_CODING_PLAN_API_KEY",
        _ => "KEYAI_API_KEY",
    }
    .to_string()
}

/// A fresh profile for a preset: base URL + suggested model filled, and the
/// conventional env var registered for keyed presets. `custom` starts empty
/// so the user types their own endpoint.
pub fn profile_for(preset_id: &str) -> ProviderProfile {
    let p = preset(preset_id);
    ProviderProfile {
        preset: preset_id.to_string(),
        base_url: p.map(|p| p.base_url).unwrap_or_default().to_string(),
        model: p.map(|p| p.suggested_model).unwrap_or_default().to_string(),
        api_key_env: p
            .filter(|p| p.needs_key)
            .map(|_| suggested_env_var(preset_id)),
        ..ProviderProfile::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::collections::BTreeMap;

    #[test]
    fn table_ids_are_unique_and_labels_present() {
        let mut ids: Vec<&str> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        let count = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), count, "duplicate preset id");
        assert_eq!(count, 13);
        for p in PRESETS {
            assert!(!p.label.is_empty());
            assert!(!p.id.is_empty());
        }
    }

    #[test]
    fn every_preset_url_passes_config_validation() {
        for p in PRESETS {
            if p.base_url.is_empty() {
                continue; // custom: the user supplies the URL
            }
            let mut providers = BTreeMap::new();
            providers.insert(p.id.to_string(), profile_for(p.id));
            let config = Config {
                active_provider: p.id.to_string(),
                providers,
                ..Config::default()
            };
            config
                .validate()
                .unwrap_or_else(|e| panic!("preset '{}' rejected: {e}", p.id));
        }
    }

    #[test]
    fn local_presets_use_http_and_need_no_key() {
        for id in ["ollama", "lmstudio"] {
            let p = preset(id).unwrap();
            assert!(p.base_url.starts_with("http://localhost"));
            assert!(!p.needs_key);
            assert!(!needs_key(id));
        }
    }

    #[test]
    fn keyed_presets_use_https() {
        for p in PRESETS.iter().filter(|p| p.needs_key) {
            assert!(p.base_url.starts_with("https://"), "{}", p.id);
        }
    }

    #[test]
    fn profile_for_fills_preset_fields() {
        let p = profile_for("openrouter");
        assert_eq!(p.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(p.model, "anthropic/claude-haiku-5.5");
        assert_eq!(p.api_key_env.as_deref(), Some("OPENROUTER_API_KEY"));

        let p = profile_for("deepseek");
        assert_eq!(p.model, "deepseek-chat");

        let p = profile_for("alibaba-token-plan");
        assert_eq!(
            p.base_url,
            "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1"
        );
        assert_eq!(p.model, "qwen4-max");
        assert_eq!(p.api_key_env.as_deref(), Some("ALIBABA_TOKEN_PLAN_API_KEY"));

        let p = profile_for("alibaba-coding-plan");
        assert_eq!(p.base_url, "https://coding-intl.dashscope.aliyuncs.com/v1");
        assert_eq!(
            p.api_key_env.as_deref(),
            Some("ALIBABA_CODING_PLAN_API_KEY")
        );

        let p = profile_for("ollama");
        assert_eq!(p.api_key_env, None);

        let p = profile_for("custom");
        assert!(p.base_url.is_empty());
        assert!(p.model.is_empty());
        assert_eq!(p.preset, "custom");
    }

    #[test]
    fn every_preset_defaults_to_1m_context() {
        for p in PRESETS {
            assert_eq!(profile_for(p.id).context_limit, 1_000_000, "{}", p.id);
        }
    }

    #[test]
    fn unknown_preset_is_permissive() {
        assert!(preset("nope").is_none());
        assert!(!needs_key("nope"));
        assert!(!needs_key("custom"));
        assert_eq!(suggested_env_var("nope"), "KEYAI_API_KEY");
        let p = profile_for("nope");
        assert_eq!(p.preset, "nope");
        assert!(p.base_url.is_empty());
    }

    #[test]
    fn suggested_env_vars_follow_convention() {
        assert_eq!(suggested_env_var("openai"), "OPENAI_API_KEY");
        assert_eq!(suggested_env_var("gemini"), "GEMINI_API_KEY");
        assert_eq!(suggested_env_var("groq"), "GROQ_API_KEY");
        assert_eq!(
            suggested_env_var("alibaba-token-plan"),
            "ALIBABA_TOKEN_PLAN_API_KEY"
        );
        assert_eq!(
            suggested_env_var("alibaba-coding-plan"),
            "ALIBABA_CODING_PLAN_API_KEY"
        );
        assert_eq!(suggested_env_var("custom"), "KEYAI_API_KEY");
    }
}
