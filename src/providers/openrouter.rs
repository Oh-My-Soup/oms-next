//! `OpenRouter` provider behind a scoped credential broker.

use std::{path::Path, sync::Arc};

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_provider_openrouter::{OpenRouterConfig, OpenRouterProvider, PROVIDER_MODULE_ID};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::HttpCredentialBroker;
use oms_security_runtime::LiveEpochFence;
use oms_storage_sqlite::SqliteSessionStore;

use super::{
    BuiltProvider, ResolvedProviderSpec, ThinkingDeltaHook,
    credentials::{
        HttpSecret, build_http_broker, build_key_affinity, build_redactor_for_secrets,
        provider_capabilities, require_first_env, wrap_redacted_thinking_hook,
    },
    replay::{session_image_resolver, session_replay_store},
};
use crate::config::OmsResult;

fn supports_catalog_vision(model_id: &str) -> bool {
    oms_model_catalog::bundled_catalog()
        .find_model_for_request("openrouter", model_id)
        .is_some_and(oms_model_catalog::CatalogModel::supports_vision)
}

#[cfg_attr(
    not(feature = "auth"),
    expect(
        clippy::unused_async,
        reason = "only awaits OAuth token refresh when the auth feature is enabled"
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "provider constructor binds spec, epochs, store, session, paths, instructions, and hook once"
)]
pub(super) async fn build_openrouter_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    exposed_workspace: Option<&Path>,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
    let (redactor, secret_handle, affinity, broker): (
        _,
        SecretHandleId,
        _,
        Arc<dyn HttpCredentialBroker>,
    ) = if let Ok((_, api_key)) = require_first_env(&["OPENROUTER_API_KEY"], "openrouter") {
        let redactor = build_redactor_for_secrets(&[("openrouter_api_key", &api_key)])?;
        let secret_handle = SecretHandleId::new("openrouter-api-key")
            .map_err(|error| format!("invalid secret handle: {error}"))?;
        let affinity = build_key_affinity("oms-next-openrouter", &api_key)?;
        let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
            epochs.clone(),
            &redactor,
            Some(HttpSecret {
                handle: secret_handle.clone(),
                value: api_key,
                target_url: &spec.endpoint_url,
                allowed_paths: Vec::new(),
                provider: PROVIDER_MODULE_ID,
                account: affinity.clone(),
            }),
        )? as _;
        (redactor, secret_handle, affinity, broker)
    } else {
        #[cfg(feature = "auth")]
        {
            let redactor = build_redactor_for_secrets(&[])?;
            let scoped = build_http_broker(epochs.clone(), &redactor, None)?;
            let Some(registered) = crate::auth::select_and_register_provider_credential(
                crate::auth::BrokeredAuthRequest {
                    data_dir,
                    workspace: exposed_workspace,
                    kind: super::ProviderKind::OpenRouter,
                    session_id,
                    model_id: &spec.model_id,
                    endpoint_url: &spec.endpoint_url,
                    allowed_paths: Vec::new(),
                    provider_module_id: PROVIDER_MODULE_ID,
                    credential_header: "authorization",
                    credential_prefix: Some("Bearer "),
                    oauth_credential_header: Some("authorization"),
                    oauth_credential_prefix: Some("Bearer "),
                },
                scoped,
            )
            .await?
            else {
                return Err(
                    "missing credentials for `openrouter` provider: set OPENROUTER_API_KEY (or authenticate with `oms-next auth login openrouter` / `oms-next auth add openrouter`)"
                        .to_owned(),
                );
            };
            let handle = registered.handle;
            (
                redactor,
                handle.secret_handle,
                handle.account_affinity,
                registered.broker,
            )
        }
        #[cfg(not(feature = "auth"))]
        {
            let _ = (data_dir, exposed_workspace);
            return Err(
                "missing credentials for `openrouter` provider: set OPENROUTER_API_KEY".to_owned(),
            );
        }
    };

    let mut cfg = OpenRouterConfig::with_endpoint(
        spec.endpoint_url.clone(),
        spec.model_id.clone(),
        affinity,
        secret_handle.clone(),
    )
    .with_app_title("oms-next")
    .with_anthropic_cache_control(true)
    .with_redirect_policy(RedirectPolicy::DenyAll);

    if let Some(sys) = system_instructions {
        cfg = cfg.with_instructions_override(sys);
    }
    if !spec.thinking_effort.eq_ignore_ascii_case("off") && !spec.thinking_effort.trim().is_empty()
    {
        cfg = cfg.with_reasoning_effort(spec.thinking_effort.clone());
    }

    let capabilities = provider_capabilities(&cfg.endpoint_url, Some(&secret_handle))?;

    let mut provider = OpenRouterProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct OpenRouterProvider: {error}"))?
        .with_epoch_provider(Arc::new(epochs))
        .with_replay_store(session_replay_store(&store, session_id, &redactor))
        .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
            store.clone(),
            session_id,
            Some(redactor.clone()),
        )));
    if supports_catalog_vision(&spec.model_id) {
        provider = provider.with_image_resolver(session_image_resolver(&store, session_id));
    }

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
mod capability_tests {
    use super::supports_catalog_vision;
    use crate::providers::ProviderKind;

