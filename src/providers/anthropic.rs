//! Anthropic provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_anthropic::{
    AnthropicAuthMode, AnthropicMessagesConfig, AnthropicMessagesProvider, AnthropicThinkingConfig,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::LiveEpochFence;
use oms_storage_sqlite::SqliteSessionStore;
use url::Url;

use super::{
    BuiltProvider, ResolvedProviderSpec,
    credentials::{
        build_account_affinity, build_http_broker, build_redactor_for_secrets, require_first_env,
    },
    endpoints::normalize_anthropic_endpoint,
};
use crate::config::OmsResult;

pub(super) fn build_anthropic_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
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
        .with_epoch_provider(Arc::new(epochs))
        .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
            store,
            session_id,
            Some(redactor.clone()),
        )));

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
    })
}
