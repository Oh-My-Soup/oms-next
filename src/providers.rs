//! Modular Slot 1 provider discovery, model target parsing, and brokered provider
//! construction for lean-by-default `oms-next`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Every optional provider crate (`oms-provider-*`) is strictly `#[cfg(feature = "...")]`-gated.
//! - All provider credentials flow strictly through [`ScopedHttpCredentialBroker`] (or
//!   `ScopedAwsCredentialBroker` for AWS Bedrock `SigV4`) with `RedirectPolicy::DenyAll`
//!   and [`StreamingLiteralRedactor`] scrubbing. Raw keys are NEVER echoed in errors or `Debug`.

#![forbid(unsafe_code)]

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use oms_contracts::SessionId;
#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-bedrock",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use oms_contracts::{InjectionReceipt, ProviderAccountAffinity, RedirectPolicy, SecretHandleId};
#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-bedrock",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use oms_sdk::HttpCredentialBroker;
use oms_sdk::Provider;
#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-bedrock",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use oms_security_runtime::{
    BrokerSecretEntry, DEFAULT_MAX_PATTERN_BYTES, MIN_REDACTED_KEY_BYTES, ProtectedSecret,
    ScopedHttpCredentialBroker, canonical_origin,
};
use oms_security_runtime::{LiveEpochFence, StreamingLiteralRedactor};
use oms_storage_sqlite::SqliteSessionStore;
use serde::{Deserialize, Serialize};
#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-bedrock",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use url::Url;

use crate::{
    config::{OmsNextConfig, OmsResult},
    modules,
};

/// Live callback invoked with redacted thinking/reasoning deltas emitted by providers.
pub type ThinkingDeltaHook = Arc<dyn Fn(&str) + Send + Sync>;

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
}

impl ProviderKind {
    /// Complete ordered list of all 9 opt-in provider kinds.
    pub const ALL: [Self; 9] = [
        Self::OpenAi,
        Self::Anthropic,
        Self::Google,
        Self::Bedrock,
        Self::Ollama,
        Self::Azure,
        Self::Vertex,
        Self::OpenRouter,
        Self::Xai,
    ];

    /// Parse a provider identifier or common alias (case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai-compat" | "openai-responses" | "openai-completions"
            | "oms-catalog" => Some(Self::OpenAi),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "google" | "gemini" | "google-gemini" => Some(Self::Google),
            "bedrock" | "aws" | "aws-bedrock" => Some(Self::Bedrock),
            "ollama" => Some(Self::Ollama),
            "azure" | "azure-openai" => Some(Self::Azure),
            "vertex" | "google-vertex" => Some(Self::Vertex),
            "openrouter" => Some(Self::OpenRouter),
            "xai" | "grok" => Some(Self::Xai),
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
        }
    }

    /// Default nominal context window in tokens for display telemetry.
    pub const fn default_context_window(self) -> u64 {
        match self {
            Self::OpenAi | Self::Azure | Self::Xai => 256_000,
            Self::Anthropic | Self::Bedrock | Self::OpenRouter => 200_000,
            Self::Google | Self::Vertex => 1_000_000,
            Self::Ollama => 128_000,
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
        }
    }
}

/// Returns `true` if `kind` wires reasoning/thinking effort into its provider request config (`H31`).
pub const fn provider_supports_thinking_effort(kind: ProviderKind) -> bool {
    match kind {
        ProviderKind::OpenAi
        | ProviderKind::Anthropic
        | ProviderKind::Google
        | ProviderKind::Bedrock
        | ProviderKind::Ollama
        | ProviderKind::Azure
        | ProviderKind::Vertex
        | ProviderKind::OpenRouter
        | ProviderKind::Xai => true,
    }
}

/// Returns `true` if the resolved `spec` actually forwards reasoning/thinking effort on the wire
/// (accounting for Bedrock models that support Anthropic thinking or OpenAI/Ergo reasoning) (`H31`).
pub fn spec_supports_thinking_effort(spec: &ResolvedProviderSpec) -> bool {
    if !provider_supports_thinking_effort(spec.kind) {
        return false;
    }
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
        _ => true,
    }
}

/// Compile-time and runtime credential discovery status for one provider.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderStatus {
    pub kind: ProviderKind,
    pub compiled: bool,
    pub configured: bool,
    pub source: String,
    pub default_model: String,
    pub env_hints: Vec<String>,
}

/// Secret-free resolved provider specification ready for display or [`build_provider`].
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedProviderSpec {
    pub kind: ProviderKind,
    pub provider_id: String,
    pub model_id: String,
    pub display_name: String,
    pub endpoint_url: String,
    pub thinking_effort: String,
    pub context_window_tokens: u64,
    pub source: String,
    pub from_oms_catalog: bool,
}

/// Instantiated Slot 1 [`Provider`] paired with its [`ResolvedProviderSpec`] and
/// [`StreamingLiteralRedactor`] bound to any active credentials.
pub struct BuiltProvider {
    pub spec: ResolvedProviderSpec,
    pub provider: Arc<dyn Provider>,
    pub redactor: StreamingLiteralRedactor,
}

impl fmt::Debug for BuiltProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuiltProvider")
            .field("spec", &self.spec)
            .field("provider_id", &self.provider.provider_id())
            .field("redactor", &self.redactor)
            .finish()
    }
}

const VALID_EFFORT_SUFFIXES: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

fn is_valid_effort_token(token: &str) -> bool {
    let lower = token.trim().to_ascii_lowercase();
    VALID_EFFORT_SUFFIXES.contains(&lower.as_str())
}

/// Parse a target string of the form `[provider/]model[:effort]`.
///
/// Only strips a trailing `:effort` suffix when the suffix matches
/// `off|minimal|low|medium|high|xhigh|max`, preserving model tags like `ollama/qwen3:32b`
/// and Bedrock inference IDs like `us.anthropic.claude-sonnet-4-20250514-v1:0`.
pub fn parse_model_target(raw: &str) -> (Option<ProviderKind>, String, Option<String>) {
    parse_model_target_for_provider(raw, None)
}

/// Parse a target string of the form `[provider/]model[:effort]` with an optional explicitly
/// selected provider (`M14`).
///
/// When `explicit_provider` is `Some(exp)` (e.g. `--provider openrouter` or
/// `default_provider = "openrouter"`), a leading `<prefix>/` is stripped ONLY when `prefix`
/// parses to `exp` (so `openrouter/anthropic/claude-sonnet-4` strips only `openrouter/` ->
/// `anthropic/claude-sonnet-4`, while `anthropic/claude-sonnet-4` keeps `anthropic/claude-sonnet-4`
/// intact instead of stripping a different provider's prefix!).
pub fn parse_model_target_for_provider(
    raw: &str,
    explicit_provider: Option<ProviderKind>,
) -> (Option<ProviderKind>, String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (explicit_provider, String::new(), None);
    }

    let (without_effort, effort) = match trimmed.rsplit_once(':') {
        Some((head, tail)) if !head.is_empty() && is_valid_effort_token(tail) => {
            (head, Some(tail.trim().to_ascii_lowercase()))
        }
        _ => (trimmed, None),
    };

    if let Some((prefix, rest)) = without_effort.split_once('/') {
        let rest_trimmed = rest.trim();
        if !rest_trimmed.is_empty() {
            if let Some(prefix_kind) = ProviderKind::parse(prefix) {
                match explicit_provider {
                    Some(exp) if prefix_kind == exp => {
                        return (Some(exp), rest_trimmed.to_owned(), effort);
                    }
                    Some(exp) => {
                        return (Some(exp), without_effort.trim().to_owned(), effort);
                    }
                    None => {
                        return (Some(prefix_kind), rest_trimmed.to_owned(), effort);
                    }
                }
            }
        }
    }

    (explicit_provider, without_effort.trim().to_owned(), effort)
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn resolve_oms_agent_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Some(env_dir) = non_empty_env("OMS_AGENT_DIR") {
        return Some(PathBuf::from(env_dir));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".oms").join("agent"))
}

fn oms_catalog_models_file(agent_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = resolve_oms_agent_dir(agent_dir)?;
    let models_path = dir.join("models.yml");
    models_path.is_file().then_some(models_path)
}

