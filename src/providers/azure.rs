//! Azure `OpenAI` provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_azure::{
    AzureAuthKind, AzureOpenAiResponsesConfig, AzureOpenAiResponsesProvider, AzureReasoningEffort,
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
    discovery::non_empty_env,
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
