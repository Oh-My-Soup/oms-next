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

mod catalog;
mod choice;
#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-copilot",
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
    feature = "provider-copilot",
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
#[cfg(any(
    feature = "frontend-tui",
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "mesh"
))]
mod switch;
mod target;

#[cfg(feature = "provider-anthropic")]
mod anthropic;
#[cfg(feature = "provider-azure")]
mod azure;
#[cfg(feature = "provider-bedrock")]
mod bedrock;
#[cfg(feature = "provider-copilot")]
mod copilot;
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

#[cfg(feature = "provider-bedrock")]
pub(crate) use self::discovery::{aws_credential_process_allowed, non_empty_env};
#[cfg(feature = "observer-observational")]
pub(crate) use self::endpoints::hide_url_secrets;
#[cfg(any(feature = "frontend-tui", feature = "frontend-rpc"))]
pub(crate) use self::model_target::parse_model_target_for_provider;
#[cfg(all(test, feature = "tool-files", feature = "provider-openai"))]
pub(crate) use self::replay::session_image_resolver;
pub(crate) use self::resolution::{ResolvedProviderSpec, ResolvedTarget, resolve_target};
#[cfg(any(feature = "frontend-tui", feature = "frontend-acp", feature = "mesh"))]
pub(crate) use self::switch::choose_model;
pub use self::{
    discovery::{ProviderStatus, discover_provider_statuses, discover_provider_statuses_in},
    kind::ProviderKind,
    model_target::parse_model_target,
    target::Routing,
};
#[cfg(feature = "frontend-tui")]
pub(crate) use self::{kind::spec_supports_thinking_effort, switch::choose_provider};
#[cfg(feature = "frontend-rpc")]
pub(crate) use self::{resolution::context_window, switch::choose_model_of};
use crate::config::OmsResult;
#[cfg(not(all(
    feature = "provider-anthropic",
    feature = "provider-azure",
    feature = "provider-bedrock",
    feature = "provider-copilot",
    feature = "provider-google",
    feature = "provider-ollama",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-vertex",
    feature = "provider-xai"
)))]
use crate::modules::format_enable_hint;

/// Live callback invoked with redacted thinking/reasoning deltas emitted by providers.
pub(crate) type ThinkingDeltaHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Instantiated Slot 1 [`Provider`] paired with its [`ResolvedProviderSpec`] and
/// [`StreamingLiteralRedactor`] bound to any active credentials.
pub(crate) struct BuiltProvider {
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
#[cfg_attr(
    not(any(
        feature = "provider-copilot",
        feature = "provider-ollama",
        feature = "provider-openai",
        feature = "provider-openrouter",
        feature = "provider-xai"
    )),
    expect(
        unused_variables,
        reason = "only these providers keep the thinking hook or use data_dir/workspace"
    )
)]
#[cfg_attr(
    not(any(
        feature = "provider-anthropic",
        feature = "provider-google",
        feature = "provider-openai",
        feature = "provider-openrouter",
        feature = "provider-xai"
    )),
    expect(
        clippy::unused_async,
        reason = "only awaits brokered credential lookup when an auth-capable provider is compiled in"
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "provider assembly binds resolved target, fencing, stores, paths, and hooks once"
)]
pub(crate) async fn build_provider(
    resolved: ResolvedTarget,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    exposed_workspace: Option<&Path>,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
    let ResolvedTarget {
        target,
        #[cfg(feature = "provider-openai")]
        catalog_model,
    } = resolved;
    let spec = &target.spec;
    let _ = (data_dir, exposed_workspace);
    match spec.kind {
        #[cfg(feature = "provider-openai")]
        ProviderKind::OpenAi => {
            openai::build_openai_provider(
                spec,
                epochs,
                store,
                session_id,
                data_dir,
                exposed_workspace,
                system_instructions,
                thinking_hook,
                catalog_model.map(|model| *model),
            )
            .await
        }
        #[cfg(feature = "provider-anthropic")]
        ProviderKind::Anthropic => {
            anthropic::build_anthropic_provider(
                spec,
                epochs,
                store,
                session_id,
                data_dir,
                exposed_workspace,
                system_instructions,
            )
            .await
        }
        #[cfg(feature = "provider-google")]
        ProviderKind::Google => {
            google::build_google_provider(
                spec,
                epochs,
                store,
                session_id,
                data_dir,
                exposed_workspace,
                system_instructions,
            )
            .await
        }
        #[cfg(feature = "provider-bedrock")]
        ProviderKind::Bedrock => {
            bedrock::build_bedrock_provider(spec, epochs, store, session_id, system_instructions)
        }
        #[cfg(feature = "provider-ollama")]
        ProviderKind::Ollama => ollama::build_ollama_provider(
            spec,
            epochs,
            store,
            session_id,
            system_instructions,
            thinking_hook,
        ),
        #[cfg(feature = "provider-azure")]
        ProviderKind::Azure => {
            azure::build_azure_provider(spec, epochs, store, session_id, system_instructions)
        }
        #[cfg(feature = "provider-vertex")]
        ProviderKind::Vertex => {
            vertex::build_vertex_provider(spec, epochs, store, session_id, system_instructions)
        }
        #[cfg(feature = "provider-openrouter")]
        ProviderKind::OpenRouter => {
            openrouter::build_openrouter_provider(
                spec,
                epochs,
                store,
                session_id,
                data_dir,
                exposed_workspace,
                system_instructions,
                thinking_hook,
            )
            .await
        }
        #[cfg(feature = "provider-xai")]
        ProviderKind::Xai => {
            xai::build_xai_provider(
                spec,
                epochs,
                store,
                session_id,
                data_dir,
                exposed_workspace,
                system_instructions,
                thinking_hook,
            )
            .await
        }
        #[cfg(feature = "provider-copilot")]
        ProviderKind::Copilot => copilot::build_copilot_provider(
            spec,
            epochs,
            store,
            session_id,
            data_dir,
            exposed_workspace,
            system_instructions,
            thinking_hook,
        ),
        #[cfg(not(all(
            feature = "provider-anthropic",
            feature = "provider-azure",
            feature = "provider-bedrock",
            feature = "provider-copilot",
            feature = "provider-google",
            feature = "provider-ollama",
            feature = "provider-openai",
            feature = "provider-openrouter",
            feature = "provider-vertex",
            feature = "provider-xai"
        )))]
        missing => Err(format_enable_hint(missing.feature_name(), None)),
    }
}