/// Discover compile-time feature presence and runtime credential/catalog configuration
/// for all 9 `ProviderKind`s without ever exposing secret values.
pub fn discover_provider_statuses(oms_agent_dir: Option<&Path>) -> Vec<ProviderStatus> {
    let resolved_agent_dir = resolve_oms_agent_dir(oms_agent_dir);
    let catalog_exists = resolved_agent_dir
        .as_deref()
        .is_some_and(|dir| dir.join("models.yml").is_file());

    ProviderKind::ALL
        .into_iter()
        .map(|kind| {
            let (configured, source, default_model) = match kind {
                ProviderKind::OpenAi => {
                    let base_model = kind.default_model().to_owned();
                    if catalog_exists {
                        #[cfg(feature = "provider-openai")]
                        {
                            if let Some(dir) = resolved_agent_dir.as_deref() {
                                match oms_provider_openai::load_live_model_from_agent_dir(
                                    dir, None, None,
                                ) {
                                    Ok(loaded) => (
                                        true,
                                        format!(
                                            "~/.oms/agent/models.yml ({}/{})",
                                            loaded.profile.provider_id, loaded.profile.model_id
                                        ),
                                        loaded.profile.model_id,
                                    ),
                                    Err(_) if non_empty_env("OPENAI_API_KEY").is_some() => {
                                        (true, "env:OPENAI_API_KEY".to_owned(), base_model)
                                    }
                                    Err(_) => (
                                        true,
                                        "~/.oms/agent/models.yml (catalog detected)".to_owned(),
                                        base_model,
                                    ),
                                }
                            } else {
                                (false, "not configured".to_owned(), base_model)
                            }
                        }
                        #[cfg(not(feature = "provider-openai"))]
                        {
                            (
                                true,
                                "~/.oms/agent/models.yml (catalog detected; enable provider-openai)"
                                    .to_owned(),
                                base_model,
                            )
                        }
                    } else if non_empty_env("OPENAI_API_KEY").is_some() {
                        (true, "env:OPENAI_API_KEY".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Anthropic => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("ANTHROPIC_API_KEY").is_some() {
                        (true, "env:ANTHROPIC_API_KEY".to_owned(), base_model)
                    } else if non_empty_env("ANTHROPIC_OAUTH_TOKEN").is_some() {
                        (true, "env:ANTHROPIC_OAUTH_TOKEN".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Google => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("GEMINI_API_KEY").is_some() {
                        (true, "env:GEMINI_API_KEY".to_owned(), base_model)
                    } else if non_empty_env("GOOGLE_API_KEY").is_some() {
                        (true, "env:GOOGLE_API_KEY".to_owned(), base_model)
                    } else if non_empty_env("GOOGLE_OAUTH_ACCESS_TOKEN").is_some() {
                        (true, "env:GOOGLE_OAUTH_ACCESS_TOKEN".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Bedrock => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("AWS_BEARER_TOKEN_BEDROCK").is_some() {
                        (true, "env:AWS_BEARER_TOKEN_BEDROCK".to_owned(), base_model)
                    } else if non_empty_env("AWS_ACCESS_KEY_ID").is_some()
                        && non_empty_env("AWS_SECRET_ACCESS_KEY").is_some()
                    {
                        (
                            true,
                            "env:AWS_ACCESS_KEY_ID+AWS_SECRET_ACCESS_KEY".to_owned(),
                            base_model,
                        )
                    } else if non_empty_env("AWS_WEB_IDENTITY_TOKEN_FILE").is_some()
                        && non_empty_env("AWS_ROLE_ARN").is_some()
                    {
                        (true, "env:web-identity(EKS IRSA)".to_owned(), base_model)
                    } else if non_empty_env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").is_some()
                        || non_empty_env("AWS_CONTAINER_CREDENTIALS_FULL_URI").is_some()
                    {
                        (true, "env:ECS container credentials".to_owned(), base_model)
                    } else {
                        #[cfg(feature = "provider-bedrock")]
                        {
                            let allow_proc = matches!(
                                non_empty_env("OMS_AWS_ALLOW_CREDENTIAL_PROCESS")
                                    .as_deref()
                                    .map(str::to_ascii_lowercase)
                                    .as_deref(),
                                Some("1" | "true")
                            );
                            let probe_opts =
                                oms_provider_bedrock::AwsProfileProbeOptions::default()
                                    .with_allow_credential_process(allow_proc);
                            if oms_provider_bedrock::has_configured_aws_profile_with_options(
                                None,
                                probe_opts,
                                &oms_provider_bedrock::ProcessAwsEnv,
                            ) {
                                let prof = oms_provider_bedrock::resolve_aws_profile(None);
                                (true, format!("aws-profile:{prof}"), base_model)
                            } else {
                                (false, "not configured".to_owned(), base_model)
                            }
                        }
                        #[cfg(not(feature = "provider-bedrock"))]
                        {
                            let aws_creds = std::env::var_os("HOME")
                                .map(|home| PathBuf::from(home).join(".aws").join("credentials"))
                                .is_some_and(|path| path.is_file());
                            let aws_cfg = std::env::var_os("HOME")
                                .map(|home| PathBuf::from(home).join(".aws").join("config"))
                                .is_some_and(|path| path.is_file());
                            if non_empty_env("AWS_PROFILE").is_some() || aws_creds || aws_cfg {
                                (
                                    true,
                                    "aws-profile (detected; enable provider-bedrock)".to_owned(),
                                    base_model,
                                )
                            } else {
                                (false, "not configured".to_owned(), base_model)
                            }
                        }
                    }
                }
                ProviderKind::Ollama => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("OLLAMA_HOST").is_some() {
                        (true, "env:OLLAMA_HOST".to_owned(), base_model)
                    } else if non_empty_env("OLLAMA_BASE_URL").is_some() {
                        (true, "env:OLLAMA_BASE_URL".to_owned(), base_model)
                    } else if non_empty_env("OLLAMA_API_KEY").is_some() {
                        (true, "env:OLLAMA_API_KEY".to_owned(), base_model)
                    } else {
                        (
                            false,
                            "local default http://127.0.0.1:11434".to_owned(),
                            base_model,
                        )
                    }
                }
                ProviderKind::Azure => {
                    let base_model = kind.default_model().to_owned();
                    let has_auth = non_empty_env("AZURE_OPENAI_API_KEY").is_some()
                        || non_empty_env("AZURE_OPENAI_ENTRA_TOKEN").is_some();
                    let has_target = non_empty_env("AZURE_OPENAI_ENDPOINT").is_some()
                        || non_empty_env("AZURE_OPENAI_BASE_URL").is_some()
                        || non_empty_env("AZURE_OPENAI_RESOURCE_NAME").is_some();
                    if has_auth && has_target {
                        let auth_src = if non_empty_env("AZURE_OPENAI_API_KEY").is_some() {
                            "AZURE_OPENAI_API_KEY"
                        } else {
                            "AZURE_OPENAI_ENTRA_TOKEN"
                        };
                        (true, format!("env:{auth_src}"), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Vertex => {
                    let base_model = kind.default_model().to_owned();
                    let has_project = non_empty_env("GOOGLE_CLOUD_PROJECT").is_some();
                    let has_token = non_empty_env("VERTEX_ACCESS_TOKEN").is_some()
                        || non_empty_env("GOOGLE_OAUTH_ACCESS_TOKEN").is_some();
                    if has_project && has_token {
                        let tok_src = if non_empty_env("VERTEX_ACCESS_TOKEN").is_some() {
                            "VERTEX_ACCESS_TOKEN"
                        } else {
                            "GOOGLE_OAUTH_ACCESS_TOKEN"
                        };
                        (
                            true,
                            format!("env:GOOGLE_CLOUD_PROJECT+{tok_src}"),
                            base_model,
                        )
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::OpenRouter => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("OPENROUTER_API_KEY").is_some() {
                        (true, "env:OPENROUTER_API_KEY".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Xai => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("XAI_API_KEY").is_some() {
                        (true, "env:XAI_API_KEY".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
            };

            ProviderStatus {
                kind,
                compiled: kind.is_compiled(),
                configured,
                source,
                default_model,
                env_hints: kind
                    .env_var_hints()
                    .iter()
                    .map(|hint| (*hint).to_owned())
                    .collect(),
            }
        })
        .collect()
}

fn default_endpoint_for_provider(kind: ProviderKind, model_id: &str) -> String {
    match kind {
        ProviderKind::OpenAi => {
            if let Some(base) = non_empty_env("OPENAI_BASE_URL") {
                normalize_openai_endpoint(&base)
            } else {
                "https://api.openai.com/v1/responses".to_owned()
            }
        }
        ProviderKind::Anthropic => {
            if let Some(base) = non_empty_env("ANTHROPIC_BASE_URL") {
                normalize_anthropic_endpoint(&base)
            } else {
                "https://api.anthropic.com/v1/messages".to_owned()
            }
        }
        ProviderKind::Google => non_empty_env("GEMINI_API_BASE_URL")
            .or_else(|| non_empty_env("GOOGLE_GEMINI_BASE_URL"))
            .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".to_owned()),
        ProviderKind::Bedrock => {
            let base =
                non_empty_env("AWS_BEDROCK_ENDPOINT").or_else(|| non_empty_env("BEDROCK_BASE_URL"));
            #[cfg(feature = "provider-bedrock")]
            {
                let profile =
                    non_empty_env("AWS_PROFILE").or_else(|| non_empty_env("AWS_DEFAULT_PROFILE"));
                let guardrail_id = non_empty_env("BEDROCK_GUARDRAIL_ID");
                let region = oms_provider_bedrock::resolve_bedrock_region(
                    model_id,
                    None,
                    profile.as_deref(),
                    guardrail_id.as_deref(),
                    base.as_deref(),
                );
                oms_provider_bedrock::resolve_bedrock_converse_endpoint(
                    &region,
                    model_id,
                    base.as_deref(),
                )
                .unwrap_or_else(|_| {
                    format!(
                        "https://bedrock-runtime.{region}.amazonaws.com/model/{model_id}/converse-stream"
                    )
                })
            }
            #[cfg(not(feature = "provider-bedrock"))]
            {
                if let Some(base) = base {
                    base
                } else {
                    let region = non_empty_env("AWS_REGION")
                        .or_else(|| non_empty_env("AWS_DEFAULT_REGION"))
                        .unwrap_or_else(|| "us-east-1".to_owned());
                    format!(
                        "https://bedrock-runtime.{region}.amazonaws.com/model/{model_id}/converse-stream"
                    )
                }
            }
        }
        ProviderKind::Ollama => {
            let base = non_empty_env("OLLAMA_HOST")
                .or_else(|| non_empty_env("OLLAMA_BASE_URL"))
                .unwrap_or_else(|| "http://127.0.0.1:11434".to_owned());
            normalize_ollama_endpoint(&base)
        }
        ProviderKind::Azure => {
            if let Some(ep) = non_empty_env("AZURE_OPENAI_ENDPOINT")
                .or_else(|| non_empty_env("AZURE_OPENAI_BASE_URL"))
            {
                ep
            } else if let Some(res) = non_empty_env("AZURE_OPENAI_RESOURCE_NAME") {
                format!("https://{res}.openai.azure.com/openai/v1/responses")
            } else {
                "https://<resource>.openai.azure.com/openai/v1/responses".to_owned()
            }
        }
        ProviderKind::Vertex => {
            if let Some(ov) = non_empty_env("VERTEX_ENDPOINT")
                .or_else(|| non_empty_env("VERTEX_ENDPOINT_OVERRIDE"))
            {
                normalize_vertex_base_url(&ov)
            } else {
                let project =
                    non_empty_env("GOOGLE_CLOUD_PROJECT").unwrap_or_else(|| "<project>".to_owned());
                let location =
                    non_empty_env("GOOGLE_CLOUD_LOCATION").unwrap_or_else(|| "global".to_owned());
                let host = if location == "global" {
                    "aiplatform.googleapis.com".to_owned()
                } else if location == "us" || location == "eu" {
                    format!("aiplatform.{location}.rep.googleapis.com")
                } else {
                    format!("{location}-aiplatform.googleapis.com")
                };
                format!(
                    "https://{host}/v1/projects/{project}/locations/{location}/publishers/google/models/{model_id}:streamGenerateContent?alt=sse"
                )
            }
        }
        ProviderKind::OpenRouter => {
            let base = non_empty_env("OPENROUTER_BASE_URL")
                .unwrap_or_else(|| "https://openrouter.ai/api/v1/chat/completions".to_owned());
            normalize_openrouter_endpoint(&base)
        }
        ProviderKind::Xai => {
            if let Some(base) = non_empty_env("XAI_BASE_URL") {
                normalize_xai_endpoint_str(&base)
            } else {
                let base = match non_empty_env("XAI_REGION")
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("us-east-1") => "https://us-east-1.api.x.ai/v1",
                    Some("eu-west-1") => "https://eu-west-1.api.x.ai/v1",
                    _ => "https://api.x.ai/v1",
                };
                format!("{base}/chat/completions")
            }
        }
    }
}

fn normalize_openai_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/responses") || trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/responses")
    } else {
        format!("{trimmed}/v1/responses")
    }
}

fn normalize_anthropic_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/messages") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

fn normalize_ollama_endpoint(raw: &str) -> String {
    let mut trimmed = raw.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_suffix("/api/chat") {
        trimmed = rest.trim_end_matches('/');
    } else if let Some(rest) = trimmed.strip_suffix("/api") {
        trimmed = rest.trim_end_matches('/');
    }
    if trimmed.is_empty() {
        "http://127.0.0.1:11434/api/chat".to_owned()
    } else {
        format!("{trimmed}/api/chat")
    }
}

fn normalize_openrouter_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/api/v1") || trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/api/v1/chat/completions")
    }
}

fn normalize_xai_endpoint_str(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") || trimmed.ends_with("/responses") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

/// Normalize a Vertex AI endpoint override (either a base URL such as `https://gateway/v1`
/// or a full `:streamGenerateContent?alt=sse` / `:generateContent` resource URL) into a clean
/// base URL suitable for `VertexGeminiConfig::with_endpoint_override` (`M16`).
///
/// Unrecognized query parameters (such as `?key=...`) are intentionally preserved verbatim so
/// `VertexGeminiConfig::validate()` still rejects them fail-closed.
fn normalize_vertex_base_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((base, suffix)) = trimmed.split_once("/projects/") {
        let is_vertex_action =
            suffix.contains(":streamGenerateContent") || suffix.contains(":generateContent");
        let query_is_safe = match suffix.split_once('?') {
            None => true,
            Some((_, query)) => query.is_empty() || query == "alt=sse",
        };
        if is_vertex_action && query_is_safe {
            return base.trim_end_matches('/').to_owned();
        }
    }
    trimmed.trim_end_matches('/').to_owned()
}

fn resolve_endpoint_for_spec(
    kind: ProviderKind,
    model_id: &str,
    cli_endpoint: Option<&str>,
    cfg_endpoint: Option<&str>,
) -> String {
    let explicit = cli_endpoint
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            cfg_endpoint
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });

    match explicit {
        Some(raw) => match kind {
            ProviderKind::OpenAi => normalize_openai_endpoint(raw),
            ProviderKind::Anthropic => normalize_anthropic_endpoint(raw),
            ProviderKind::Ollama => normalize_ollama_endpoint(raw),
            ProviderKind::OpenRouter => normalize_openrouter_endpoint(raw),
            ProviderKind::Xai => normalize_xai_endpoint_str(raw),
            ProviderKind::Vertex => normalize_vertex_base_url(raw),
            ProviderKind::Google | ProviderKind::Bedrock | ProviderKind::Azure => raw.to_owned(),
        },
        None => default_endpoint_for_provider(kind, model_id),
    }
}

#[cfg(feature = "provider-openai")]
fn try_resolve_oms_catalog(
    agent_dir: &Path,
    selector: Option<&str>,
    cli_endpoint: Option<&str>,
    cfg_endpoint: Option<&str>,
    explicit_effort: Option<&str>,
    fallback_effort: &str,
    explicit_catalog: bool,
) -> OmsResult<Option<ResolvedProviderSpec>> {
    let models_path = agent_dir.join("models.yml");
    if !models_path.is_file() {
        if explicit_catalog {
            return Err(format!(
                "explicit `oms-catalog` provider requested, but catalog file `{}` does not exist",
                models_path.display()
            ));
        }
        return Ok(None);
    }

    let loaded =
        match oms_provider_openai::load_live_model_from_agent_dir(agent_dir, selector, None) {
            Ok(loaded) => loaded,
            Err(err) => {
                if explicit_catalog {
                    return Err(format!(
                        "failed resolving model from explicit `oms-catalog` (`{}`): {err}",
                        models_path.display()
                    ));
                }
                return Ok(None);
            }
        };

    let endpoint_url = cli_endpoint
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            cfg_endpoint
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .map_or_else(
            || loaded.profile.endpoint_url.clone(),
            |ov| match loaded.profile.api_kind {
                oms_provider_openai::OpenAiApiKind::ChatCompletions => {
                    oms_provider_openai::resolve_chat_completions_endpoint(ov)
                }
                oms_provider_openai::OpenAiApiKind::Responses => {
                    oms_provider_openai::resolve_responses_endpoint(ov)
                }
            },
        );

    let thinking_effort = explicit_effort
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(
            || {
                if loaded.profile.thinking_effort.trim().is_empty() {
                    fallback_effort.to_owned()
                } else {
                    loaded.profile.thinking_effort.clone()
                }
            },
            str::to_ascii_lowercase,
        );

    Ok(Some(ResolvedProviderSpec {
        kind: ProviderKind::OpenAi,
        provider_id: loaded.profile.provider_id.clone(),
        model_id: loaded.profile.model_id.clone(),
        display_name: loaded.profile.display_name.clone(),
        endpoint_url,
        thinking_effort,
        context_window_tokens: loaded.profile.context_window_tokens,
        source: "~/.oms/agent/models.yml".to_owned(),
        from_oms_catalog: true,
    }))
}

fn no_compiled_providers_error() -> String {
    let hint = modules::format_enable_hint("provider-anthropic", None);
    format!(
        "No LLM provider module is compiled into this lean `oms-next` build.\n\
         Pick one or more providers (provider-openai, provider-anthropic, provider-google, \
         provider-bedrock, provider-ollama, provider-azure, provider-vertex, \
         provider-openrouter, provider-xai) or run `oms-next init`.\n\
         {hint}"
    )
}

fn build_spec_for_kind(
    kind: ProviderKind,
    model_id: String,
    effort: String,
    cli_endpoint: Option<&str>,
    cfg_endpoint: Option<&str>,
    source: String,
) -> ResolvedProviderSpec {
    let effective_model = if model_id.trim().is_empty() {
        kind.default_model().to_owned()
    } else {
        model_id
    };
    let endpoint_url =
        resolve_endpoint_for_spec(kind, &effective_model, cli_endpoint, cfg_endpoint);
    let display_name = format!("{}/{}", kind.as_str(), effective_model);
    let context_window_tokens = {
        #[cfg(feature = "provider-bedrock")]
        if kind == ProviderKind::Bedrock {
            oms_provider_bedrock::BedrockModelCapabilities::for_model(&effective_model)
                .default_context_window
        } else {
            kind.default_context_window()
        }
        #[cfg(not(feature = "provider-bedrock"))]
        {
            kind.default_context_window()
        }
    };
    ResolvedProviderSpec {
        kind,
        provider_id: kind.as_str().to_owned(),
        model_id: effective_model,
        display_name,
        endpoint_url,
        thinking_effort: effort,
        context_window_tokens,
        source,
        from_oms_catalog: false,
    }
}

/// Resolve the active provider specification following strict priority:
/// 1. CLI `--provider` / `--model`
/// 2. Persistent `cfg.default_provider` / `cfg.default_model`
/// 3. `~/.oms/agent/` catalog when `provider-openai` is compiled and `models.yml` exists
/// 4. First compiled AND env-configured provider (or local Ollama if compiled and no env keys exist)
/// 5. Crisp error with [`modules::format_enable_hint`] when no provider is compiled or configured.
pub fn resolve_active_provider_spec(
    cfg: &OmsNextConfig,
    cli_provider: Option<&str>,
    cli_model: Option<&str>,
    cli_endpoint: Option<&str>,
    oms_agent_dir: Option<&Path>,
) -> OmsResult<ResolvedProviderSpec> {
    resolve_active_provider_spec_with_effort(
        cfg,
        cli_provider,
        cli_model,
        cli_endpoint,
        None,
        oms_agent_dir,
    )
}

/// Variant of [`resolve_active_provider_spec`] honoring an explicit `thinking_effort_override`
/// (`--thinking-effort`, `/model <effort>`, or `Shift+Tab`) across direct providers and
/// `oms-catalog` entries (`H31`, `M14`, `M15`, `M16`).
pub fn resolve_active_provider_spec_with_effort(
    cfg: &OmsNextConfig,
    cli_provider: Option<&str>,
    cli_model: Option<&str>,
    cli_endpoint: Option<&str>,
    thinking_effort_override: Option<&str>,
    oms_agent_dir: Option<&Path>,
) -> OmsResult<ResolvedProviderSpec> {
    let effective_agent_dir = resolve_oms_agent_dir(
        oms_agent_dir.or_else(|| cfg.oms_agent_dir.as_deref().map(Path::new)),
    );
    let cfg_endpoint = cfg.endpoint_override.as_deref();
    let explicit_effort_override = thinking_effort_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let default_effort = explicit_effort_override.clone().unwrap_or_else(|| {
        if cfg.thinking_effort.trim().is_empty() {
            "high".to_owned()
        } else {
            cfg.thinking_effort.trim().to_ascii_lowercase()
        }
    });

    let cli_provider_raw = cli_provider
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let cli_model_raw = cli_model.map(str::trim).filter(|value| !value.is_empty());
    let cfg_provider_raw = cfg
        .default_provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let cfg_model_raw = cfg
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let cli_explicit_catalog =
        cli_provider_raw.is_some_and(|name| name.eq_ignore_ascii_case("oms-catalog"));
    let cfg_explicit_catalog =
        cfg_provider_raw.is_some_and(|name| name.eq_ignore_ascii_case("oms-catalog"));

    let cli_provider_kind = match cli_provider_raw {
        Some(raw) => Some(ProviderKind::parse(raw).ok_or_else(|| {
            format!(
                "unknown provider `{raw}` (expected one of: openai, anthropic, google, bedrock, ollama, azure, vertex, openrouter, xai, oms-catalog)"
            )
        })?),
        None => None,
    };

    let cfg_provider_kind = match cfg_provider_raw {
        Some(raw) => Some(ProviderKind::parse(raw).ok_or_else(|| {
            format!(
                "unknown default_provider `{raw}` in config (expected one of: openai, anthropic, google, bedrock, ollama, azure, vertex, openrouter, xai, oms-catalog)"
            )
        })?),
        None => None,
    };

    // `M14`: Preserve different provider prefixes inside model IDs (e.g. `--provider openrouter
    // --model anthropic/claude-sonnet-4` keeps `anthropic/claude-sonnet-4`), stripping ONLY a
    // matching outer prefix when an explicit provider is supplied.
    let (cli_model_kind, cli_model_id, cli_model_effort) = cli_model_raw
        .map_or((None, String::new(), None), |raw| {
            parse_model_target_for_provider(raw, cli_provider_kind)
        });
    let (cfg_model_kind, cfg_model_id, cfg_model_effort) = cfg_model_raw
        .map_or((None, String::new(), None), |raw| {
            parse_model_target_for_provider(raw, cfg_provider_kind)
        });

    let statuses = discover_provider_statuses(effective_agent_dir.as_deref());
    let first_compiled_configured = statuses
        .iter()
        .find(|status| status.compiled && status.configured)
        .map(|status| status.kind);
    let any_compiled = ProviderKind::ALL.iter().any(|kind| kind.is_compiled());

    // Priority 1: Explicit CLI `--provider` and/or `--model`
    if cli_provider_kind.is_some() || cli_model_raw.is_some() {
        let chosen_kind = cli_provider_kind
            .or(cli_model_kind)
            .or(cfg_provider_kind)
            .or(cfg_model_kind)
            .or(first_compiled_configured)
            .or_else(|| {
                ProviderKind::Ollama
                    .is_compiled()
                    .then_some(ProviderKind::Ollama)
            })
            .or_else(|| {
                ProviderKind::ALL
                    .into_iter()
                    .find(|kind| kind.is_compiled())
            })
            .ok_or_else(no_compiled_providers_error)?;

        if !chosen_kind.is_compiled() {
            return Err(modules::format_enable_hint(
                chosen_kind.feature_name(),
                None,
            ));
        }

        // `M15`: Distinguish explicit `oms-catalog` selection (propagates errors) from
        // implicit auto-discovery (falls through cleanly on error).
        #[cfg(feature = "provider-openai")]
        if chosen_kind == ProviderKind::OpenAi
            && (cli_explicit_catalog
                || (cli_provider_kind.is_none()
                    && cli_model_kind.is_none()
                    && oms_catalog_models_file(effective_agent_dir.as_deref()).is_some()))
        {
            let effort_override_for_cat = explicit_effort_override
                .as_deref()
                .or(cli_model_effort.as_deref());
            match effective_agent_dir.as_deref() {
                Some(dir) => {
                    if let Some(spec) = try_resolve_oms_catalog(
                        dir,
                        cli_model_raw,
                        cli_endpoint,
                        cfg_endpoint,
                        effort_override_for_cat,
                        &default_effort,
                        cli_explicit_catalog,
                    )? {
                        return Ok(spec);
                    }
                }
                None if cli_explicit_catalog => {
                    return Err(
                        "explicit `oms-catalog` provider requested, but cannot resolve `~/.oms/agent` directory (HOME / OMS_AGENT_DIR unset)"
                            .to_owned(),
                    );
                }
                None => {}
            }
        }

        let effort = explicit_effort_override
            .or(cli_model_effort)
            .unwrap_or(default_effort);
        let model = if !cli_model_id.is_empty() {
            cli_model_id
        } else if cfg_provider_kind == Some(chosen_kind) && !cfg_model_id.is_empty() {
            cfg_model_id
        } else {
            chosen_kind.default_model().to_owned()
        };
        return Ok(build_spec_for_kind(
            chosen_kind,
            model,
            effort,
            cli_endpoint,
            cfg_endpoint,
            "cli".to_owned(),
        ));
    }

    // Priority 2: Persistent config `default_provider` / `default_model`
    if cfg_provider_kind.is_some() || cfg_model_raw.is_some() {
        let chosen_kind = cfg_provider_kind
            .or(cfg_model_kind)
            .or(first_compiled_configured)
            .or_else(|| {
                ProviderKind::Ollama
                    .is_compiled()
                    .then_some(ProviderKind::Ollama)
            })
            .or_else(|| {
                ProviderKind::ALL
                    .into_iter()
                    .find(|kind| kind.is_compiled())
            })
            .ok_or_else(no_compiled_providers_error)?;

        if !chosen_kind.is_compiled() {
            return Err(modules::format_enable_hint(
                chosen_kind.feature_name(),
                None,
            ));
        }

        #[cfg(feature = "provider-openai")]
        if chosen_kind == ProviderKind::OpenAi
            && (cfg_explicit_catalog
                || (cfg_provider_kind.is_none()
                    && cfg_model_kind.is_none()
                    && oms_catalog_models_file(effective_agent_dir.as_deref()).is_some()))
        {
            let effort_override_for_cat = explicit_effort_override
                .as_deref()
                .or(cfg_model_effort.as_deref());
            match effective_agent_dir.as_deref() {
                Some(dir) => {
                    if let Some(spec) = try_resolve_oms_catalog(
                        dir,
                        cfg_model_raw,
                        cli_endpoint,
                        cfg_endpoint,
                        effort_override_for_cat,
                        &default_effort,
                        cfg_explicit_catalog,
                    )? {
                        return Ok(spec);
                    }
                }
                None if cfg_explicit_catalog => {
                    return Err(
                        "config `default_provider = \"oms-catalog\"` requested, but cannot resolve `~/.oms/agent` directory (HOME / OMS_AGENT_DIR unset)"
                            .to_owned(),
                    );
                }
                None => {}
            }
        }

        let effort = explicit_effort_override
            .or(cfg_model_effort)
            .unwrap_or(default_effort);
        let model = if cfg_model_id.is_empty() {
            chosen_kind.default_model().to_owned()
        } else {
            cfg_model_id
        };
        return Ok(build_spec_for_kind(
            chosen_kind,
            model,
            effort,
            cli_endpoint,
            cfg_endpoint,
            "config".to_owned(),
        ));
    }

    // Silence unused variable lints when `provider-openai` is not compiled.
    let _ = (cli_explicit_catalog, cfg_explicit_catalog);

    // Priority 3: `~/.oms/agent/models.yml` implicit auto-discovery when `provider-openai` is compiled
    #[cfg(feature = "provider-openai")]
    if let Some(dir) = effective_agent_dir.as_deref() {
        if let Some(spec) = try_resolve_oms_catalog(
            dir,
            None,
            cli_endpoint,
            cfg_endpoint,
            explicit_effort_override.as_deref(),
            &default_effort,
            false,
        )? {
            return Ok(spec);
        }
    }

    // Priority 4: First compiled AND env-configured provider
    if let Some(status) = statuses
        .iter()
        .find(|status| status.compiled && status.configured)
    {
        return Ok(build_spec_for_kind(
            status.kind,
            status.default_model.clone(),
            default_effort,
            cli_endpoint,
            cfg_endpoint,
            status.source.clone(),
        ));
    }

    // Local Ollama needs no API key: if compiled and no env-configured cloud provider exists, default to local Ollama.
    if ProviderKind::Ollama.is_compiled() {
        return Ok(build_spec_for_kind(
            ProviderKind::Ollama,
            ProviderKind::Ollama.default_model().to_owned(),
            default_effort,
            cli_endpoint,
            cfg_endpoint,
            "local-default:ollama".to_owned(),
        ));
    }

    // Priority 5: No compiled providers vs compiled-but-unconfigured providers
    if !any_compiled {
        if oms_catalog_models_file(effective_agent_dir.as_deref()).is_some() {
            return Err(format!(
                "Detected `~/.oms/agent/models.yml`, but `provider-openai` is not enabled in this lean build.\n{}",
                modules::format_enable_hint("provider-openai", None)
            ));
        }
        return Err(no_compiled_providers_error());
    }

    let compiled_hints: Vec<String> = statuses
        .iter()
        .filter(|status| status.compiled)
        .map(|status| {
            format!(
                "  - {} (set {})",
                status.kind.as_str(),
                status.env_hints.join(" / ")
            )
        })
        .collect();
    Err(format!(
        "No configured provider credentials found for compiled provider(s):\n{}\nRun `oms-next init` or export one of the environment variables above.",
        compiled_hints.join("\n")
    ))
}

// ============================================================================
// Shared Broker / Redactor Helpers (compiled only when >=1 provider is enabled)
// ============================================================================

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-bedrock",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
fn build_redactor_for_secrets(secrets: &[(&str, &str)]) -> OmsResult<StreamingLiteralRedactor> {
    let mut protected = Vec::new();
    let mut max_len = DEFAULT_MAX_PATTERN_BYTES;
    for &(id, val) in secrets {
        if val.len() >= MIN_REDACTED_KEY_BYTES {
            max_len = max_len.max(val.len());
            protected.push(ProtectedSecret::new(
                id,
                val.as_bytes().to_vec(),
                b"[REDACTED]".to_vec(),
            ));
        }
    }
    StreamingLiteralRedactor::new(protected, max_len)
        .map_err(|error| format!("failed to build streaming secret redactor: {error}"))
}

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-bedrock",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
fn build_account_affinity(tag: &str) -> OmsResult<ProviderAccountAffinity> {
    let mut sanitized = String::with_capacity(tag.len());
    for ch in tag.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':') {
            sanitized.push(ch);
        } else {
            sanitized.push('-');
        }
        if sanitized.len() >= 64 {
            break;
        }
    }
    if sanitized.is_empty() {
        sanitized.push_str("oms-next");
    }
    ProviderAccountAffinity::new(sanitized)
        .map_err(|error| format!("invalid provider account affinity: {error}"))
}

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-bedrock",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
fn build_http_broker(
    epochs: LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
    secret: Option<(SecretHandleId, String, &str, Vec<String>)>,
) -> OmsResult<Arc<ScopedHttpCredentialBroker>> {
    let broker = ScopedHttpCredentialBroker::new(epochs)
        .map_err(|error| format!("failed to construct HTTP credential broker: {error}"))?
        .with_redactor(redactor.clone());

    if let Some((handle, value, target_url, allowed_paths)) = secret {
        let parsed = Url::parse(target_url)
            .map_err(|error| format!("invalid provider endpoint URL `{target_url}`: {error}"))?;
        let origin = canonical_origin(&parsed)
            .map_err(|error| format!("invalid provider endpoint origin `{target_url}`: {error}"))?;
        let entry = BrokerSecretEntry::new(handle, value, vec![origin], allowed_paths)
            .map_err(|error| format!("failed to register scoped provider credential: {error}"))?;
        broker
            .register_secret(entry)
            .map_err(|error| format!("failed to store credential in HTTP broker: {error}"))?;
    }

    Ok(Arc::new(broker))
}

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
fn require_first_env(vars: &[&str], provider_label: &str) -> OmsResult<(&'static str, String)> {
    // Preserve static names via lookup across provided slice.
    for &name in vars {
        if let Some(val) = non_empty_env(name) {
            return Ok((
                match name {
                    "OPENAI_API_KEY" => "OPENAI_API_KEY",
                    "ANTHROPIC_API_KEY" => "ANTHROPIC_API_KEY",
                    "ANTHROPIC_OAUTH_TOKEN" => "ANTHROPIC_OAUTH_TOKEN",
                    "GEMINI_API_KEY" => "GEMINI_API_KEY",
                    "GOOGLE_API_KEY" => "GOOGLE_API_KEY",
                    "GOOGLE_OAUTH_ACCESS_TOKEN" => "GOOGLE_OAUTH_ACCESS_TOKEN",
                    "AWS_BEARER_TOKEN_BEDROCK" => "AWS_BEARER_TOKEN_BEDROCK",
                    "AWS_ACCESS_KEY_ID" => "AWS_ACCESS_KEY_ID",
                    "AWS_SECRET_ACCESS_KEY" => "AWS_SECRET_ACCESS_KEY",
                    "AZURE_OPENAI_API_KEY" => "AZURE_OPENAI_API_KEY",
                    "AZURE_OPENAI_ENTRA_TOKEN" => "AZURE_OPENAI_ENTRA_TOKEN",
                    "GOOGLE_CLOUD_PROJECT" => "GOOGLE_CLOUD_PROJECT",
                    "VERTEX_ACCESS_TOKEN" => "VERTEX_ACCESS_TOKEN",
                    "OPENROUTER_API_KEY" => "OPENROUTER_API_KEY",
                    "XAI_API_KEY" => "XAI_API_KEY",
                    _ => "PROVIDER_SECRET",
                },
                val,
            ));
        }
    }
    Err(format!(
        "missing credentials for `{provider_label}` provider: set {}",
        vars.join(" or ")
    ))
}

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-ollama",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
fn wrap_redacted_thinking_hook(
    hook: Option<ThinkingDeltaHook>,
    redactor: StreamingLiteralRedactor,
) -> Option<ThinkingDeltaHook> {
    hook.map(|inner| -> ThinkingDeltaHook {
        Arc::new(move |delta: &str| {
            if delta.is_empty() {
                return;
            }
            let clean =
                String::from_utf8_lossy(&redactor.redact_bytes(delta.as_bytes())).into_owned();
            if !clean.is_empty() {
                inner(&clean);
            }
        })
    })
}

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-bedrock",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
fn resolve_sqlite_receipt(
    store: &SqliteSessionStore,
    session_id: SessionId,
    redactor: &StreamingLiteralRedactor,
    receipt: &InjectionReceipt,
) -> Option<String> {
    let bytes = store
        .load_receipt_content(&receipt.injection_id, session_id)
        .ok()?;
    // Older versions stored contributions without redacting them.
    String::from_utf8(redactor.redact_bytes(&bytes)).ok()
}

// ============================================================================
// Per-Provider Builders (strictly `#[cfg(feature = "provider-...")]`-gated)
// ============================================================================

#[cfg(feature = "provider-openai")]
fn build_openai_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
    oms_agent_dir: Option<&Path>,
) -> OmsResult<BuiltProvider> {
    use oms_provider_openai::{
        AnyOpenAiProvider, ChatCompletionsCompat, ContributionResolver, EpochProvider,
        EpochSnapshot, OpenAiApiKind, OpenAiChatCompletionsConfig, OpenAiChatCompletionsProvider,
        OpenAiResponsesConfig, OpenAiResponsesProvider, default_oms_agent_dir,
        load_live_model_from_agent_dir, resolve_chat_completions_endpoint,
        resolve_responses_endpoint,
    };

    struct OpenAiEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for OpenAiEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct OpenAiContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for OpenAiContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    let epoch_adapter: Arc<dyn EpochProvider> = Arc::new(OpenAiEpochAdapter {
        fence: epochs.clone(),
    });

    if spec.from_oms_catalog {
        let dir = oms_agent_dir
            .map(Path::to_path_buf)
            .or_else(default_oms_agent_dir)
            .ok_or_else(|| "cannot resolve `~/.oms/agent` catalog directory".to_owned())?;
        let full_selector = format!(
            "{}/{}:{}",
            spec.provider_id, spec.model_id, spec.thinking_effort
        );
        let mut loaded = load_live_model_from_agent_dir(
            &dir,
            Some(full_selector.as_str()),
            Some(epochs.clone()),
        )
        .or_else(|_| {
            load_live_model_from_agent_dir(&dir, Some(spec.model_id.as_str()), Some(epochs.clone()))
        })
        .or_else(|_| load_live_model_from_agent_dir(&dir, None, Some(epochs)))
        .map_err(|error| {
            format!("failed to load brokered live model from `~/.oms/agent`: {error}")
        })?;

        let desired_url = match loaded.profile.api_kind {
            OpenAiApiKind::ChatCompletions => resolve_chat_completions_endpoint(&spec.endpoint_url),
            OpenAiApiKind::Responses => resolve_responses_endpoint(&spec.endpoint_url),
        };
        if !desired_url.is_empty() && desired_url != loaded.profile.endpoint_url {
            let parsed = Url::parse(&desired_url).map_err(|error| {
                format!("invalid catalog endpoint override `{desired_url}`: {error}")
            })?;
            let origin = canonical_origin(&parsed)
                .map_err(|error| format!("invalid catalog endpoint origin: {error}"))?;
            let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
                vec![parsed.path().to_owned()]
            } else {
                Vec::new()
            };
            let secret_str = String::from_utf8(loaded.protected_secret.literal.clone())
                .map_err(|_| "brokered catalog API key is not valid UTF-8".to_owned())?;
            loaded
                .http_broker
                .register_secret(
                    BrokerSecretEntry::new(
                        loaded.profile.secret_handle.clone(),
                        secret_str,
                        vec![origin],
                        allowed_paths,
                    )
                    .map_err(|error| {
                        format!("failed to re-register brokered catalog secret: {error}")
                    })?,
                )
                .map_err(|error| format!("failed to update catalog HTTP broker: {error}"))?;
            loaded.profile.endpoint_url = desired_url;
        }

        // Propagate any runtime/CLI thinking_effort override into the catalog profile (`H31`).
        if !spec.thinking_effort.trim().is_empty() {
            spec.thinking_effort
                .trim()
                .clone_into(&mut loaded.profile.thinking_effort);
        }

        let broker: Arc<dyn HttpCredentialBroker> = Arc::clone(&loaded.http_broker) as _;
        let redactor = loaded.redactor.clone();
        let contrib_adapter: Arc<dyn ContributionResolver> = Arc::new(OpenAiContribAdapter {
            store,
            session_id,
            redactor: redactor.clone(),
        });
        let any_provider = match loaded.profile.api_kind {
            OpenAiApiKind::ChatCompletions => {
                let mut cfg = loaded
                    .profile
                    .to_chat_completions_config()
                    .map_err(|error| {
                        format!("invalid OpenAI Chat Completions catalog config: {error}")
                    })?;
                cfg.instructions_override = system_instructions;
                if spec.thinking_effort.eq_ignore_ascii_case("off")
                    || spec.thinking_effort.eq_ignore_ascii_case("none")
                {
                    cfg.reasoning_effort = None;
                }
                let mut provider = OpenAiChatCompletionsProvider::new(cfg, broker)
                    .map_err(|error| {
                        format!("failed to construct OpenAiChatCompletionsProvider: {error}")
                    })?
                    .with_epoch_provider(epoch_adapter)
                    .with_contribution_resolver(contrib_adapter);
                if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
                    provider = provider.with_thinking_callback(cb);
                }
                AnyOpenAiProvider::ChatCompletions(provider)
            }
            OpenAiApiKind::Responses => {
                let mut cfg = loaded
                    .profile
                    .to_responses_config()
                    .map_err(|error| format!("invalid OpenAI Responses catalog config: {error}"))?;
                cfg.instructions_override = system_instructions;
                let provider = OpenAiResponsesProvider::new(cfg, broker)
                    .map_err(|error| {
                        format!("failed to construct OpenAiResponsesProvider: {error}")
                    })?
                    .with_epoch_provider(epoch_adapter)
                    .with_contribution_resolver(contrib_adapter);
                AnyOpenAiProvider::Responses(provider)
            }
        };

        return Ok(BuiltProvider {
            spec: spec.clone(),
            provider: any_provider.into_arc_provider(),
            redactor,
        });
    }

    // Direct `OPENAI_API_KEY` mode (Responses API or Chat Completions when endpoint ends with `/chat/completions`).
    let (_, api_key) = require_first_env(&["OPENAI_API_KEY"], "openai")?;
    let redactor = build_redactor_for_secrets(&[("openai_api_key", &api_key)])?;
    let contrib_adapter: Arc<dyn ContributionResolver> = Arc::new(OpenAiContribAdapter {
        store,
        session_id,
        redactor: redactor.clone(),
    });
    let secret_handle = SecretHandleId::new("openai-api-key")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let use_chat = spec
        .endpoint_url
        .trim()
        .trim_end_matches('/')
        .ends_with("/chat/completions");
    let resolved_endpoint = if use_chat {
        resolve_chat_completions_endpoint(&spec.endpoint_url)
    } else {
        resolve_responses_endpoint(&spec.endpoint_url)
    };
    let parsed = Url::parse(&resolved_endpoint)
        .map_err(|error| format!("invalid OpenAI endpoint URL `{resolved_endpoint}`: {error}"))?;
    let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
        vec![parsed.path().to_owned()]
    } else {
        Vec::new()
    };
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs,
        &redactor,
        Some((
            secret_handle.clone(),
            api_key,
            &resolved_endpoint,
            allowed_paths,
        )),
    )? as _;
    let affinity = build_account_affinity("oms-next-openai")?;

    let any_provider = if use_chat {
        let mut cfg = OpenAiChatCompletionsConfig::new(
            resolved_endpoint,
            spec.model_id.clone(),
            affinity,
            secret_handle,
        )
        .with_compat(ChatCompletionsCompat::default())
        .with_redirect_policy(RedirectPolicy::DenyAll);
        if let Some(sys) = system_instructions {
            cfg = cfg.with_instructions_override(sys);
        }
        if !spec.thinking_effort.eq_ignore_ascii_case("off")
            && !spec.thinking_effort.trim().is_empty()
        {
            cfg = cfg.with_reasoning_effort(spec.thinking_effort.clone());
        }
        let mut provider = OpenAiChatCompletionsProvider::new(cfg, broker)
            .map_err(|error| format!("failed to construct OpenAiChatCompletionsProvider: {error}"))?
            .with_epoch_provider(epoch_adapter)
            .with_contribution_resolver(contrib_adapter);
        if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
            provider = provider.with_thinking_callback(cb);
        }
        AnyOpenAiProvider::ChatCompletions(provider)
    } else {
        let mut cfg = OpenAiResponsesConfig::new(
            resolved_endpoint,
            spec.model_id.clone(),
            affinity,
            secret_handle,
        )
        .with_redirect_policy(RedirectPolicy::DenyAll);
        if let Some(sys) = system_instructions {
            cfg = cfg.with_instructions_override(sys);
        }
        if !spec.thinking_effort.eq_ignore_ascii_case("off")
            && !spec.thinking_effort.eq_ignore_ascii_case("none")
            && !spec.thinking_effort.trim().is_empty()
        {
            cfg = cfg.with_reasoning_effort(spec.thinking_effort.trim());
        }
        let provider = OpenAiResponsesProvider::new(cfg, broker)
            .map_err(|error| format!("failed to construct OpenAiResponsesProvider: {error}"))?
            .with_epoch_provider(epoch_adapter)
            .with_contribution_resolver(contrib_adapter);
        AnyOpenAiProvider::Responses(provider)
    };

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: any_provider.into_arc_provider(),
        redactor,
    })
}

