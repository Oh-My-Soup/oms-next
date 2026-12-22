//! Google Gemini provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_google::{
    GoogleAuthMode, GoogleGeminiConfig, GoogleGeminiProvider, GoogleThinkingConfig,
    GoogleThinkingLevel,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::LiveEpochFence;
use oms_storage_sqlite::SqliteSessionStore;

use super::{
    BuiltProvider, ResolvedProviderSpec,
    credentials::{
        build_account_affinity, build_http_broker, build_redactor_for_secrets, require_first_env,
    },
};
use crate::config::OmsResult;

pub(super) fn build_google_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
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
