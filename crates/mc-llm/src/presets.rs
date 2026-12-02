//! Built-in provider presets and default base URLs.
//!
//! Ported 1:1 from `packages/core/src/llm/port.ts` (frozen provider list): the
//! settings UI offers these labels / base URLs / models for quick fill. Every
//! preset speaks `openai-compatible` — including "Claude（OpenAI 兼容层）", which
//! targets Anthropic's compatibility layer rather than the native Messages API
//! (C3).

use mc_shared::domain::LlmProtocol;

/// One quick-fill provider entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    /// Stable id used by the settings UI.
    pub id: &'static str,
    /// Human-readable label (frozen wire vocabulary).
    pub label: &'static str,
    /// Wire protocol the preset speaks.
    pub protocol: LlmProtocol,
    /// Default gateway base URL.
    pub base_url: &'static str,
    /// Suggested model names (empty when the provider is free-form).
    pub models: &'static [&'static str],
}

/// Default base URL per wire protocol, used for quick fill.
#[must_use]
pub const fn default_base_url(protocol: LlmProtocol) -> &'static str {
    match protocol {
        LlmProtocol::OpenaiCompatible => "https://api.deepseek.com/v1",
        LlmProtocol::AnthropicMessages => "https://api.anthropic.com/v1",
    }
}

/// The frozen provider preset list, in settings-UI order.
pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "deepseek",
        label: "DeepSeek",
        protocol: LlmProtocol::OpenaiCompatible,
        base_url: "https://api.deepseek.com/v1",
        models: &["deepseek-chat", "deepseek-reasoner"],
    },
    ProviderPreset {
        id: "moonshot",
        label: "Kimi / Moonshot",
        protocol: LlmProtocol::OpenaiCompatible,
        base_url: "https://api.moonshot.cn/v1",
        models: &["kimi-k2-turbo-preview", "moonshot-v1-32k"],
    },
    ProviderPreset {
        id: "dashscope",
        label: "通义千问 / DashScope",
        protocol: LlmProtocol::OpenaiCompatible,
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        models: &["qwen-plus", "qwen-max"],
    },
    ProviderPreset {
        id: "openai",
        label: "OpenAI",
        protocol: LlmProtocol::OpenaiCompatible,
        base_url: "https://api.openai.com/v1",
        models: &["gpt-5-mini", "gpt-5"],
    },
    ProviderPreset {
        id: "anthropic-compat",
        label: "Claude（OpenAI 兼容层）",
        protocol: LlmProtocol::OpenaiCompatible,
        base_url: "https://api.anthropic.com/v1",
        models: &["claude-sonnet-4-5", "claude-haiku-4-5"],
    },
    ProviderPreset {
        id: "ollama",
        label: "本地 Ollama",
        protocol: LlmProtocol::OpenaiCompatible,
        base_url: "http://127.0.0.1:11434/v1",
        models: &["qwen3:8b", "llama3.1:8b"],
    },
    ProviderPreset {
        id: "gateway",
        label: "自定义网关（one-api / LiteLLM）",
        protocol: LlmProtocol::OpenaiCompatible,
        base_url: "http://127.0.0.1:3000/v1",
        models: &[],
    },
];

/// Looks a preset up by its stable id.
#[must_use]
pub fn preset(id: &str) -> Option<&'static ProviderPreset> {
    PROVIDER_PRESETS.iter().find(|preset| preset.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_base_urls_match_the_reference() {
        assert_eq!(
            default_base_url(LlmProtocol::OpenaiCompatible),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            default_base_url(LlmProtocol::AnthropicMessages),
            "https://api.anthropic.com/v1"
        );
    }

    #[test]
    fn every_frozen_preset_is_present_in_ui_order() {
        let ids: Vec<&str> = PROVIDER_PRESETS.iter().map(|preset| preset.id).collect();
        assert_eq!(
            ids,
            [
                "deepseek",
                "moonshot",
                "dashscope",
                "openai",
                "anthropic-compat",
                "ollama",
                "gateway"
            ]
        );
        assert!(
            PROVIDER_PRESETS
                .iter()
                .all(|preset| preset.protocol == LlmProtocol::OpenaiCompatible),
            "the native anthropic-messages protocol has no adapter yet"
        );
        for preset in PROVIDER_PRESETS {
            assert!(!preset.label.is_empty(), "{}", preset.id);
            assert!(!preset.base_url.is_empty(), "{}", preset.id);
            assert!(
                preset.base_url.starts_with("http"),
                "{} must be an HTTP(S) endpoint",
                preset.id
            );
        }
    }

    #[test]
    fn presets_are_looked_up_by_id() {
        let deepseek = preset("deepseek").expect("deepseek");
        assert_eq!(deepseek.label, "DeepSeek");
        assert_eq!(deepseek.models, ["deepseek-chat", "deepseek-reasoner"]);

        let gateway = preset("gateway").expect("gateway");
        assert!(gateway.models.is_empty(), "the custom gateway is free-form");
        assert_eq!(preset("missing"), None);
    }

    #[test]
    fn the_anthropic_entry_is_the_openai_compatible_layer() {
        let claude = preset("anthropic-compat").expect("anthropic-compat");
        assert_eq!(claude.protocol, LlmProtocol::OpenaiCompatible);
        assert_eq!(claude.base_url, "https://api.anthropic.com/v1");
        assert_eq!(
            default_base_url(LlmProtocol::AnthropicMessages),
            claude.base_url,
            "the compatibility layer shares the native default URL"
        );
    }
}