#[cfg(feature = "provider-anthropic")]
fn build_anthropic_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    use oms_provider_anthropic::{
        AnthropicAuthMode, AnthropicMessagesConfig, AnthropicMessagesProvider,
        AnthropicThinkingConfig, ContributionResolver, EpochProvider, EpochSnapshot,
    };

    struct AnthropicEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for AnthropicEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct AnthropicContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for AnthropicContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    let (env_name, secret_val) =
        require_first_env(&["ANTHROPIC_API_KEY", "ANTHROPIC_OAUTH_TOKEN"], "anthropic")?;
    let auth_mode = if env_name == "ANTHROPIC_OAUTH_TOKEN" {
        AnthropicAuthMode::OAuthBearer
    } else {
        AnthropicAuthMode::ApiKey
    };

    let redactor = build_redactor_for_secrets(&[("anthropic_secret", &secret_val)])?;
    let secret_handle = SecretHandleId::new("anthropic-api-key")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let endpoint = normalize_anthropic_endpoint(&spec.endpoint_url);
    let parsed = Url::parse(&endpoint)
        .map_err(|error| format!("invalid Anthropic endpoint URL `{endpoint}`: {error}"))?;
    let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
        vec![parsed.path().to_owned()]
    } else {
        Vec::new()
    };
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some((secret_handle.clone(), secret_val, &endpoint, allowed_paths)),
    )? as _;

    let affinity = build_account_affinity("oms-next-anthropic")?;
    let mut cfg =
        AnthropicMessagesConfig::new(endpoint, spec.model_id.clone(), affinity, secret_handle)
            .with_auth_mode(auth_mode)
            .with_prompt_caching(true)
            .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(sys) = system_instructions {
        cfg = cfg.with_system_override(sys);
    }

    let thinking_budget = match spec.thinking_effort.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some(1_024u32),
        "low" => Some(2_048u32),
        "medium" => Some(4_096u32),
        "high" => Some(8_192u32),
        "xhigh" | "max" => Some(16_384u32),
        _ => None,
    };
    if let Some(budget) = thinking_budget {
        cfg = cfg
            .with_thinking(AnthropicThinkingConfig::enabled_with_budget(budget))
            .with_max_tokens(budget.saturating_add(4_096).max(8_192));
    }

    let provider = AnthropicMessagesProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct AnthropicMessagesProvider: {error}"))?
        .with_epoch_provider(Arc::new(AnthropicEpochAdapter { fence: epochs }))
        .with_contribution_resolver(Arc::new(AnthropicContribAdapter {
            store,
            session_id,
            redactor: redactor.clone(),
        }));

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}

