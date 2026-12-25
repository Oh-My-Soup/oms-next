//! Vertex AI provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_vertex::{
    PROVIDER_MODULE_ID, VertexGeminiConfig, VertexGeminiProvider, VertexLocation,
    VertexThinkingConfig, VertexThinkingLevel,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::LiveEpochFence;
use oms_storage_sqlite::SqliteSessionStore;
use url::Url;

use super::{
    BuiltProvider, ResolvedProviderSpec,
    credentials::{
        HttpSecret, build_account_affinity, build_http_broker, build_redactor_for_secrets,
        provider_capabilities, require_first_env,
    },
    discovery::non_empty_env,
    endpoints::normalize_vertex_base_url,
    replay::{session_image_resolver, session_replay_store},
};
use crate::config::OmsResult;

/// Path prefix that the token may be sent to: the publisher models of the project and location.
fn token_path(endpoint: &Url) -> String {
    let path = endpoint.path();
    path.rsplit_once("/models/")
        .map_or_else(|| path.to_owned(), |(parent, _)| format!("{parent}/models"))
}

pub(super) fn build_vertex_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    let (_, project_id) = require_first_env(&["GOOGLE_CLOUD_PROJECT"], "vertex")?;
    let (_, access_token) = require_first_env(
        &["VERTEX_ACCESS_TOKEN", "GOOGLE_OAUTH_ACCESS_TOKEN"],
        "vertex",
    )?;
    let location_raw =
        non_empty_env("GOOGLE_CLOUD_LOCATION").unwrap_or_else(|| "global".to_owned());
    let location = VertexLocation::parse(&location_raw)
        .map_err(|error| format!("invalid GOOGLE_CLOUD_LOCATION `{location_raw}`: {error}"))?;

    let redactor = build_redactor_for_secrets(&[("vertex_access_token", &access_token)])?;
    let secret_handle = SecretHandleId::new("vertex-oauth-token")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let affinity = build_account_affinity(&format!("oms-next-vertex-{project_id}"))?;

    let mut cfg = VertexGeminiConfig::new(
        project_id,
        location.clone(),
        spec.model_id.clone(),
        affinity.clone(),
        secret_handle.clone(),
    )
    .with_redirect_policy(RedirectPolicy::DenyAll);

    // Use the single endpoint already resolved with strict
    // `cli_endpoint -> cfg.endpoint_override -> env VERTEX_ENDPOINT -> default` precedence
    // (never re-reading env first and cleanly handling both base URLs and full `:streamGenerateContent` URLs).
    let normalized_spec_base = normalize_vertex_base_url(&spec.endpoint_url);
    let default_vertex_base = location
        .endpoint_host()
        .map_or_default(|host| format!("https://{host}/v1"));
    if !normalized_spec_base.is_empty()
        && !normalized_spec_base.contains("<project>")
        && normalized_spec_base != default_vertex_base
    {
        cfg = cfg.with_endpoint_override(normalized_spec_base);
    }
    if let Some(quota_proj) = non_empty_env("GOOGLE_CLOUD_QUOTA_PROJECT") {
        cfg = cfg.with_quota_project_id(quota_proj);
    }
    if let Some(sys) = system_instructions {
        cfg = cfg.with_system_instruction_override(sys);
    }

    let level = match spec.thinking_effort.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some(VertexThinkingLevel::Minimal),
        "low" => Some(VertexThinkingLevel::Low),
        "medium" => Some(VertexThinkingLevel::Medium),
        "high" | "xhigh" | "max" => Some(VertexThinkingLevel::High),
        _ => None,
    };
    if let Some(lvl) = level {
        cfg = cfg.with_thinking(VertexThinkingConfig::with_level(lvl));
    }

    let resolved_url = cfg
        .endpoint_url_for_model(&spec.model_id)
        .map_err(|error| format!("invalid Vertex AI endpoint configuration: {error}"))?;
    let capabilities = provider_capabilities(resolved_url.as_str(), Some(&secret_handle))?;
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some(HttpSecret {
            handle: secret_handle,
            value: access_token,
            target_url: resolved_url.as_str(),
            allowed_paths: vec![token_path(&resolved_url)],
            provider: PROVIDER_MODULE_ID,
            account: affinity,
        }),
    )? as _;

    let image_resolver = session_image_resolver(&store, session_id);
    let provider = VertexGeminiProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct VertexGeminiProvider: {error}"))?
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_limited_to_the_models_of_the_project() {
        let config = VertexGeminiConfig::new(
            "my-project",
            VertexLocation::Global,
            "gemini-3-pro",
            build_account_affinity("account").unwrap(),
            SecretHandleId::new("vertex-oauth-token").unwrap(),
        )
        .with_endpoint_override("https://gateway.example/vertex/v1");
        assert_eq!(
            token_path(&config.endpoint_url_for_model("gemini-3-pro").unwrap()),
            "/vertex/v1/projects/my-project/locations/global/publishers/google/models"
        );
    }
}
