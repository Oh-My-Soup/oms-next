//! Google Gemini provider behind a scoped credential broker.

use std::{path::Path, sync::Arc};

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
    replay::{session_image_resolver, session_replay_store},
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

#[cfg_attr(
    not(feature = "auth"),
    expect(
        clippy::unused_async,
        reason = "only awaits OAuth token refresh when the auth feature is enabled"
    )
)]
pub(super) async fn build_google_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    exposed_workspace: Option<&Path>,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    let base_url = spec.endpoint_url.trim().to_owned();
    let allowed_path = key_path(&base_url)?;

    let (auth_mode, redactor, secret_handle, affinity, broker): (
        GoogleAuthMode,
        _,
        SecretHandleId,
        _,
        Arc<dyn HttpCredentialBroker>,
    ) = if let Ok((env_name, secret_val)) = require_first_env(
        &[
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_OAUTH_ACCESS_TOKEN",
        ],
        "google",
    ) {
        let auth_mode = if env_name == "GOOGLE_OAUTH_ACCESS_TOKEN" {
            GoogleAuthMode::OAuthBearer
        } else {
            GoogleAuthMode::ApiKeyHeader
        };
        let redactor = build_redactor_for_secrets(&[("google_api_key", &secret_val)])?;
        let secret_handle = SecretHandleId::new("google-api-key")
            .map_err(|error| format!("invalid secret handle: {error}"))?;
        let affinity = match auth_mode {
            GoogleAuthMode::ApiKeyHeader => build_key_affinity("oms-next-google", &secret_val)?,
            GoogleAuthMode::OAuthBearer => build_account_affinity("oms-next-google-oauth")?,
        };
        let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
            epochs.clone(),
            &redactor,
            Some(HttpSecret {
                handle: secret_handle.clone(),
                value: secret_val,
                target_url: &base_url,
                allowed_paths: vec![allowed_path],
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
            let Some(registered) = crate::auth::select_and_register_provider_credential(
                crate::auth::BrokeredAuthRequest {
                    data_dir,
                    workspace: exposed_workspace,
                    kind: super::ProviderKind::Google,
                    session_id,
                    model_id: &spec.model_id,
                    endpoint_url: &base_url,
                    allowed_paths: vec![allowed_path],
                    provider_module_id: PROVIDER_MODULE_ID,
                    credential_header: "x-goog-api-key",
                    credential_prefix: None,
                    oauth_credential_header: Some("authorization"),
                    oauth_credential_prefix: Some("Bearer "),
                },
                scoped,
            )
            .await?
            else {
                return Err(
                    "missing credentials for `google` provider: set GEMINI_API_KEY, GOOGLE_API_KEY, or GOOGLE_OAUTH_ACCESS_TOKEN (or authenticate with `oms-next auth login google` / `oms-next auth add google`)"
                        .to_owned(),
                );
            };
            let handle = registered.handle;
            let auth_mode = if handle
                .credential_header
                .eq_ignore_ascii_case("authorization")
            {
                GoogleAuthMode::OAuthBearer
            } else {
                GoogleAuthMode::ApiKeyHeader
            };
            (
                auth_mode,
                redactor,
                handle.secret_handle,
                handle.account_affinity,
                registered.broker,
            )
        }
        #[cfg(not(feature = "auth"))]
        {
            let _ = (data_dir, exposed_workspace, allowed_path);
            return Err(
                "missing credentials for `google` provider: set GEMINI_API_KEY, GOOGLE_API_KEY, or GOOGLE_OAUTH_ACCESS_TOKEN"
                    .to_owned(),
            );
        }
    };
    let capabilities = provider_capabilities(&base_url, Some(&secret_handle))?;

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

    let image_resolver = session_image_resolver(&store, session_id);
    let provider = GoogleGeminiProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct GoogleGeminiProvider: {error}"))?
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

    #[cfg(feature = "auth")]
    #[test]
    fn google_oms_auth_builds_provider_and_auto_redacts_secret() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_GOOGLE_AUTH";

        if std::env::var_os(PROBE_ENV).is_some() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "oms-next-google-auth-{}-{nanos}",
                std::process::id()
            ));
            let ws = dir.join("workspace");
            let data = dir.join("data");
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::create_dir_all(&data).unwrap();

            let raw_key = "AIzaSy-test-google-oms-auth-secret-012345";
            let auth_store = crate::auth::open_credential_store(&data, Some(&ws)).unwrap();
            let secret = oms_auth::CredentialSecret::api_key(oms_auth::ApiKeySecret::new(
                oms_auth::SecretString::new(raw_key).unwrap(),
            ));
            auth_store
                .upsert_credential(&oms_auth::ProviderId::google(), &secret, false)
                .unwrap();
            drop(auth_store);

            let store = SqliteSessionStore::open(data.join("sessions.sqlite")).unwrap();
            let spec = ResolvedProviderSpec {
                kind: super::super::ProviderKind::Google,
                provider_id: "google".to_owned(),
                model_id: "gemini-2.5-pro".to_owned(),
                display_name: "google/gemini-2.5-pro".to_owned(),
                endpoint_url: "https://generativelanguage.googleapis.com/v1beta".to_owned(),
                thinking_effort: "off".to_owned(),
                context_window_tokens: 1_000_000,
                source: "oms-auth:agent.db".to_owned(),
                from_oms_catalog: false,
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let built = rt
                .block_on(build_google_provider(
                    &spec,
                    LiveEpochFence::initial(),
                    store,
                    SessionId::new(1),
                    &data,
                    Some(&ws),
                    None,
                ))
                .unwrap();
            assert_eq!(
                built
                    .redactor
                    .redact_bytes(format!("key={raw_key}").as_bytes()),
                b"key=[REDACTED]"
            );
            drop(built);
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::google::tests::google_oms_auth_builds_provider_and_auto_redacts_secret",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env_remove("GEMINI_API_KEY")
            .env_remove("GOOGLE_API_KEY")
            .env_remove("GOOGLE_OAUTH_ACCESS_TOKEN")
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
