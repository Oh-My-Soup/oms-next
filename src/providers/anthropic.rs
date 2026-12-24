//! Anthropic provider behind a scoped credential broker.

use std::{path::Path, sync::Arc};

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_anthropic::{
    AnthropicAuthMode, AnthropicMessagesConfig, AnthropicMessagesProvider, PROVIDER_MODULE_ID,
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
    endpoints::{hide_url_secrets, normalize_anthropic_endpoint},
    replay::session_replay_store,
};
use crate::config::OmsResult;

pub(super) fn build_anthropic_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    workspace: &Path,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    let endpoint = normalize_anthropic_endpoint(&spec.endpoint_url);
    let parsed = Url::parse(&endpoint).map_err(|error| {
        format!(
            "invalid Anthropic endpoint URL `{}`: {error}",
            hide_url_secrets(&endpoint)
        )
    })?;
    let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
        vec![parsed.path().to_owned()]
    } else {
        Vec::new()
    };

    let (auth_mode, redactor, secret_handle, affinity, broker): (
        AnthropicAuthMode,
        _,
        SecretHandleId,
        _,
        Arc<dyn HttpCredentialBroker>,
    ) = if let Ok((env_name, secret_val)) =
        require_first_env(&["ANTHROPIC_API_KEY", "ANTHROPIC_OAUTH_TOKEN"], "anthropic")
    {
        let auth_mode = if env_name == "ANTHROPIC_OAUTH_TOKEN" {
            AnthropicAuthMode::OAuthBearer
        } else {
            AnthropicAuthMode::ApiKey
        };
        let redactor = build_redactor_for_secrets(&[("anthropic_secret", &secret_val)])?;
        let secret_handle = SecretHandleId::new("anthropic-api-key")
            .map_err(|error| format!("invalid secret handle: {error}"))?;
        let affinity = match auth_mode {
            AnthropicAuthMode::ApiKey => build_key_affinity("oms-next-anthropic", &secret_val)?,
            AnthropicAuthMode::OAuthBearer => build_account_affinity("oms-next-anthropic-oauth")?,
        };
        let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
            epochs.clone(),
            &redactor,
            Some(HttpSecret {
                handle: secret_handle.clone(),
                value: secret_val,
                target_url: &endpoint,
                allowed_paths,
                provider: PROVIDER_MODULE_ID,
                account: affinity.clone(),
            }),
        )? as _;
        (auth_mode, redactor, secret_handle, affinity, broker)
    } else {
        #[cfg(feature = "auth")]
        {
            let redactor = build_redactor_for_secrets(&[])?;
            let scoped = build_http_broker(epochs.clone(), &redactor, None)?;
            let Some(handle) = crate::auth::select_and_register_provider_credential(
                crate::auth::BrokeredAuthRequest {
                    data_dir,
                    workspace: Some(workspace),
                    kind: super::ProviderKind::Anthropic,
                    session_id,
                    model_id: &spec.model_id,
                    endpoint_url: &endpoint,
                    allowed_paths,
                    provider_module_id: PROVIDER_MODULE_ID,
                    credential_header: "x-api-key",
                    credential_prefix: None,
                },
                &scoped,
            )?
            else {
                return Err(
                    "missing credentials for `anthropic` provider: set ANTHROPIC_API_KEY or ANTHROPIC_OAUTH_TOKEN (or store a credential in `oms-auth`)"
                        .to_owned(),
                );
            };
            let auth_mode = if handle
                .credential_header
                .eq_ignore_ascii_case("authorization")
            {
                AnthropicAuthMode::OAuthBearer
            } else {
                AnthropicAuthMode::ApiKey
            };
            let broker: Arc<dyn HttpCredentialBroker> = scoped as _;
            (
                auth_mode,
                redactor,
                handle.secret_handle,
                handle.account_affinity,
                broker,
            )
        }
        #[cfg(not(feature = "auth"))]
        {
            let _ = (data_dir, workspace, allowed_paths);
            return Err(
                "missing credentials for `anthropic` provider: set ANTHROPIC_API_KEY or ANTHROPIC_OAUTH_TOKEN"
                    .to_owned(),
            );
        }
    };
    let capabilities = provider_capabilities(&endpoint, Some(&secret_handle))?;

    let mut cfg =
        AnthropicMessagesConfig::new(endpoint, spec.model_id.clone(), affinity, secret_handle)
            .with_auth_mode(auth_mode)
            .with_prompt_caching(true)
            .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(sys) = system_instructions {
        cfg = cfg.with_system_override(sys);
    }

    cfg = cfg.with_thinking_effort(&spec.thinking_effort);

    let provider = AnthropicMessagesProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct AnthropicMessagesProvider: {error}"))?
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