#[cfg(feature = "provider-google")]
fn build_google_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    use oms_provider_google::{
        ContributionResolver, EpochProvider, EpochSnapshot, GoogleAuthMode, GoogleGeminiConfig,
        GoogleGeminiProvider, GoogleThinkingConfig, GoogleThinkingLevel,
    };

    struct GoogleEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for GoogleEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct GoogleContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for GoogleContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    let (env_name, secret_val) = require_first_env(
        &[
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_OAUTH_ACCESS_TOKEN",
        ],
        "google",
    )?;
    let auth_mode = if env_name == "GOOGLE_OAUTH_ACCESS_TOKEN" {
        GoogleAuthMode::OAuthBearer
    } else {
        GoogleAuthMode::ApiKeyHeader
    };

    let redactor = build_redactor_for_secrets(&[("google_api_key", &secret_val)])?;
    let secret_handle = SecretHandleId::new("google-api-key")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let base_url = spec.endpoint_url.trim().to_owned();
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some((secret_handle.clone(), secret_val, &base_url, Vec::new())),
    )? as _;

    let affinity = build_account_affinity("oms-next-google")?;
    let mut cfg = GoogleGeminiConfig::new(base_url, spec.model_id.clone(), affinity, secret_handle)
        .with_auth_mode(auth_mode)
        .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(sys) = system_instructions {
        cfg = cfg.with_system_instruction_override(sys);
    }

    let level = match spec.thinking_effort.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some(GoogleThinkingLevel::Minimal),
        "low" => Some(GoogleThinkingLevel::Low),
        "medium" => Some(GoogleThinkingLevel::Medium),
        "high" | "xhigh" | "max" => Some(GoogleThinkingLevel::High),
        _ => None,
    };
    if let Some(lvl) = level {
        cfg = cfg.with_thinking(GoogleThinkingConfig::with_level(lvl));
    }

    let provider = GoogleGeminiProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct GoogleGeminiProvider: {error}"))?
        .with_epoch_provider(Arc::new(GoogleEpochAdapter { fence: epochs }))
        .with_contribution_resolver(Arc::new(GoogleContribAdapter {
            store,
            session_id,
            redactor: redactor.clone(),
        }));

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}