    #[test]
    fn default_openrouter_model_supports_catalog_vision() {
        assert!(supports_catalog_vision(
            ProviderKind::OpenRouter.default_model()
        ));
    }

    #[test]
    fn catalog_vision_gate_fails_closed_and_normalizes_openrouter_routes() {
        assert!(supports_catalog_vision(
            "openrouter/anthropic/claude-sonnet-4-6:free@anthropic"
        ));
        assert!(!supports_catalog_vision("deepseek/deepseek-r1"));
        assert!(!supports_catalog_vision("unknown/vendor-model"));
    }
}

#[cfg(feature = "auth")]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openrouter_oms_auth_builds_provider_and_auto_redacts_secret() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_OPENROUTER_AUTH";

        if std::env::var_os(PROBE_ENV).is_some() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "oms-next-openrouter-auth-{}-{nanos}",
                std::process::id()
            ));
            let ws = dir.join("workspace");
            let data = dir.join("data");
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::create_dir_all(&data).unwrap();

            let raw_key = "sk-or-v1-test-openrouter-oms-auth-secret-556677";
            let auth_store = crate::auth::open_credential_store(&data, Some(&ws)).unwrap();
            let secret = oms_auth::CredentialSecret::api_key(oms_auth::ApiKeySecret::new(
                oms_auth::SecretString::new(raw_key).unwrap(),
            ));
            auth_store
                .upsert_credential(&oms_auth::ProviderId::openrouter(), &secret, false)
                .unwrap();
            drop(auth_store);

            let store = SqliteSessionStore::open(data.join("sessions.sqlite")).unwrap();
            let spec = ResolvedProviderSpec {
                kind: super::super::ProviderKind::OpenRouter,
                provider_id: "openrouter".to_owned(),
                model_id: "anthropic/claude-sonnet-4".to_owned(),
                display_name: "openrouter/anthropic/claude-sonnet-4".to_owned(),
                endpoint_url: "https://openrouter.ai/api/v1/chat/completions".to_owned(),
                thinking_effort: "off".to_owned(),
                context_window_tokens: 200_000,
                source: "oms-auth:agent.db".to_owned(),
                from_oms_catalog: false,
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let built = rt
                .block_on(build_openrouter_provider(
                    &spec,
                    LiveEpochFence::initial(),
                    store,
                    SessionId::new(1),
                    &data,
                    Some(&ws),
                    None,
                    None,
                ))
                .unwrap();
            assert_eq!(
                built
                    .redactor
                    .redact_bytes(format!("token={raw_key}").as_bytes()),
                b"token=[REDACTED]"
            );
            drop(built);
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::openrouter::tests::openrouter_oms_auth_builds_provider_and_auto_redacts_secret",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env_remove("OPENROUTER_API_KEY")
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
