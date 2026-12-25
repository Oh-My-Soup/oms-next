//! GitHub Copilot provider behind a scoped HTTP credential broker (`oms-provider-copilot`).
//!
//! Supports two brokered authentication paths (`R19`, zero raw tokens in provider structs):
//! 1. Static environment token (`GITHUB_COPILOT_TOKEN`) registered inside
//!    [`oms_security_runtime::ScopedHttpCredentialBroker`] under an opaque [`SecretHandleId`].
//! 2. Encrypted `oms-auth` (`agent.db`) `github-copilot` OAuth credential driving an expiry-aware
//!    [`CopilotSessionManager`] (`copilot_internal/v2/token` exchange) with proactive OAuth token
//!    refresh.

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
    replay::{session_image_resolver, session_replay_store},
};
use crate::{
    auth::{build_oauth_refresh_coordinator, open_existing_credential_store},
    config::OmsResult,
};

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
    exposed_workspace: Option<&Path>,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
    let enterprise_host = non_empty_env("COPILOT_ENTERPRISE_HOST");
    let host = CopilotHost::from_optional_enterprise(enterprise_host.as_deref())
        .map_err(|error| format!("invalid COPILOT_ENTERPRISE_HOST: {error}"))?;
    let (dialect, base_url) = split_copilot_endpoint(&spec.endpoint_url);
    let resolved_endpoint = normalize_copilot_endpoint(&spec.endpoint_url);
    let epoch_provider: Arc<dyn EpochProvider> = Arc::new(epochs.clone());

    if let Some(token) = non_empty_env("GITHUB_COPILOT_TOKEN") {
        let redactor = build_redactor_for_secrets(&[("github_copilot_token", &token)])?;
        let replay_store = session_replay_store(&store, session_id, &redactor);
        let image_resolver = session_image_resolver(&store, session_id);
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
            .with_contribution_resolver(contributions)
            .with_image_resolver(image_resolver);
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
    let auth_store = open_existing_credential_store(data_dir, exposed_workspace)?
        .ok_or_else(|| {
            "missing credentials for `copilot` provider: set GITHUB_COPILOT_TOKEN or authenticate with `oms-next auth login github-copilot`".to_owned()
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
            .with_redactor(redactor.clone())
            .map_err(|error| {
                format!("failed attaching redactor to HTTP credential broker: {error}")
            })?,
    );
    let endpoints = CopilotEndpoints::for_host(host.clone());
    let oauth_refresher = build_oauth_refresh_coordinator(Arc::clone(&auth_store))?;
    let session_manager = Arc::new(
        CopilotSessionManager::new(auth_store, selected.meta.id, scoped_broker, endpoints)
            .map_err(|error| format!("failed constructing CopilotSessionManager: {error}"))?
            .with_oauth_refresher(oauth_refresher),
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
    let image_resolver = session_image_resolver(&store, session_id);
    let contributions = Arc::new(SqliteContributionResolver::new(
        store,
        session_id,
        Some(redactor.clone()),
    ));

    let mut provider = CopilotProvider::with_session_manager(cfg, session_manager)
        .map_err(|error| format!("failed to construct CopilotProvider: {error}"))?
        .with_replay_store(replay_store)
        .with_contribution_resolver(contributions)
        .with_image_resolver(image_resolver);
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
    use oms_contracts::CapabilitySpec;

    use super::{
        super::{ProviderKind, endpoints::resolve_endpoint_for_spec},
        *,
    };

    #[test]
    fn copilot_enterprise_host_preserves_enterprise_origin_without_public_override() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_COPILOT_ENTERPRISE_BUILD";

        if std::env::var_os(PROBE_ENV).is_some() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "oms-next-copilot-ghe-{}-{nanos}",
                std::process::id()
            ));
            let ws = dir.join("workspace");
            let data = dir.join("data");
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::create_dir_all(&data).unwrap();

            let endpoint_url = resolve_endpoint_for_spec(ProviderKind::Copilot, "gpt-4.1", None);
            assert_eq!(
                endpoint_url,
                "https://copilot-api.company.ghe.com/chat/completions"
            );

            let store = SqliteSessionStore::open(data.join("sessions.sqlite")).unwrap();
            let spec = ResolvedProviderSpec {
                kind: ProviderKind::Copilot,
                provider_id: "copilot".to_owned(),
                model_id: "gpt-4.1".to_owned(),
                display_name: "copilot/gpt-4.1".to_owned(),
                endpoint_url,
                thinking_effort: "off".to_owned(),
                context_window_tokens: 128_000,
                source: "env:GITHUB_COPILOT_TOKEN".to_owned(),
                from_oms_catalog: false,
            };
            let built = build_copilot_provider(
                &spec,
                LiveEpochFence::initial(),
                store,
                SessionId::new(1),
                &data,
                Some(&ws),
                None,
                None,
            )
            .unwrap();

            assert!(
                built.capabilities.iter().any(|cap| matches!(
                    cap,
                    CapabilitySpec::NetworkConnect { origin, .. }
                        if origin == "https://copilot-api.company.ghe.com:443"
                )),
                "capabilities must target Enterprise host: {:?}",
                built.capabilities
            );
            assert!(
                !built.capabilities.iter().any(|cap| matches!(
                    cap,
                    CapabilitySpec::NetworkConnect { origin, .. }
                        if origin.contains("githubcopilot.com")
                )),
                "must not override Enterprise host back to public githubcopilot.com: {:?}",
                built.capabilities
            );

            drop(built);
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::copilot::tests::copilot_enterprise_host_preserves_enterprise_origin_without_public_override",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("COPILOT_ENTERPRISE_HOST", "company.ghe.com")
            .env("GITHUB_COPILOT_TOKEN", "ghu_enterprise_test_token_1234567890")
            .env_remove("COPILOT_API_BASE_URL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn copilot_oms_auth_session_manager_redacts_exchanged_session_tokens() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_COPILOT_AUTH_REDACT";

        if std::env::var_os(PROBE_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                use tokio::{
                    io::{AsyncReadExt as _, AsyncWriteExt as _},
                    net::TcpListener,
                };

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let session_token = "tid=copilot-exchanged-session-jwt-secret-99887766;exp=4102444800";
                let session_token_srv = session_token.to_owned();
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut buf = [0_u8; 2048];
                    let _read = socket.read(&mut buf).await.unwrap();
                    let body = serde_json::json!({
                        "token": session_token_srv,
                        "expires_at": 4_102_444_800_u64,
                        "endpoints": { "api": format!("http://{addr}") }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(resp.as_bytes()).await.unwrap();
                });

                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let dir = std::env::temp_dir().join(format!(
                    "oms-next-copilot-redact-{}-{nanos}",
                    std::process::id()
                ));
                let ws = dir.join("workspace");
                let data = dir.join("data");
                std::fs::create_dir_all(&ws).unwrap();
                std::fs::create_dir_all(&data).unwrap();

                let raw_oauth = "ghu_long_lived_github_oauth_secret_0123456789";
                let auth_store = Arc::new(
                    crate::auth::open_credential_store(&data, Some(&ws)).unwrap(),
                );
                let secret = oms_auth::CredentialSecret::oauth(oms_auth::OAuthTokenSecret::new(
                    oms_auth::SecretString::new(raw_oauth).unwrap(),
                ));
                let meta = auth_store
                    .upsert_credential(&ProviderId::github_copilot(), &secret, false)
                    .unwrap();

                // Exercise the exact `ScopedHttpCredentialBroker::with_redactor(redactor.clone())`
                // + `CopilotSessionManager` wiring used by `build_copilot_provider`.
                let redactor = build_redactor_for_secrets(&[]).unwrap();
                let scoped_broker = Arc::new(
                    ScopedHttpCredentialBroker::new(LiveEpochFence::initial())
                        .unwrap()
                        .with_redactor(redactor.clone())
                        .unwrap(),
                );
                let base = format!("http://{addr}");
                let endpoints =
                    CopilotEndpoints::loopback_for_testing(CopilotHost::Public, &base, &base)
                        .unwrap();
                let manager =
                    CopilotSessionManager::new(auth_store, meta.id, scoped_broker, endpoints)
                        .unwrap();

                let lease = manager.ensure_session().await.unwrap();
                assert!(!format!("{lease:?}").contains(session_token));
                // Both the transient OAuth token and the exchanged Copilot session token MUST be
                // automatically redacted by the shared StreamingLiteralRedactor.
                assert_eq!(
                    redactor.redact_bytes(
                        format!("oauth={raw_oauth} session={session_token}").as_bytes()
                    ),
                    b"oauth=[REDACTED] session=[REDACTED]"
                );

                server.await.unwrap();
                drop(manager);
                std::fs::remove_dir_all(&dir).unwrap();
            });
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::copilot::tests::copilot_oms_auth_session_manager_redacts_exchanged_session_tokens",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env_remove("GITHUB_COPILOT_TOKEN")
            .env_remove("GITHUB_TOKEN")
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
