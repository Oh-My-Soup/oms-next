//! Modular Slot 1 provider discovery, model target parsing, and brokered provider
//! construction for lean-by-default `oms-next`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Every optional provider crate (`oms-provider-*`) is strictly `#[cfg(feature = "...")]`-gated.
//! - All provider credentials flow strictly through `ScopedHttpCredentialBroker` (or
//!   `ScopedAwsCredentialBroker` for AWS Bedrock `SigV4`) with `RedirectPolicy::DenyAll`
//!   and [`StreamingLiteralRedactor`] scrubbing. Raw keys are NEVER echoed in errors or `Debug`.

#![forbid(unsafe_code)]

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
mod credentials;
mod discovery;
mod endpoints;
mod kind;
mod model_target;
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
mod replay;
mod resolution;

#[cfg(feature = "provider-anthropic")]
mod anthropic;
#[cfg(feature = "provider-azure")]
mod azure;
#[cfg(feature = "provider-bedrock")]
mod bedrock;
#[cfg(feature = "provider-google")]
mod google;
#[cfg(feature = "provider-ollama")]
mod ollama;
#[cfg(feature = "provider-openai")]
mod openai;
#[cfg(feature = "provider-openrouter")]
mod openrouter;
#[cfg(feature = "provider-vertex")]
mod vertex;
#[cfg(feature = "provider-xai")]
mod xai;

use std::{fmt, path::Path, sync::Arc};

use oms_contracts::{CapabilitySpec, SessionId};
use oms_sdk::Provider;
use oms_security_runtime::{LiveEpochFence, StreamingLiteralRedactor};
use oms_storage_sqlite::SqliteSessionStore;

pub use self::{
    discovery::{ProviderStatus, discover_provider_statuses},
    kind::{ProviderKind, provider_supports_thinking_effort, spec_supports_thinking_effort},
    model_target::{parse_model_target, parse_model_target_for_provider},
    resolution::{
        ResolvedProviderSpec, resolve_active_provider_spec,
        resolve_active_provider_spec_with_effort,
    },
};
use crate::config::OmsResult;

/// Live callback invoked with redacted thinking/reasoning deltas emitted by providers.
pub type ThinkingDeltaHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Instantiated Slot 1 [`Provider`] paired with its [`ResolvedProviderSpec`] and
/// [`StreamingLiteralRedactor`] bound to any active credentials.
pub struct BuiltProvider {
    pub spec: ResolvedProviderSpec,
    pub provider: Arc<dyn Provider>,
    pub redactor: StreamingLiteralRedactor,
    /// The origin that the provider connects to, and the secret that it uses there.
    pub capabilities: Vec<CapabilitySpec>,
}

impl fmt::Debug for BuiltProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuiltProvider")
            .field("spec", &self.spec)
            .field("provider_id", &self.provider.provider_id())
            .field("redactor", &self.redactor)
            .field("capabilities", &self.capabilities)
            .finish()
    }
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
                openai::build_openai_provider(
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
                Err(crate::modules::format_enable_hint(
                    ProviderKind::OpenAi.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Anthropic => {
            #[cfg(feature = "provider-anthropic")]
            {
                anthropic::build_anthropic_provider(
                    spec,
                    epochs,
                    store,
                    session_id,
                    system_instructions,
                )
            }
            #[cfg(not(feature = "provider-anthropic"))]
            {
                Err(crate::modules::format_enable_hint(
                    ProviderKind::Anthropic.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Google => {
            #[cfg(feature = "provider-google")]
            {
                google::build_google_provider(spec, epochs, store, session_id, system_instructions)
            }
            #[cfg(not(feature = "provider-google"))]
            {
                Err(crate::modules::format_enable_hint(
                    ProviderKind::Google.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Bedrock => {
            #[cfg(feature = "provider-bedrock")]
            {
                bedrock::build_bedrock_provider(
                    spec,
                    epochs,
                    store,
                    session_id,
                    system_instructions,
                )
            }
            #[cfg(not(feature = "provider-bedrock"))]
            {
                Err(crate::modules::format_enable_hint(
                    ProviderKind::Bedrock.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Ollama => {
            #[cfg(feature = "provider-ollama")]
            {
                ollama::build_ollama_provider(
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
                Err(crate::modules::format_enable_hint(
                    ProviderKind::Ollama.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Azure => {
            #[cfg(feature = "provider-azure")]
            {
                azure::build_azure_provider(spec, epochs, store, session_id, system_instructions)
            }
            #[cfg(not(feature = "provider-azure"))]
            {
                Err(crate::modules::format_enable_hint(
                    ProviderKind::Azure.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Vertex => {
            #[cfg(feature = "provider-vertex")]
            {
                vertex::build_vertex_provider(spec, epochs, store, session_id, system_instructions)
            }
            #[cfg(not(feature = "provider-vertex"))]
            {
                Err(crate::modules::format_enable_hint(
                    ProviderKind::Vertex.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::OpenRouter => {
            #[cfg(feature = "provider-openrouter")]
            {
                openrouter::build_openrouter_provider(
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
                Err(crate::modules::format_enable_hint(
                    ProviderKind::OpenRouter.feature_name(),
                    None,
                ))
            }
        }
        ProviderKind::Xai => {
            #[cfg(feature = "provider-xai")]
            {
                xai::build_xai_provider(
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
                Err(crate::modules::format_enable_hint(
                    ProviderKind::Xai.feature_name(),
                    None,
                ))
            }
        }
    }
}