#[cfg(feature = "provider-bedrock")]
fn build_bedrock_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    use oms_contracts::BlobRef;
    use oms_provider_bedrock::{
        AwsCredentialChain, AwsCredentialChainOptions, BedrockAuthMode, BedrockConfig,
        BedrockConverseProvider, BedrockGuardrailConfig, BedrockGuardrailTrace,
        BedrockModelCapabilities, ContributionResolver, DynamicAwsCredentialBroker, EpochProvider,
        EpochSnapshot, ImageBlobResolver, extract_aws_regional_bedrock_host_region,
        resolve_bedrock_region,
    };

    struct BedrockEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for BedrockEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct BedrockContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for BedrockContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    struct BedrockImageBlobAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
    }
    impl ImageBlobResolver for BedrockImageBlobAdapter {
        fn resolve_image(&self, blob_ref: &BlobRef, _media_type: &str) -> Option<Vec<u8>> {
            let scope = oms_storage_sqlite::session_blob_scope(self.session_id);
            self.store.load_blob_scoped(blob_ref, &scope).ok()
        }
    }

    let profile = non_empty_env("AWS_PROFILE").or_else(|| non_empty_env("AWS_DEFAULT_PROFILE"));
    let guardrail_id = non_empty_env("BEDROCK_GUARDRAIL_ID");
    let guardrail_cfg = guardrail_id.as_deref().map(|id| {
        let mut guardrail = BedrockGuardrailConfig::new(id);
        if let Some(ver) = non_empty_env("BEDROCK_GUARDRAIL_VERSION") {
            guardrail = guardrail.with_version(ver);
        }
        if let Some(trace) = non_empty_env("BEDROCK_GUARDRAIL_TRACE")
            .as_deref()
            .and_then(BedrockGuardrailTrace::parse)
        {
            guardrail = guardrail.with_trace(trace);
        }
        guardrail
    });

    // Preserve any AWS regional hostname region BEFORE normalizing `/model/...` away so an
    // explicit `--endpoint https://bedrock-runtime.eu-west-1.amazonaws.com/model/...` is
    // never silently downgraded to `us-east-1`.
    let raw_spec_endpoint = spec.endpoint_url.trim();
    let explicit_endpoint_region = non_empty_env("AWS_BEDROCK_ENDPOINT")
        .or_else(|| non_empty_env("BEDROCK_BASE_URL"))
        .as_deref()
        .and_then(extract_aws_regional_bedrock_host_region)
        .or_else(|| extract_aws_regional_bedrock_host_region(raw_spec_endpoint));

    // Derive optional custom base URL if caller overrode endpoint (strip `/model/.../converse-stream`).
    let custom_base = non_empty_env("AWS_BEDROCK_ENDPOINT")
        .or_else(|| non_empty_env("BEDROCK_BASE_URL"))
        .or_else(|| {
            if raw_spec_endpoint.is_empty() {
                return None;
            }
            if let Some((prefix, _)) = raw_spec_endpoint.split_once("/model/") {
                if extract_aws_regional_bedrock_host_region(prefix).is_some() {
                    None
                } else {
                    Some(prefix.to_owned())
                }
            } else if extract_aws_regional_bedrock_host_region(raw_spec_endpoint).is_some() {
                None
            } else {
                Some(raw_spec_endpoint.to_owned())
            }
        });

    let region = resolve_bedrock_region(
        &spec.model_id,
        explicit_endpoint_region.as_deref(),
        profile.as_deref(),
        guardrail_id.as_deref(),
        custom_base.as_deref(),
    );

    let caps = BedrockModelCapabilities::for_model(&spec.model_id);
    let thinking_cfg = caps.thinking_config_for_effort(&spec.thinking_effort);
    let force_cache = matches!(
        non_empty_env("AWS_BEDROCK_FORCE_CACHE")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true")
    );

    let affinity = build_account_affinity(&format!("oms-next-bedrock-{region}"))?;
    let epoch_adapter: Arc<dyn EpochProvider> = Arc::new(BedrockEpochAdapter {
        fence: epochs.clone(),
    });
    let contrib_store = store.clone();
    let contrib_adapter = |redactor: &StreamingLiteralRedactor| -> Arc<dyn ContributionResolver> {
        Arc::new(BedrockContribAdapter {
            store: contrib_store,
            session_id,
            redactor: redactor.clone(),
        })
    };
    let image_adapter: Arc<dyn ImageBlobResolver> =
        Arc::new(BedrockImageBlobAdapter { store, session_id });

    let configure_common = |mut cfg: BedrockConfig| -> BedrockConfig {
        cfg = cfg
            .apply_model_capabilities(&caps)
            .with_force_prompt_caching(force_cache)
            .with_max_retries(2)
            .with_redirect_policy(RedirectPolicy::DenyAll);
        if let Some(ref prof) = profile {
            cfg = cfg.with_profile(prof.clone());
        }
        if let Some(ref base) = custom_base {
            cfg = cfg.with_base_url(base.clone());
        }
        if let Some(sys) = system_instructions {
            cfg = cfg.with_system_override(sys);
        }
        if let Some(ref guardrail) = guardrail_cfg {
            cfg = cfg.with_guardrail(guardrail.clone());
        }
        if let Some(ref thinking) = thinking_cfg {
            cfg = cfg.with_thinking(thinking.clone());
        }
        cfg
    };

    if let Some(bearer) = non_empty_env("AWS_BEARER_TOKEN_BEDROCK") {
        let redactor = build_redactor_for_secrets(&[("bedrock_bearer", &bearer)])?;
        let secret_handle = SecretHandleId::new("bedrock-bearer-token")
            .map_err(|error| format!("invalid secret handle: {error}"))?;
        let cfg = configure_common(BedrockConfig::new(
            region,
            spec.model_id.clone(),
            affinity,
            BedrockAuthMode::BearerToken {
                secret_handle: secret_handle.clone(),
            },
        ));
        let resolved_url = cfg
            .endpoint_url_for_model(&spec.model_id)
            .map_err(|error| format!("invalid Bedrock endpoint configuration: {error}"))?;
        let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
            epochs,
            &redactor,
            Some((secret_handle, bearer, &resolved_url, Vec::new())),
        )? as _;
        let provider = BedrockConverseProvider::new_with_bearer(cfg, broker)
            .map_err(|error| {
                format!("failed to construct BedrockConverseProvider (bearer): {error}")
            })?
            .with_epoch_provider(epoch_adapter)
            .with_contribution_resolver(contrib_adapter(&redactor))
            .with_image_resolver(image_adapter);
        let mut resolved_spec = spec.clone();
        resolved_spec.endpoint_url = resolved_url;
        resolved_spec.context_window_tokens = caps.default_context_window;
        return Ok(BuiltProvider {
            spec: resolved_spec,
            provider: Arc::new(provider),
            redactor,
        });
    }

    // Dynamic 5-tier AWS credential chain (env -> Web Identity -> ~/.aws profile/SSO/role_arn -> ECS -> IMDSv2).
    let mut secret_pairs: Vec<(&str, String)> = Vec::new();
    if let Some(sk) = non_empty_env("AWS_SECRET_ACCESS_KEY") {
        secret_pairs.push(("aws_secret_access_key", sk));
    }
    if let Some(st) = non_empty_env("AWS_SESSION_TOKEN") {
        secret_pairs.push(("aws_session_token", st));
    }
    let secret_refs: Vec<(&str, &str)> = secret_pairs
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let redactor = build_redactor_for_secrets(&secret_refs)?;
    let secret_handle = SecretHandleId::new("bedrock-sigv4-dynamic")
        .map_err(|error| format!("invalid secret handle: {error}"))?;

    let cfg = configure_common(BedrockConfig::new(
        region,
        spec.model_id.clone(),
        affinity,
        BedrockAuthMode::SigV4 {
            secret_handle: secret_handle.clone(),
        },
    ));

    let resolved_url = cfg
        .endpoint_url_for_model(&spec.model_id)
        .map_err(|error| format!("invalid Bedrock endpoint configuration: {error}"))?;
    let parsed = Url::parse(&resolved_url)
        .map_err(|error| format!("invalid Bedrock endpoint URL `{resolved_url}`: {error}"))?;
    let origin = canonical_origin(&parsed)
        .map_err(|error| format!("invalid Bedrock endpoint origin: {error}"))?;

    let allow_credential_process = matches!(
        non_empty_env("OMS_AWS_ALLOW_CREDENTIAL_PROCESS")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true")
    );
    let chain = Arc::new(
        AwsCredentialChain::new_default(
            AwsCredentialChainOptions::default()
                .with_allow_credential_process(allow_credential_process),
        )
        .map_err(|error| format!("failed to initialize AWS credential chain: {error}"))?,
    );

    let underlying_http: Arc<dyn HttpCredentialBroker> =
        build_http_broker(epochs.clone(), &redactor, None)? as _;
    let aws_broker = DynamicAwsCredentialBroker::new(
        epochs,
        chain,
        underlying_http,
        secret_handle,
        profile,
        vec![origin],
        Vec::new(),
    )
    .map_err(|error| format!("failed to construct DynamicAwsCredentialBroker: {error}"))?;

    let provider = BedrockConverseProvider::new_with_sigv4(cfg, Arc::new(aws_broker))
        .map_err(|error| format!("failed to construct BedrockConverseProvider (SigV4): {error}"))?
        .with_epoch_provider(epoch_adapter)
        .with_contribution_resolver(contrib_adapter(&redactor))
        .with_image_resolver(image_adapter);

    let mut resolved_spec = spec.clone();
    resolved_spec.endpoint_url = resolved_url;
    resolved_spec.context_window_tokens = caps.default_context_window;

    Ok(BuiltProvider {
        spec: resolved_spec,
        provider: Arc::new(provider),
        redactor,
    })
}

