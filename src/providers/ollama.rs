//! Ollama provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_ollama::{OllamaChatConfig, OllamaChatProvider, OllamaReasoningEffort};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::{LiveEpochFence, StreamingLiteralRedactor};
use oms_storage_sqlite::SqliteSessionStore;
use url::Url;

use super::{
    BuiltProvider, ResolvedProviderSpec, ThinkingDeltaHook,
    credentials::{
        build_account_affinity, build_http_broker, build_redactor_for_secrets,
        wrap_redacted_thinking_hook,
    },
    discovery::non_empty_env,
};
use crate::config::OmsResult;

pub(super) fn build_ollama_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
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
        .with_epoch_provider(Arc::new(epochs))
        .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
            store,
            session_id,
            Some(redactor.clone()),
        )));

    if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
        provider = provider.with_thinking_callback(cb);
    }

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}
