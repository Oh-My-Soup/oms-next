//! Azure `OpenAI` provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_azure::{
    AzureAuthKind, AzureOpenAiResponsesConfig, AzureOpenAiResponsesProvider, AzureReasoningEffort,
    PROVIDER_MODULE_ID,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::LiveEpochFence;
use oms_storage_sqlite::SqliteSessionStore;

use super::{
    BuiltProvider, ResolvedProviderSpec,
    credentials::{
        HttpSecret, build_account_affinity, build_http_broker, build_key_affinity,
        build_redactor_for_secrets, provider_capabilities, require_first_env,
    },
    discovery::non_empty_env,
    replay::{session_image_resolver, session_replay_store},
};
use crate::config::OmsResult;

pub(super) fn build_azure_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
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
    let affinity = match auth_kind {
        AzureAuthKind::ApiKeyHeader => build_key_affinity("oms-next-azure", &secret_val)?,
        AzureAuthKind::EntraBearer => build_account_affinity("oms-next-azure-entra")?,
    };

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
            affinity.clone(),
            secret_handle.clone(),
        )
    } else if let Some(resource) = non_empty_env("AZURE_OPENAI_RESOURCE_NAME") {
        AzureOpenAiResponsesConfig::from_resource(
            resource,
            spec.model_id.clone(),
            affinity.clone(),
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
    let capabilities = provider_capabilities(resolved_url.as_str(), Some(&secret_handle))?;
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some(HttpSecret {
            handle: secret_handle,
            value: secret_val,
            target_url: resolved_url.as_str(),
            allowed_paths,
            provider: PROVIDER_MODULE_ID,
            account: affinity,
        }),
    )? as _;

    let image_resolver = session_image_resolver(&store, session_id);
    let provider = AzureOpenAiResponsesProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct AzureOpenAiResponsesProvider: {error}"))?
        .with_epoch_provider(Arc::new(epochs))
        .with_replay_store(session_replay_store(&store, session_id, &redactor))
        .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
            store,
            session_id,
            Some(redactor.clone()),
        )))
        .with_image_resolver(image_resolver);

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: Arc::new(provider),
        redactor,
        capabilities,
    })
}