#[cfg(feature = "provider-ollama")]
fn build_ollama_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
    use oms_provider_ollama::{
        ContributionResolver, EpochProvider, EpochSnapshot, OllamaChatConfig, OllamaChatProvider,
        OllamaReasoningEffort,
    };

    struct OllamaEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for OllamaEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct OllamaContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for OllamaContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    let affinity = build_account_affinity("oms-next-ollama")?;
    let mut cfg = OllamaChatConfig::new(Some(&spec.endpoint_url), spec.model_id.clone(), affinity)
        .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(sys) = system_instructions {
        cfg = cfg.with_system_override(sys);
    }

    let effort = match spec.thinking_effort.trim().to_ascii_lowercase().as_str() {
        "off" => Some(OllamaReasoningEffort::Off),
        "minimal" => Some(OllamaReasoningEffort::Minimal),
        "low" => Some(OllamaReasoningEffort::Low),
        "medium" => Some(OllamaReasoningEffort::Medium),
        "high" => Some(OllamaReasoningEffort::High),
        "xhigh" => Some(OllamaReasoningEffort::XHigh),
        "max" => Some(OllamaReasoningEffort::Max),
        _ => None,
    };
    if let Some(chosen) = effort {
        cfg = cfg.with_reasoning_effort(chosen);
    }

    let (redactor, broker): (StreamingLiteralRedactor, Arc<dyn HttpCredentialBroker>) =
        if let Some(api_key) = non_empty_env("OLLAMA_API_KEY") {
            let redactor = build_redactor_for_secrets(&[("ollama_api_key", &api_key)])?;
            let secret_handle = SecretHandleId::new("ollama-api-key")
                .map_err(|error| format!("invalid secret handle: {error}"))?;
            let parsed = Url::parse(&cfg.endpoint_url).map_err(|error| {
                format!(
                    "invalid Ollama endpoint URL `{}`: {error}",
                    cfg.endpoint_url
                )
            })?;
            let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
                vec![parsed.path().to_owned()]
            } else {
                Vec::new()
            };
            let http_broker = build_http_broker(
                epochs.clone(),
                &redactor,
                Some((
                    secret_handle.clone(),
                    api_key,
                    &cfg.endpoint_url,
                    allowed_paths,
                )),
            )? as _;
            cfg = cfg.with_secret_handle(secret_handle);
            (redactor, http_broker)
        } else {
            let redactor = build_redactor_for_secrets(&[])?;
            let http_broker = build_http_broker(epochs.clone(), &redactor, None)? as _;
            (redactor, http_broker)
        };

    let mut provider = OllamaChatProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct OllamaChatProvider: {error}"))?
        .with_epoch_provider(Arc::new(OllamaEpochAdapter { fence: epochs }))
        .with_contribution_resolver(Arc::new(OllamaContribAdapter {
            store,
            session_id,
            redactor: redactor.clone(),
        }));

    if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
        provider = provider.with_thinking_callback(cb);
    }

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}

