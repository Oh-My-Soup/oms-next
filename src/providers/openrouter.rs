//! `OpenRouter` provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_openrouter::{OpenRouterConfig, OpenRouterProvider};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::LiveEpochFence;
use oms_storage_sqlite::SqliteSessionStore;

use super::{
    BuiltProvider, ResolvedProviderSpec, ThinkingDeltaHook,
    credentials::{
        build_account_affinity, build_http_broker, build_redactor_for_secrets, require_first_env,
        wrap_redacted_thinking_hook,
    },
};
use crate::config::OmsResult;

pub(super) fn build_openrouter_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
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
