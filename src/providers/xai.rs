//! xAI provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_xai::{
    PROVIDER_MODULE_ID, XAI_DEFAULT_BASE_URL, XAI_EU_WEST_1_BASE_URL, XAI_US_EAST_1_BASE_URL,
    XaiApiDialect, XaiConfig, XaiProvider, XaiReasoningEffort, XaiRegion,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::LiveEpochFence;
use oms_storage_sqlite::SqliteSessionStore;
use url::Url;

use super::{
    BuiltProvider, ResolvedProviderSpec, ThinkingDeltaHook,
    credentials::{
        HttpSecret, build_http_broker, build_key_affinity, build_redactor_for_secrets,
        provider_capabilities, require_first_env, wrap_redacted_thinking_hook,
    },
    endpoints::hide_url_secrets,
    replay::session_replay_store,
};
use crate::config::OmsResult;

/// Map a resolved xAI base URL to its region. `XAI_REGION` is not read here: it only picks the
/// default endpoint in `endpoints`, so an explicit endpoint always wins.
fn xai_region_for_base_url(base_url: &str) -> XaiRegion {
    match base_url {
        "" | XAI_DEFAULT_BASE_URL => XaiRegion::Default,
        XAI_US_EAST_1_BASE_URL => XaiRegion::UsEast1,
        XAI_EU_WEST_1_BASE_URL => XaiRegion::EuWest1,
        custom => XaiRegion::Custom {
            base_url: custom.to_owned(),
        },
    }
}

pub(super) fn build_xai_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
    let (_, api_key) = require_first_env(&["XAI_API_KEY"], "xai")?;
    let redactor = build_redactor_for_secrets(&[("xai_api_key", &api_key)])?;
    let secret_handle = SecretHandleId::new("xai-api-key")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let affinity = build_key_affinity("oms-next-xai", &api_key)?;

    let trimmed_ep = spec.endpoint_url.trim().trim_end_matches('/');
    let dialect = if trimmed_ep.ends_with("/responses") {
        XaiApiDialect::Responses
    } else {
        XaiApiDialect::ChatCompletions
    };
    let base_candidate = trimmed_ep
        .strip_suffix("/chat/completions")
        .or_else(|| trimmed_ep.strip_suffix("/responses"))
        .unwrap_or(trimmed_ep);

    let mut cfg = XaiConfig::new(
        xai_region_for_base_url(base_candidate),
        spec.model_id.clone(),
        affinity.clone(),
        secret_handle.clone(),
    )
    .with_dialect(dialect)
    .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(sys) = system_instructions {
        cfg = cfg.with_instructions_override(sys);
    }
    let effort = match spec.thinking_effort.trim().to_ascii_lowercase().as_str() {
        "minimal" | "low" => Some(XaiReasoningEffort::Low),
        "medium" | "high" | "xhigh" | "max" => Some(XaiReasoningEffort::High),
        _ => None,
    };
    if let Some(chosen) = effort {
        cfg = cfg.with_reasoning_effort(chosen);
    }

    let resolved_url = cfg
        .resolved_endpoint_url()
        .map_err(|error| format!("invalid xAI endpoint configuration: {error}"))?;
    let parsed = Url::parse(&resolved_url).map_err(|error| {
        format!(
            "invalid xAI endpoint URL `{}`: {error}",
            hide_url_secrets(&resolved_url)
        )
    })?;
    let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
        vec![parsed.path().to_owned()]
    } else {
        Vec::new()
    };
    let capabilities = provider_capabilities(&resolved_url, Some(&secret_handle))?;
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs.clone(),
        &redactor,
        Some(HttpSecret {
            handle: secret_handle,
            value: api_key,
            target_url: &resolved_url,
            allowed_paths,
            provider: PROVIDER_MODULE_ID,
            account: affinity,
        }),
    )? as _;

    let mut provider = XaiProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct XaiProvider: {error}"))?
        .with_epoch_provider(Arc::new(epochs))
        .with_replay_store(session_replay_store(&store, session_id, &redactor))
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
        capabilities,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        super::{ProviderKind, endpoints::resolve_endpoint_for_spec},
        *,
    };

    /// Runs itself again in a child process, because environment variables are process-wide.
    #[test]
    fn xai_region_env_only_applies_without_an_explicit_endpoint() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_XAI_REGION";

        if std::env::var_os(PROBE_ENV).is_some() {
            assert_eq!(
                xai_region_for_base_url("https://api.x.ai/v1"),
                XaiRegion::Default
            );
            assert_eq!(
                resolve_endpoint_for_spec(
                    ProviderKind::Xai,
                    "grok-4",
                    Some("https://api.x.ai/v1"),
                    None
                ),
                "https://api.x.ai/v1/chat/completions"
            );
            assert_eq!(
                resolve_endpoint_for_spec(ProviderKind::Xai, "grok-4", None, None),
                "https://eu-west-1.api.x.ai/v1/chat/completions"
            );
            assert_eq!(
                xai_region_for_base_url("https://eu-west-1.api.x.ai/v1"),
                XaiRegion::EuWest1
            );
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::xai::tests::xai_region_env_only_applies_without_an_explicit_endpoint",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("XAI_REGION", "eu-west-1")
            .env_remove("XAI_BASE_URL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