#[cfg(feature = "provider-azure")]
fn build_azure_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    use oms_provider_azure::{
        AzureAuthKind, AzureOpenAiResponsesConfig, AzureOpenAiResponsesProvider,
        AzureReasoningEffort, ContributionResolver, EpochProvider, EpochSnapshot,
    };

    struct AzureEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for AzureEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct AzureContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for AzureContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    let (env_name, secret_val) = require_first_env(
        &["AZURE_OPENAI_API_KEY", "AZURE_OPENAI_ENTRA_TOKEN"],
        "azure",
    )?;
    let auth_kind = if env_name == "AZURE_OPENAI_ENTRA_TOKEN" {
        AzureAuthKind::EntraBearer
    } else {
        AzureAuthKind::ApiKeyHeader
    };

    let redactor = build_redactor_for_secrets(&[("azure_openai_secret", &secret_val)])?;
    let secret_handle = SecretHandleId::new("azure-openai-secret")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let affinity = build_account_affinity("oms-next-azure")?;

    let explicit_endpoint = if !spec.endpoint_url.contains("<resource>")
        && !spec.endpoint_url.trim().is_empty()
    {
        Some(spec.endpoint_url.trim().to_owned())
    } else {
        non_empty_env("AZURE_OPENAI_ENDPOINT").or_else(|| non_empty_env("AZURE_OPENAI_BASE_URL"))
    };

    let mut cfg = if let Some(ep) = explicit_endpoint {
        AzureOpenAiResponsesConfig::from_base_url(
            ep,
            spec.model_id.clone(),
            affinity,
            secret_handle.clone(),
        )
    } else if let Some(resource) = non_empty_env("AZURE_OPENAI_RESOURCE_NAME") {
        AzureOpenAiResponsesConfig::from_resource(
            resource,
            spec.model_id.clone(),
            affinity,
            secret_handle.clone(),
        )
    } else {
        return Err(
            "missing Azure OpenAI target: set AZURE_OPENAI_ENDPOINT or AZURE_OPENAI_RESOURCE_NAME"
                .to_owned(),
        );
    }
    .with_auth_kind(auth_kind)
    .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(ver) = non_empty_env("AZURE_OPENAI_API_VERSION") {
        cfg = cfg.with_api_version(ver);
    }
    if let Some(dep) = non_empty_env("AZURE_OPENAI_DEPLOYMENT_NAME") {
        cfg = cfg.with_deployment_name(dep);
    }
    if let Some(map_str) = non_empty_env("AZURE_OPENAI_DEPLOYMENT_NAME_MAP") {
        cfg = cfg.with_deployment_name_map_str(&map_str);
    }
    if let Some(sys) = system_instructions {
        cfg = cfg.with_instructions_override(sys);
    }
    let effort = match spec.thinking_effort.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some(AzureReasoningEffort::Minimal),
        "low" => Some(AzureReasoningEffort::Low),
        "medium" => Some(AzureReasoningEffort::Medium),
        "high" => Some(AzureReasoningEffort::High),
        "xhigh" | "max" => Some(AzureReasoningEffort::XHigh),
        _ => None,
    };
    if let Some(chosen) = effort {
        cfg = cfg.with_reasoning_effort(chosen);
    }

    let resolved_url = cfg
        .resolve_endpoint()
        .map_err(|error| format!("invalid Azure OpenAI endpoint: {error}"))?;
    let allowed_paths = if resolved_url.path().starts_with('/') && !resolved_url.path().is_empty() {
        vec![resolved_url.path().to_owned()]
    } else {
        Vec::new()
    };
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some((
            secret_handle,
            secret_val,
            resolved_url.as_str(),
            allowed_paths,
        )),
    )? as _;

    let provider = AzureOpenAiResponsesProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct AzureOpenAiResponsesProvider: {error}"))?
        .with_epoch_provider(Arc::new(AzureEpochAdapter { fence: epochs }))
        .with_contribution_resolver(Arc::new(AzureContribAdapter {
            store,
            session_id,
            redactor: redactor.clone(),
        }));

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}

#[cfg(feature = "provider-vertex")]
fn build_vertex_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    use oms_provider_vertex::{
        ContributionResolver, EpochProvider, EpochSnapshot, VertexGeminiConfig,
        VertexGeminiProvider, VertexLocation, VertexThinkingConfig, VertexThinkingLevel,
    };

    struct VertexEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for VertexEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct VertexContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for VertexContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    let (_, project_id) = require_first_env(&["GOOGLE_CLOUD_PROJECT"], "vertex")?;
    let (_, access_token) = require_first_env(
        &["VERTEX_ACCESS_TOKEN", "GOOGLE_OAUTH_ACCESS_TOKEN"],
        "vertex",
    )?;
    let location_raw =
        non_empty_env("GOOGLE_CLOUD_LOCATION").unwrap_or_else(|| "global".to_owned());
    let location = VertexLocation::parse(&location_raw)
        .map_err(|error| format!("invalid GOOGLE_CLOUD_LOCATION `{location_raw}`: {error}"))?;

    let redactor = build_redactor_for_secrets(&[("vertex_access_token", &access_token)])?;
    let secret_handle = SecretHandleId::new("vertex-oauth-token")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let affinity = build_account_affinity(&format!("oms-next-vertex-{project_id}"))?;

    let mut cfg = VertexGeminiConfig::new(
        project_id,
        location.clone(),
        spec.model_id.clone(),
        affinity,
        secret_handle.clone(),
    )
    .with_redirect_policy(RedirectPolicy::DenyAll);

    // `M16`: Use the single endpoint already resolved with strict
    // `cli_endpoint -> cfg.endpoint_override -> env VERTEX_ENDPOINT -> default` precedence
    // (never re-reading env first and cleanly handling both base URLs and full `:streamGenerateContent` URLs).
    let normalized_spec_base = normalize_vertex_base_url(&spec.endpoint_url);
    let default_vertex_base = location
        .endpoint_host()
        .map_or_default(|host| format!("https://{host}/v1"));
    if !normalized_spec_base.is_empty()
        && !normalized_spec_base.contains("<project>")
        && normalized_spec_base != default_vertex_base
    {
        cfg = cfg.with_endpoint_override(normalized_spec_base);
    }
    if let Some(quota_proj) = non_empty_env("GOOGLE_CLOUD_QUOTA_PROJECT") {
        cfg = cfg.with_quota_project_id(quota_proj);
    }
    if let Some(sys) = system_instructions {
        cfg = cfg.with_system_instruction_override(sys);
    }

    let level = match spec.thinking_effort.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some(VertexThinkingLevel::Minimal),
        "low" => Some(VertexThinkingLevel::Low),
        "medium" => Some(VertexThinkingLevel::Medium),
        "high" | "xhigh" | "max" => Some(VertexThinkingLevel::High),
        _ => None,
    };
    if let Some(lvl) = level {
        cfg = cfg.with_thinking(VertexThinkingConfig::with_level(lvl));
    }

    let resolved_url = cfg
        .endpoint_url_for_model(&spec.model_id)
        .map_err(|error| format!("invalid Vertex AI endpoint configuration: {error}"))?;
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some((
            secret_handle,
            access_token,
            resolved_url.as_str(),
            Vec::new(),
        )),
    )? as _;

    let provider = VertexGeminiProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct VertexGeminiProvider: {error}"))?
        .with_epoch_provider(Arc::new(VertexEpochAdapter { fence: epochs }))
        .with_contribution_resolver(Arc::new(VertexContribAdapter {
            store,
            session_id,
            redactor: redactor.clone(),
        }));

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}

#[cfg(feature = "provider-openrouter")]
fn build_openrouter_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
    use oms_provider_openrouter::{
        ContributionResolver, EpochProvider, EpochSnapshot, OpenRouterConfig, OpenRouterProvider,
    };

    struct OpenRouterEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for OpenRouterEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct OpenRouterContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for OpenRouterContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    let (_, api_key) = require_first_env(&["OPENROUTER_API_KEY"], "openrouter")?;
    let redactor = build_redactor_for_secrets(&[("openrouter_api_key", &api_key)])?;
    let secret_handle = SecretHandleId::new("openrouter-api-key")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let affinity = build_account_affinity("oms-next-openrouter")?;

    let mut cfg = OpenRouterConfig::with_endpoint(
        spec.endpoint_url.clone(),
        spec.model_id.clone(),
        affinity,
        secret_handle.clone(),
    )
    .with_app_title("oms-next")
    .with_anthropic_cache_control(true)
    .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(sys) = system_instructions {
        cfg = cfg.with_instructions_override(sys);
    }
    if !spec.thinking_effort.eq_ignore_ascii_case("off") && !spec.thinking_effort.trim().is_empty()
    {
        cfg = cfg.with_reasoning_effort(spec.thinking_effort.clone());
    }

    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some((secret_handle, api_key, &cfg.endpoint_url, Vec::new())),
    )? as _;

    let mut provider = OpenRouterProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct OpenRouterProvider: {error}"))?
        .with_epoch_provider(Arc::new(OpenRouterEpochAdapter { fence: epochs }))
        .with_contribution_resolver(Arc::new(OpenRouterContribAdapter {
            store,
            session_id,
            redactor: redactor.clone(),
        }));

    if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
        provider = provider.with_thinking_callback(cb);
    }

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}

/// Map a resolved xAI base URL to its region. `XAI_REGION` is not read here: it only picks the
/// default endpoint in [`default_endpoint_for_provider`], so an explicit endpoint always wins.
#[cfg(feature = "provider-xai")]
fn xai_region_for_base_url(base_url: &str) -> oms_provider_xai::XaiRegion {
    use oms_provider_xai::{
        XAI_DEFAULT_BASE_URL, XAI_EU_WEST_1_BASE_URL, XAI_US_EAST_1_BASE_URL, XaiRegion,
    };

    match base_url {
        "" | XAI_DEFAULT_BASE_URL => XaiRegion::Default,
        XAI_US_EAST_1_BASE_URL => XaiRegion::UsEast1,
        XAI_EU_WEST_1_BASE_URL => XaiRegion::EuWest1,
        custom => XaiRegion::Custom {
            base_url: custom.to_owned(),
        },
    }
}

