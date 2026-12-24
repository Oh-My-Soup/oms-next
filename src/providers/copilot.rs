//! GitHub Copilot provider behind a scoped HTTP credential broker (`oms-provider-copilot`).
//!
//! Supports two brokered authentication paths (`R19`, `B5`, zero raw tokens in provider structs):
//! 1. Static environment token (`GITHUB_COPILOT_TOKEN` or `GITHUB_TOKEN`) registered inside
//!    [`oms_security_runtime::ScopedHttpCredentialBroker`] under an opaque [`SecretHandleId`].
//! 2. Encrypted `oms-auth` (`agent.db`) `github-copilot` OAuth credential driving an expiry-aware
//!    [`CopilotSessionManager`] (`copilot_internal/v2/token` exchange).

use std::{path::Path, sync::Arc};

use oms_auth::{AccountPoolManager, ProviderId, SelectionOptions};
use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_copilot::{
    CopilotApiDialect, CopilotConfig, CopilotEndpoints, CopilotHost, CopilotProvider,
    CopilotReasoningEffort, CopilotSessionManager, PROVIDER_MODULE_ID,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::{EpochProvider, HttpCredentialBroker};
use oms_security_runtime::{LiveEpochFence, ScopedHttpCredentialBroker};
use oms_storage_sqlite::SqliteSessionStore;
use url::Url;

use super::{
    BuiltProvider, ResolvedProviderSpec, ThinkingDeltaHook,
    credentials::{
        HttpSecret, build_http_broker, build_key_affinity, build_redactor_for_secrets,
        provider_capabilities, wrap_redacted_thinking_hook,
    },
    discovery::non_empty_env,
    endpoints::{hide_url_secrets, normalize_copilot_endpoint},
    replay::session_replay_store,
};
use crate::{auth::open_existing_credential_store, config::OmsResult};

/// Derive the Copilot API dialect and validated base URL override from `endpoint_url`.
fn split_copilot_endpoint(endpoint_url: &str) -> (CopilotApiDialect, String) {
    let normalized = normalize_copilot_endpoint(endpoint_url);
    if let Some(base) = normalized.strip_suffix("/responses") {
        (
            CopilotApiDialect::Responses,
            base.trim_end_matches('/').to_owned(),
        )
    } else if let Some(base) = normalized.strip_suffix("/chat/completions") {
        (
            CopilotApiDialect::ChatCompletions,
            base.trim_end_matches('/').to_owned(),
        )
    } else {
        (
            CopilotApiDialect::ChatCompletions,
            normalized.trim_end_matches('/').to_owned(),
        )
    }
}

fn map_copilot_reasoning_effort(raw: &str) -> Option<CopilotReasoningEffort> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" | "minimal" => Some(CopilotReasoningEffort::Low),
        "medium" => Some(CopilotReasoningEffort::Medium),
        "high" | "xhigh" | "max" => Some(CopilotReasoningEffort::High),
        _ => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "provider constructor binds spec, epochs, store, session, paths, instructions, and hook once"
)]
pub(super) fn build_copilot_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    workspace: &Path,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
    let enterprise_host = non_empty_env("COPILOT_ENTERPRISE_HOST");
    let host = CopilotHost::from_optional_enterprise(enterprise_host.as_deref())
        .map_err(|error| format!("invalid COPILOT_ENTERPRISE_HOST: {error}"))?;
    let (dialect, base_url) = split_copilot_endpoint(&spec.endpoint_url);
    let resolved_endpoint = normalize_copilot_endpoint(&spec.endpoint_url);
    let epoch_provider: Arc<dyn EpochProvider> = Arc::new(epochs.clone());

    if let Some(token) =
        non_empty_env("GITHUB_COPILOT_TOKEN").or_else(|| non_empty_env("GITHUB_TOKEN"))
    {
        let redactor = build_redactor_for_secrets(&[("github_copilot_token", &token)])?;
        let replay_store = session_replay_store(&store, session_id, &redactor);
        let contributions = Arc::new(SqliteContributionResolver::new(
            store,
            session_id,
            Some(redactor.clone()),
        ));
        let secret_handle = SecretHandleId::new("github-copilot-token")
            .map_err(|error| format!("invalid secret handle: {error}"))?;
        let parsed = Url::parse(&resolved_endpoint).map_err(|error| {
            format!(
                "invalid GitHub Copilot endpoint URL `{}`: {error}",
                hide_url_secrets(&resolved_endpoint)
            )
        })?;
        let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
            vec![parsed.path().to_owned()]
        } else {
            Vec::new()
        };
        let affinity = build_key_affinity("oms-next-copilot", &token)?;
        let capabilities = provider_capabilities(&resolved_endpoint, Some(&secret_handle))?;
        let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
            epochs,
            &redactor,
            Some(HttpSecret {
                handle: secret_handle.clone(),
                value: token,
                target_url: &resolved_endpoint,
                allowed_paths,
                provider: PROVIDER_MODULE_ID,
                account: affinity.clone(),
            }),
        )? as _;

        let mut cfg = CopilotConfig::new(host, spec.model_id.clone(), affinity, secret_handle)
            .with_dialect(dialect);
        cfg.redirect_policy = RedirectPolicy::DenyAll;
        if !base_url.is_empty() && base_url != cfg.host.default_copilot_api_base_url() {
            cfg = cfg.with_api_base_url_override(base_url);
        }
        if let Some(sys) = system_instructions {
            cfg.instructions_override = Some(sys);
        }
        if let Some(effort) = map_copilot_reasoning_effort(&spec.thinking_effort) {
            cfg = cfg.with_reasoning_effort(effort);
        }

        let mut provider = CopilotProvider::new(cfg, broker)
            .map_err(|error| format!("failed to construct CopilotProvider: {error}"))?
            .with_epoch_provider(epoch_provider)
            .with_replay_store(replay_store)
            .with_contribution_resolver(contributions);
        if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
            provider = provider.with_thinking_callback(cb);
        }

        return Ok(BuiltProvider {
            spec: spec.clone(),
            provider: Arc::new(provider),
            redactor,
            capabilities,
        });
    }

    // Encrypted `oms-auth` (`agent.db`) fallback driving expiry-aware `CopilotSessionManager`.
    let auth_store = open_existing_credential_store(data_dir, Some(workspace))?
        .ok_or_else(|| {
            "missing credentials for `copilot` provider: set GITHUB_COPILOT_TOKEN / GITHUB_TOKEN or authenticate with `oms-auth` (`agent.db`)".to_owned()
        })?;
    let auth_store = Arc::new(auth_store);
    let pool = AccountPoolManager::new(Arc::clone(&auth_store));
    let selected = pool
        .select_account(
            &ProviderId::github_copilot(),
            &SelectionOptions::for_session(session_id).with_model_id(&spec.model_id),
        )
        .map_err(|error| {
            format!("no active `github-copilot` credential in encrypted agent.db: {error}")
        })?;

    let redactor = build_redactor_for_secrets(&[])?;
    let scoped_broker = Arc::new(
        ScopedHttpCredentialBroker::new(epochs)
            .map_err(|error| format!("failed to construct HTTP credential broker: {error}"))?
            .with_redactor(redactor.clone()),
    );
    let endpoints = CopilotEndpoints::for_host(host.clone());
    let session_manager = Arc::new(
        CopilotSessionManager::new(auth_store, selected.meta.id, scoped_broker, endpoints)
            .map_err(|error| format!("failed constructing CopilotSessionManager: {error}"))?,
    );

    let mut cfg = CopilotConfig::for_session_manager(
        host,
        spec.model_id.clone(),
        selected.meta.account_affinity,
    )
    .with_dialect(dialect);
    cfg.redirect_policy = RedirectPolicy::DenyAll;
    if !base_url.is_empty() && base_url != cfg.host.default_copilot_api_base_url() {
        cfg = cfg.with_api_base_url_override(base_url);
    }
    if let Some(sys) = system_instructions {
        cfg.instructions_override = Some(sys);
    }
    if let Some(effort) = map_copilot_reasoning_effort(&spec.thinking_effort) {
        cfg = cfg.with_reasoning_effort(effort);
    }

    let capabilities = provider_capabilities(&resolved_endpoint, None)?;
    let replay_store = session_replay_store(&store, session_id, &redactor);
    let contributions = Arc::new(SqliteContributionResolver::new(
        store,
        session_id,
        Some(redactor.clone()),
    ));

    let mut provider = CopilotProvider::with_session_manager(cfg, session_manager)
        .map_err(|error| format!("failed to construct CopilotProvider: {error}"))?
        .with_replay_store(replay_store)
        .with_contribution_resolver(contributions);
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
