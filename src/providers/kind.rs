//! The provider kinds that `oms-next` knows: names, features, defaults and environment hints.

use oms_kernel::NativeCorrelationPolicy;
use serde::{Deserialize, Serialize};

#[cfg(feature = "frontend-tui")]
use super::ResolvedProviderSpec;

/// Name that selects the catalog in `~/.oms/agent`. It runs on the `OpenAI` module, but its
/// providers have servers and keys of their own.
const OMS_CATALOG: &str = "oms-catalog";

pub(super) fn is_oms_catalog(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(OMS_CATALOG)
}

/// Supported opt-in LLM provider modules in `oms-next`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    OpenAi,
    Anthropic,
    Google,
    Bedrock,
    Ollama,
    Azure,
    Vertex,
    OpenRouter,
    Xai,
    Copilot,
}

impl ProviderKind {
    /// Complete ordered list of all 10 opt-in provider kinds.
    pub const ALL: [Self; 10] = [
        Self::OpenAi,
        Self::Anthropic,
        Self::Google,
        Self::Bedrock,
        Self::Ollama,
        Self::Azure,
        Self::Vertex,
        Self::OpenRouter,
        Self::Xai,
        Self::Copilot,
    ];

    /// Parse a provider identifier or common alias (case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai"
            | "openai-compat"
            | "openai-responses"
            | "openai-completions"
            | "openai-codex"
            | "openai-codex-responses"
            | "oms-catalog" => Some(Self::OpenAi),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "google" | "gemini" | "google-gemini" => Some(Self::Google),
            "bedrock" | "aws" | "aws-bedrock" => Some(Self::Bedrock),
            "ollama" => Some(Self::Ollama),
            "azure" | "azure-openai" => Some(Self::Azure),
            "vertex" | "google-vertex" => Some(Self::Vertex),
            "openrouter" => Some(Self::OpenRouter),
            "xai" | "grok" => Some(Self::Xai),
            "copilot" | "github-copilot" => Some(Self::Copilot),
            _ => None,
        }
    }

    /// Canonical lowercase provider identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Google => "google",
            Self::Bedrock => "bedrock",
            Self::Ollama => "ollama",
            Self::Azure => "azure",
            Self::Vertex => "vertex",
            Self::OpenRouter => "openrouter",
            Self::Xai => "xai",
            Self::Copilot => "copilot",
        }
    }

    /// Cargo feature flag enabling this provider module in `oms-next/Cargo.toml`.
    pub const fn feature_name(self) -> &'static str {
        match self {
            Self::OpenAi => "provider-openai",
            Self::Anthropic => "provider-anthropic",
            Self::Google => "provider-google",
            Self::Bedrock => "provider-bedrock",
            Self::Ollama => "provider-ollama",
            Self::Azure => "provider-azure",
            Self::Vertex => "provider-vertex",
            Self::OpenRouter => "provider-openrouter",
            Self::Xai => "provider-xai",
            Self::Copilot => "provider-copilot",
        }
    }

    /// Whether this provider crate is compiled into the currently running binary.
    pub const fn is_compiled(self) -> bool {
        match self {
            Self::OpenAi => cfg!(feature = "provider-openai"),
            Self::Anthropic => cfg!(feature = "provider-anthropic"),
            Self::Google => cfg!(feature = "provider-google"),
            Self::Bedrock => cfg!(feature = "provider-bedrock"),
            Self::Ollama => cfg!(feature = "provider-ollama"),
            Self::Azure => cfg!(feature = "provider-azure"),
            Self::Vertex => cfg!(feature = "provider-vertex"),
            Self::OpenRouter => cfg!(feature = "provider-openrouter"),
            Self::Xai => cfg!(feature = "provider-xai"),
            Self::Copilot => cfg!(feature = "provider-copilot"),
        }
    }

    /// Modern default model identifier for this provider.
    pub const fn default_model(self) -> &'static str {
        match self {
            Self::OpenAi | Self::Azure => "gpt-5.4",
            Self::Anthropic => "claude-sonnet-4-6",
            Self::Google | Self::Vertex => "gemini-2.5-pro",
            Self::Bedrock => "us.anthropic.claude-sonnet-4-20250514-v1:0",
            Self::Ollama => "qwen3:32b",
            Self::OpenRouter => "anthropic/claude-sonnet-4",
            Self::Xai => "grok-4",
            Self::Copilot => "gpt-4.1",
        }
    }

    /// Default nominal context window in tokens for display telemetry.
    pub const fn default_context_window(self) -> u64 {
        match self {
            Self::OpenAi | Self::Azure | Self::Xai => 256_000,
            Self::Anthropic | Self::Bedrock | Self::OpenRouter => 200_000,
            Self::Google | Self::Vertex => 1_000_000,
            Self::Ollama | Self::Copilot => 128_000,
        }
    }

    /// Whether the runtime must refuse tool calls without a unique ID from this provider.
    ///
    /// Google, Vertex and Ollama may leave the ID out. They match results by position and name,
    /// and refuse empty and duplicate IDs themselves.
    pub const fn native_correlation_policy(self) -> NativeCorrelationPolicy {
        match self {
            Self::Google | Self::Vertex | Self::Ollama => NativeCorrelationPolicy::ProviderHandled,
            Self::OpenAi
            | Self::Anthropic
            | Self::Bedrock
            | Self::Azure
            | Self::OpenRouter
            | Self::Xai
            | Self::Copilot => NativeCorrelationPolicy::RequireUniqueNonEmpty,
        }
    }

    /// Environment variable / catalog hints surfaced in diagnostics and error messages.
    pub const fn env_var_hints(self) -> &'static [&'static str] {
        match self {
            Self::OpenAi => &[
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
                "~/.oms/agent/models.yml",
            ],
            Self::Anthropic => &[
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_OAUTH_TOKEN",
                "ANTHROPIC_BASE_URL",
            ],
            Self::Google => &[
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
                "GOOGLE_OAUTH_ACCESS_TOKEN",
            ],
            Self::Bedrock => &[
                "AWS_BEARER_TOKEN_BEDROCK",
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "AWS_PROFILE",
                "AWS_REGION",
                "AWS_WEB_IDENTITY_TOKEN_FILE",
                "BEDROCK_GUARDRAIL_ID",
            ],
            Self::Ollama => &["OLLAMA_HOST", "OLLAMA_BASE_URL", "OLLAMA_API_KEY"],
            Self::Azure => &[
                "AZURE_OPENAI_API_KEY",
                "AZURE_OPENAI_ENTRA_TOKEN",
                "AZURE_OPENAI_ENDPOINT",
                "AZURE_OPENAI_RESOURCE_NAME",
            ],
            Self::Vertex => &[
                "GOOGLE_CLOUD_PROJECT",
                "GOOGLE_CLOUD_LOCATION",
                "VERTEX_ACCESS_TOKEN",
                "GOOGLE_OAUTH_ACCESS_TOKEN",
                "VERTEX_ENDPOINT",
            ],
            Self::OpenRouter => &["OPENROUTER_API_KEY"],
            Self::Xai => &["XAI_API_KEY", "XAI_BASE_URL", "XAI_REGION"],
            Self::Copilot => &[
                "GITHUB_COPILOT_TOKEN",
                "GITHUB_TOKEN",
                "COPILOT_API_BASE_URL",
                "COPILOT_ENTERPRISE_HOST",
            ],
        }
    }
}