#[cfg(feature = "provider-xai")]
fn build_xai_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
    use oms_provider_xai::{
        ContributionResolver, EpochProvider, EpochSnapshot, XaiApiDialect, XaiConfig, XaiProvider,
        XaiReasoningEffort,
    };

    struct XaiEpochAdapter {
        fence: LiveEpochFence,
    }
    impl EpochProvider for XaiEpochAdapter {
        fn current_epochs(&self) -> EpochSnapshot {
            let cur = self.fence.current();
            EpochSnapshot {
                lease_epoch: cur.lease_epoch,
                policy_epoch: cur.policy_epoch,
                capability_epoch: cur.capability_epoch,
            }
        }
    }

    struct XaiContribAdapter {
        store: SqliteSessionStore,
        session_id: SessionId,
        redactor: StreamingLiteralRedactor,
    }
    impl ContributionResolver for XaiContribAdapter {
        fn resolve_contribution(&self, receipt: &InjectionReceipt) -> Option<String> {
            resolve_sqlite_receipt(&self.store, self.session_id, &self.redactor, receipt)
        }
    }

    let (_, api_key) = require_first_env(&["XAI_API_KEY"], "xai")?;
    let redactor = build_redactor_for_secrets(&[("xai_api_key", &api_key)])?;
    let secret_handle = SecretHandleId::new("xai-api-key")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let affinity = build_account_affinity("oms-next-xai")?;

    let trimmed_ep = spec.endpoint_url.trim().trim_end_matches('/');
    let dialect = if trimmed_ep.ends_with("/responses") {
        XaiApiDialect::Responses
    } else {
        XaiApiDialect::ChatCompletions
    };
    let base_candidate = trimmed_ep
        .strip_suffix("/chat/completions")
        .or_else(|| trimmed_ep.strip_suffix("/responses"))
        .unwrap_or(trimmed_ep);

    let mut cfg = XaiConfig::new(
        xai_region_for_base_url(base_candidate),
        spec.model_id.clone(),
        affinity,
        secret_handle.clone(),
    )
    .with_dialect(dialect)
    .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(sys) = system_instructions {
        cfg = cfg.with_instructions_override(sys);
    }
    let effort = match spec.thinking_effort.trim().to_ascii_lowercase().as_str() {
        "minimal" | "low" => Some(XaiReasoningEffort::Low),
        "medium" | "high" | "xhigh" | "max" => Some(XaiReasoningEffort::High),
        _ => None,
    };
    if let Some(chosen) = effort {
        cfg = cfg.with_reasoning_effort(chosen);
    }

    let resolved_url = cfg
        .resolved_endpoint_url()
        .map_err(|error| format!("invalid xAI endpoint configuration: {error}"))?;
    let parsed = Url::parse(&resolved_url)
        .map_err(|error| format!("invalid xAI endpoint URL `{resolved_url}`: {error}"))?;
    let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
        vec![parsed.path().to_owned()]
    } else {
        Vec::new()
    };
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some((secret_handle, api_key, &resolved_url, allowed_paths)),
    )? as _;

    let mut provider = XaiProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct XaiProvider: {error}"))?
        .with_epoch_provider(Arc::new(XaiEpochAdapter { fence: epochs }))
        .with_contribution_resolver(Arc::new(XaiContribAdapter {
            store,
            session_id,
            redactor: redactor.clone(),
        }));

    if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
        provider = provider.with_thinking_callback(cb);
    }

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}

/// Instantiate the resolved Slot 1 provider behind a scoped HTTP (or AWS `SigV4`) credential
/// broker with `RedirectPolicy::DenyAll` and streaming secret redaction.
#[allow(
    unused_variables,
    clippy::needless_pass_by_value,
    reason = "which parameters are read or consumed depends on the enabled provider features"
)]
pub fn build_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
    oms_agent_dir: Option<&Path>,
) -> OmsResult<BuiltProvider> {
    match spec.kind {
        ProviderKind::OpenAi => {
            #[cfg(feature = "provider-openai")]
            {
                build_openai_provider(
                    spec,
                    epochs,
                    store,
                    session_id,
                    system_instructions,
                    thinking_hook,
                    oms_agent_dir,
                )
            }
            #[cfg(not(feature = "provider-openai"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::OpenAi.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Anthropic => {
            #[cfg(feature = "provider-anthropic")]
            {
                build_anthropic_provider(spec, epochs, store, session_id, system_instructions)
            }
            #[cfg(not(feature = "provider-anthropic"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::Anthropic.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Google => {
            #[cfg(feature = "provider-google")]
            {
                build_google_provider(spec, epochs, store, session_id, system_instructions)
            }
            #[cfg(not(feature = "provider-google"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::Google.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Bedrock => {
            #[cfg(feature = "provider-bedrock")]
            {
                build_bedrock_provider(spec, epochs, store, session_id, system_instructions)
            }
            #[cfg(not(feature = "provider-bedrock"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::Bedrock.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Ollama => {
            #[cfg(feature = "provider-ollama")]
            {
                build_ollama_provider(
                    spec,
                    epochs,
                    store,
                    session_id,
                    system_instructions,
                    thinking_hook,
                )
            }
            #[cfg(not(feature = "provider-ollama"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::Ollama.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Azure => {
            #[cfg(feature = "provider-azure")]
            {
                build_azure_provider(spec, epochs, store, session_id, system_instructions)
            }
            #[cfg(not(feature = "provider-azure"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::Azure.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Vertex => {
            #[cfg(feature = "provider-vertex")]
            {
                build_vertex_provider(spec, epochs, store, session_id, system_instructions)
            }
            #[cfg(not(feature = "provider-vertex"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::Vertex.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::OpenRouter => {
            #[cfg(feature = "provider-openrouter")]
            {
                build_openrouter_provider(
                    spec,
                    epochs,
                    store,
                    session_id,
                    system_instructions,
                    thinking_hook,
                )
            }
            #[cfg(not(feature = "provider-openrouter"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::OpenRouter.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Xai => {
            #[cfg(feature = "provider-xai")]
            {
                build_xai_provider(
                    spec,
                    epochs,
                    store,
                    session_id,
                    system_instructions,
                    thinking_hook,
                )
            }
            #[cfg(not(feature = "provider-xai"))]
            {
                Err(modules::format_enable_hint(
                    ProviderKind::Xai.feature_name(),
                    None,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_model_target_handles_prefixes_tags_and_effort_suffixes() {
        assert_eq!(
            parse_model_target("anthropic/claude-sonnet-4-6:high"),
            (
                Some(ProviderKind::Anthropic),
                "claude-sonnet-4-6".to_owned(),
                Some("high".to_owned()),
            )
        );
        assert_eq!(
            parse_model_target("openrouter/anthropic/claude-sonnet-4:medium"),
            (
                Some(ProviderKind::OpenRouter),
                "anthropic/claude-sonnet-4".to_owned(),
                Some("medium".to_owned()),
            )
        );
        assert_eq!(
            parse_model_target("ollama/qwen3:32b"),
            (Some(ProviderKind::Ollama), "qwen3:32b".to_owned(), None)
        );
        assert_eq!(
            parse_model_target("ollama/qwen3:32b:xhigh"),
            (
                Some(ProviderKind::Ollama),
                "qwen3:32b".to_owned(),
                Some("xhigh".to_owned()),
            )
        );
        assert_eq!(
            parse_model_target("gpt-5.4:high"),
            (None, "gpt-5.4".to_owned(), Some("high".to_owned()))
        );
        assert_eq!(
            parse_model_target("bedrock/us.anthropic.claude-sonnet-4-20250514-v1:0"),
            (
                Some(ProviderKind::Bedrock),
                "us.anthropic.claude-sonnet-4-20250514-v1:0".to_owned(),
                None,
            )
        );
    }

    #[cfg(any(
        feature = "provider-openai",
        feature = "provider-anthropic",
        feature = "provider-google",
        feature = "provider-bedrock",
        feature = "provider-ollama",
        feature = "provider-azure",
        feature = "provider-vertex",
        feature = "provider-openrouter",
        feature = "provider-xai",
    ))]
    #[test]
    fn stored_contribution_is_redacted_and_short_keys_are_not_rules() {
        use oms_contracts::{
            ArtifactDigest, BlobRef, BranchId, ContentDigest, DeliveryState, EngineId,
            ExecutionContextScope, LeaseEpoch, PromptRegion, SessionHeader, StorageFence,
        };

        let secret = "sk-old-contribution-4242";
        let redactor =
            build_redactor_for_secrets(&[("placeholder", "localxx"), ("api_key", secret)]).unwrap();

        let session_id = SessionId::new(77);
        let branch_id = BranchId::new(1);
        let scope = ExecutionContextScope::Session {
            session_id,
            branch_id,
        };
        let store = SqliteSessionStore::open_in_memory().unwrap();
        let header = store
            .create_session(
                SessionHeader {
                    session_id,
                    active_branch_id: branch_id,
                    revision: 0,
                    lease_holder: EngineId::new(1),
                    lease_epoch: LeaseEpoch::initial(),
                    context_scope: scope.clone(),
                    schema_version: "0.1.0".parse().unwrap(),
                    created_at_unix_ms: 1,
                    updated_at_unix_ms: 1,
                },
                EngineId::new(1),
                LeaseEpoch::initial(),
            )
            .unwrap();
        let content = format!("deploy src/localxx with {secret}");
        let digest = ContentDigest::sha256_of(content.as_bytes());
        let receipt = InjectionReceipt {
            injection_id: "inj:old".to_owned(),
            module_digest: ArtifactDigest::sha256_of(b"module"),
            config_digest: ContentDigest::sha256_of(b"config"),
            renderer_version: "0.1.0".parse().unwrap(),
            placement: PromptRegion::SessionStartMemory,
            ordering_key: "02:old".to_owned(),
            rendered_content_ref: BlobRef::new(format!("blob:sha256:{}", digest.as_hex())).unwrap(),
            rendered_content_digest: digest,
            visibility_scope: scope,
            delivery_state: DeliveryState::Frozen,
            delivered_at_unix_ms: None,
        };
        store
            .store_frozen_receipt(
                &StorageFence {
                    session_id,
                    branch_id,
                    writer_id: EngineId::new(1),
                    expected_rev: header.revision,
                    expected_lease_epoch: header.lease_epoch,
                },
                &receipt,
                content.as_bytes(),
            )
            .unwrap();

        assert_eq!(
            resolve_sqlite_receipt(&store, session_id, &redactor, &receipt).as_deref(),
            Some("deploy src/localxx with [REDACTED]")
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
        assert_eq!(ProviderKind::parse("unknown-xyz"), None);
    }

    #[test]
    fn m14_explicit_provider_preserves_distinct_vendor_prefix_and_strips_matching_outer() {
        assert_eq!(
            parse_model_target_for_provider(
                "anthropic/claude-sonnet-4",
                Some(ProviderKind::OpenRouter)
            ),
            (
                Some(ProviderKind::OpenRouter),
                "anthropic/claude-sonnet-4".to_owned(),
                None,
            )
        );
        assert_eq!(
            parse_model_target_for_provider(
                "openrouter/anthropic/claude-sonnet-4:medium",
                Some(ProviderKind::OpenRouter)
            ),
            (
                Some(ProviderKind::OpenRouter),
                "anthropic/claude-sonnet-4".to_owned(),
                Some("medium".to_owned()),
            )
        );
        assert_eq!(
            parse_model_target_for_provider(
                "anthropic/claude-sonnet-4:high",
                Some(ProviderKind::OpenRouter)
            ),
            (
                Some(ProviderKind::OpenRouter),
                "anthropic/claude-sonnet-4".to_owned(),
                Some("high".to_owned()),
            )
        );
    }

    #[test]
    fn m16_normalize_vertex_base_url_handles_full_and_base_urls_and_preserves_bad_query() {
        assert_eq!(
            normalize_vertex_base_url(
                "https://psc.example.com/v1/projects/p1/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
            ),
            "https://psc.example.com/v1"
        );
        assert_eq!(
            normalize_vertex_base_url("https://psc.example.com/v1/"),
            "https://psc.example.com/v1"
        );
        assert_eq!(
            normalize_vertex_base_url("https://psc.example.com/v1?key=secret"),
            "https://psc.example.com/v1?key=secret"
        );
    }

    /// Runs itself again in a child process, because environment variables are process-wide.
    #[cfg(feature = "provider-xai")]
    #[test]
    fn xai_region_env_only_applies_without_an_explicit_endpoint() {
        use oms_provider_xai::XaiRegion;

        const PROBE_ENV: &str = "OMS_NEXT_TEST_XAI_REGION";

        if std::env::var_os(PROBE_ENV).is_some() {
            assert_eq!(
                xai_region_for_base_url("https://api.x.ai/v1"),
                XaiRegion::Default
            );
            assert_eq!(
                resolve_endpoint_for_spec(
                    ProviderKind::Xai,
                    "grok-4",
                    Some("https://api.x.ai/v1"),
                    None
                ),
                "https://api.x.ai/v1/chat/completions"
            );
            assert_eq!(
                resolve_endpoint_for_spec(ProviderKind::Xai, "grok-4", None, None),
                "https://eu-west-1.api.x.ai/v1/chat/completions"
            );
            assert_eq!(
                xai_region_for_base_url("https://eu-west-1.api.x.ai/v1"),
                XaiRegion::EuWest1
            );
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::tests::xai_region_env_only_applies_without_an_explicit_endpoint",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("XAI_REGION", "eu-west-1")
            .env_remove("XAI_BASE_URL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
