//! Google Gemini provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_google::{
    GoogleAuthMode, GoogleGeminiConfig, GoogleGeminiProvider, GoogleThinkingConfig,
    GoogleThinkingLevel, PROVIDER_MODULE_ID,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::LiveEpochFence;
use oms_storage_sqlite::SqliteSessionStore;
use url::Url;

use super::{
    BuiltProvider, ResolvedProviderSpec,
    credentials::{
        HttpSecret, build_account_affinity, build_http_broker, build_key_affinity,
        build_redactor_for_secrets, provider_capabilities, require_first_env,
    },
    endpoints::hide_url_secrets,
    replay::session_replay_store,
};
use crate::config::OmsResult;

/// Path prefix that the key may be sent to: the models below the base URL, or the one method that
/// a complete endpoint URL names.
fn key_path(base_url: &str) -> OmsResult<String> {
    let parsed = Url::parse(base_url).map_err(|error| {
        format!(
            "invalid Gemini endpoint URL `{}`: {error}",
            hide_url_secrets(base_url)
        )
    })?;
    let path = parsed.path().trim_end_matches('/');
    Ok(
        if path.contains(":streamGenerateContent") || path.contains(":generateContent") {
            path.to_owned()
        } else {
            format!("{path}/models")
        },
    )
}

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
    let affinity = match auth_mode {
        GoogleAuthMode::ApiKeyHeader => build_key_affinity("oms-next-google", &secret_val)?,
        GoogleAuthMode::OAuthBearer => build_account_affinity("oms-next-google-oauth")?,
    };
    let capabilities = provider_capabilities(&base_url, Some(&secret_handle))?;
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some(HttpSecret {
            handle: secret_handle.clone(),
            value: secret_val,
            target_url: &base_url,
            allowed_paths: vec![key_path(&base_url)?],
            provider: PROVIDER_MODULE_ID,
            account: affinity.clone(),
        }),
    )? as _;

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
        .with_replay_store(session_replay_store(&store, session_id, &redactor))
        .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
            store,
            session_id,
            Some(redactor.clone()),
        )));

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
        capabilities,
    })
}

#[cfg(test)]
mod tests {
    use oms_security_runtime::path_matches_prefixes;

    use super::*;

    #[test]
    fn the_key_is_limited_to_the_models_below_the_base_url() {
        for (base_url, expected) in [
            (
                "https://generativelanguage.googleapis.com/v1beta",
                "/v1beta/models",
            ),
            (
                "https://gateway.example/gemini/v1beta/",
                "/gemini/v1beta/models",
            ),
            ("https://gateway.example", "/models"),
            (
                "https://gateway.example/v1/models/gemini-3-pro:streamGenerateContent?alt=sse",
                "/v1/models/gemini-3-pro:streamGenerateContent",
            ),
        ] {
            assert_eq!(key_path(base_url).unwrap(), expected);
            let config = GoogleGeminiConfig::new(
                base_url,
                "gemini-3-pro",
                build_account_affinity("account").unwrap(),
                SecretHandleId::new("google-api-key").unwrap(),
            );
            let request = Url::parse(&config.endpoint_url_for_model("gemini-3-pro")).unwrap();
            assert!(path_matches_prefixes(
                request.path(),
                &[expected.to_owned()]
            ));
        }
    }
}