#[cfg(feature = "frontend-tui")]
impl ResolvedProviderSpec {
    /// The name that selects this provider.
    pub(crate) fn provider_name(&self) -> &'static str {
        if self.from_oms_catalog {
            OMS_CATALOG
        } else {
            self.kind.as_str()
        }
    }
}

/// Returns `true` if the resolved `spec` actually forwards reasoning/thinking effort on the wire
/// (accounting for Bedrock models that support Anthropic thinking or OpenAI/Ergo reasoning).
#[cfg(feature = "frontend-tui")]
pub(crate) fn spec_supports_thinking_effort(spec: &ResolvedProviderSpec) -> bool {
    match spec.kind {
        ProviderKind::Bedrock => {
            #[cfg(feature = "provider-bedrock")]
            {
                let caps =
                    oms_provider_bedrock::BedrockModelCapabilities::for_model(&spec.model_id);
                !matches!(
                    caps.reasoning_api,
                    oms_provider_bedrock::BedrockReasoningApiKind::None
                        | oms_provider_bedrock::BedrockReasoningApiKind::AmazonNovaTextOnly
                )
            }
            #[cfg(not(feature = "provider-bedrock"))]
            {
                let lower = spec.model_id.to_ascii_lowercase();
                lower.contains("claude")
                    || lower.contains("fable")
                    || lower.contains("ergo")
                    || lower.starts_with("openai.")
                    || lower.contains("gpt-5")
                    || lower.contains("gpt-oss")
            }
        }
        ProviderKind::OpenAi
        | ProviderKind::Anthropic
        | ProviderKind::Google
        | ProviderKind::Ollama
        | ProviderKind::Azure
        | ProviderKind::Vertex
        | ProviderKind::OpenRouter
        | ProviderKind::Xai
        | ProviderKind::Copilot => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_providers_without_reliable_ids_handle_correlation() {
        let handled: Vec<_> = ProviderKind::ALL
            .into_iter()
            .filter(|kind| {
                kind.native_correlation_policy() == NativeCorrelationPolicy::ProviderHandled
            })
            .collect();
        assert_eq!(
            handled,
            [
                ProviderKind::Google,
                ProviderKind::Ollama,
                ProviderKind::Vertex
            ]
        );
    }

    #[test]
    fn provider_kind_parse_accepts_all_aliases() {
        assert_eq!(ProviderKind::parse("openai"), Some(ProviderKind::OpenAi));
        assert_eq!(
            ProviderKind::parse("openai-compat"),
            Some(ProviderKind::OpenAi)
        );
        assert_eq!(ProviderKind::parse("claude"), Some(ProviderKind::Anthropic));
        assert_eq!(ProviderKind::parse("gemini"), Some(ProviderKind::Google));
        assert_eq!(ProviderKind::parse("aws"), Some(ProviderKind::Bedrock));
        assert_eq!(ProviderKind::parse("grok"), Some(ProviderKind::Xai));
        assert_eq!(
            ProviderKind::parse("github-copilot"),
            Some(ProviderKind::Copilot)
        );
        assert_eq!(ProviderKind::parse("copilot"), Some(ProviderKind::Copilot));
        assert_eq!(ProviderKind::parse("unknown-xyz"), None);
    }
}
