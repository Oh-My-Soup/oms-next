//! xAI provider behind a scoped credential broker.

use std::{path::Path, sync::Arc};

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
    replay::{session_image_resolver, session_replay_store},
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
pub(super) async fn build_xai_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    exposed_workspace: Option<&Path>,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<BuiltProvider> {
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
    let region = xai_region_for_base_url(base_candidate);
    let dialect_suffix = match dialect {
        XaiApiDialect::ChatCompletions => "/chat/completions",
        XaiApiDialect::Responses => "/responses",
    };
    let target_url = match &region {
        XaiRegion::Default => format!("{XAI_DEFAULT_BASE_URL}{dialect_suffix}"),
        XaiRegion::UsEast1 => format!("{XAI_US_EAST_1_BASE_URL}{dialect_suffix}"),
        XaiRegion::EuWest1 => format!("{XAI_EU_WEST_1_BASE_URL}{dialect_suffix}"),
        XaiRegion::Custom { base_url } => {
            format!("{}{dialect_suffix}", base_url.trim_end_matches('/'))
        }
    };
    let parsed_target = Url::parse(&target_url).map_err(|error| {
        format!(
            "invalid xAI endpoint URL `{}`: {error}",
            hide_url_secrets(&target_url)
        )
    })?;
    let allowed_paths = if parsed_target.path().starts_with('/') && !parsed_target.path().is_empty()
    {
        vec![parsed_target.path().to_owned()]
    } else {
        Vec::new()
    };

    let (redactor, secret_handle, affinity, broker): (
        _,
        SecretHandleId,
        _,
        Arc<dyn HttpCredentialBroker>,
    ) = if let Ok((_, api_key)) = require_first_env(&["XAI_API_KEY"], "xai") {
        let redactor = build_redactor_for_secrets(&[("xai_api_key", &api_key)])?;
        let secret_handle = SecretHandleId::new("xai-api-key")
            .map_err(|error| format!("invalid secret handle: {error}"))?;
        let affinity = build_key_affinity("oms-next-xai", &api_key)?;
        let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
            epochs.clone(),
            &redactor,
            Some(HttpSecret {
                handle: secret_handle.clone(),
                value: api_key,
                target_url: &target_url,
                allowed_paths,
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
                    kind: super::ProviderKind::Xai,
                    session_id,
                    model_id: &spec.model_id,
                    endpoint_url: &target_url,
                    allowed_paths,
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
                    "missing credentials for `xai` provider: set XAI_API_KEY (or authenticate with `oms-next auth login xai` / `oms-next auth add xai`)"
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
            let _ = (data_dir, exposed_workspace, allowed_paths);
            return Err("missing credentials for `xai` provider: set XAI_API_KEY".to_owned());
        }
    };

    let mut cfg = XaiConfig::new(
        region,
        spec.model_id.clone(),
        affinity,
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
    let capabilities = provider_capabilities(&resolved_url, Some(&secret_handle))?;

    let image_resolver = session_image_resolver(&store, session_id);
    let mut provider = XaiProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct XaiProvider: {error}"))?
        .with_epoch_provider(Arc::new(epochs))
        .with_replay_store(session_replay_store(&store, session_id, &redactor))
        .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
            store,
            session_id,
            Some(redactor.clone()),
        )))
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
                resolve_endpoint_for_spec(ProviderKind::Xai, "grok-4", Some("https://api.x.ai/v1")),
                "https://api.x.ai/v1/chat/completions"
            );
            assert_eq!(
                resolve_endpoint_for_spec(ProviderKind::Xai, "grok-4", None),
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

    #[cfg(feature = "auth")]
    #[test]
    fn xai_oms_auth_builds_provider_and_auto_redacts_secret() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_XAI_AUTH";

        if std::env::var_os(PROBE_ENV).is_some() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("oms-next-xai-auth-{}-{nanos}", std::process::id()));
            let ws = dir.join("workspace");
            let data = dir.join("data");
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::create_dir_all(&data).unwrap();

            let raw_key = "xai-test-oms-auth-secret-77889900";
            let auth_store = crate::auth::open_credential_store(&data, Some(&ws)).unwrap();
            let secret = oms_auth::CredentialSecret::api_key(oms_auth::ApiKeySecret::new(
                oms_auth::SecretString::new(raw_key).unwrap(),
            ));
            auth_store
                .upsert_credential(&oms_auth::ProviderId::xai(), &secret, false)
                .unwrap();
            drop(auth_store);

            let store = SqliteSessionStore::open(data.join("sessions.sqlite")).unwrap();
            let spec = ResolvedProviderSpec {
                kind: ProviderKind::Xai,
                provider_id: "xai".to_owned(),
                model_id: "grok-4".to_owned(),
                display_name: "xai/grok-4".to_owned(),
                endpoint_url: "https://api.x.ai/v1/chat/completions".to_owned(),
                thinking_effort: "off".to_owned(),
                context_window_tokens: 256_000,
                source: "oms-auth:agent.db".to_owned(),
                from_oms_catalog: false,
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let built = rt
                .block_on(build_xai_provider(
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
                "providers::xai::tests::xai_oms_auth_builds_provider_and_auto_redacts_secret",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env_remove("XAI_API_KEY")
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
