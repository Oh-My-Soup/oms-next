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
    replay::{session_image_resolver, session_replay_store},
};
use crate::config::OmsResult;

#[cfg_attr(
    not(feature = "auth"),
    expect(
        clippy::unused_async,
        reason = "only awaits OAuth token refresh when the auth feature is enabled"
    )
)]
pub(super) async fn build_anthropic_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    exposed_workspace: Option<&Path>,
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
            let Some(registered) = crate::auth::select_and_register_provider_credential(
                crate::auth::BrokeredAuthRequest {
                    data_dir,
                    workspace: exposed_workspace,
                    kind: super::ProviderKind::Anthropic,
                    session_id,
                    model_id: &spec.model_id,
                    endpoint_url: &endpoint,
                    allowed_paths,
                    provider_module_id: PROVIDER_MODULE_ID,
                    credential_header: "x-api-key",
                    credential_prefix: None,
                    oauth_credential_header: Some("authorization"),
                    oauth_credential_prefix: Some("Bearer "),
                },
                scoped,
            )
            .await?
            else {
                return Err(
                    "missing credentials for `anthropic` provider: set ANTHROPIC_API_KEY or ANTHROPIC_OAUTH_TOKEN (or authenticate with `oms-next auth login anthropic` / `oms-next auth add anthropic`)"
                        .to_owned(),
                );
            };
            let handle = registered.handle;
            let auth_mode = if handle
                .credential_header
                .eq_ignore_ascii_case("authorization")
            {
                AnthropicAuthMode::OAuthBearer
            } else {
                AnthropicAuthMode::ApiKey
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
            let _ = (data_dir, exposed_workspace, allowed_paths);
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

    let image_resolver = session_image_resolver(&store, session_id);
    let provider = AnthropicMessagesProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct AnthropicMessagesProvider: {error}"))?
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

#[cfg(feature = "auth")]
#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    use oms_auth::{CredentialSecret, OAuthTokenSecret, ProviderId, SecretString};
    use oms_contracts::{
        AttemptId, AuthorizationDomain, BranchId, CanonicalMessage, ContentBlock, ContentDigest,
        MessageRole, ProviderRequestPlan, RunId, TurnId,
    };
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-anthropic-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn anthropic_oms_auth_oauth_sends_bearer_header_and_auto_redacts_secret() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_ANTHROPIC_OAUTH";

        if std::env::var_os(PROBE_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                        let read = socket.read(&mut chunk).await.unwrap();
                        if read == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                    }
                    let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    socket.write_all(resp.as_bytes()).await.unwrap();
                    String::from_utf8_lossy(&buf).into_owned()
                });

                let dir = temp_dir("oauth");
                let ws = dir.join("workspace");
                let data = dir.join("data");
                fs::create_dir_all(&ws).unwrap();
                fs::create_dir_all(&data).unwrap();

                let raw_oauth = "sk-ant-oat01-builder-oauth-secret-99887766";
                let auth_store = crate::auth::open_credential_store(&data, Some(&ws)).unwrap();
                let secret = CredentialSecret::oauth(OAuthTokenSecret::new(
                    SecretString::new(raw_oauth).unwrap(),
                ));
                auth_store
                    .upsert_credential(&ProviderId::anthropic(), &secret, false)
                    .unwrap();
                drop(auth_store);

                let store = SqliteSessionStore::open(data.join("sessions.sqlite")).unwrap();
                let spec = ResolvedProviderSpec {
                    kind: super::super::ProviderKind::Anthropic,
                    provider_id: "anthropic".to_owned(),
                    model_id: "claude-sonnet-4-6".to_owned(),
                    display_name: "anthropic/claude-sonnet-4-6".to_owned(),
                    endpoint_url: format!("http://{addr}/v1/messages"),
                    thinking_effort: "off".to_owned(),
                    context_window_tokens: 200_000,
                    source: "oms-auth:agent.db".to_owned(),
                    from_oms_catalog: false,
                };
                let built = build_anthropic_provider(
                    &spec,
                    LiveEpochFence::initial(),
                    store,
                    SessionId::new(1),
                    &data,
                    Some(&ws),
                    None,
                )
                .await
                .unwrap();

                // BuiltProvider.redactor MUST automatically redact the oms-auth credential.
                assert_eq!(
                    built
                        .redactor
                        .redact_bytes(format!("echo {raw_oauth} end").as_bytes()),
                    b"echo [REDACTED] end"
                );

                let plan = ProviderRequestPlan {
                    session_id: SessionId::new(1),
                    branch_id: BranchId::initial(),
                    run_id: RunId::initial(),
                    turn_id: TurnId::initial(),
                    attempt_id: AttemptId::initial(),
                    model: "claude-sonnet-4-6".to_owned(),
                    messages: vec![CanonicalMessage {
                        entry_id: 1,
                        parent_entry_id: None,
                        turn_id: TurnId::initial(),
                        role: MessageRole::User,
                        content: vec![ContentBlock::Text {
                            text: "hi".to_owned(),
                        }],
                        created_at_unix_ms: 1,
                        injection_receipts: Vec::new(),
                    }],
                    tools: Vec::new(),
                    rendered_contributions: Vec::new(),
                    replay_attachments: Vec::new(),
                    continuation: None,
                    projection_constraints: None,
                    cache_routing_key: None,
                    prefix_fingerprint: None,
                    authorization_domain: AuthorizationDomain::new("test").unwrap(),
                    plan_digest: ContentDigest::sha256_of(b"test-plan"),
                };
                let (tx, _rx) = tokio::sync::mpsc::channel(8);
                let _outcome = built.provider.stream_turn(plan, tx).await;
                let request = server.await.unwrap().to_ascii_lowercase();
                assert!(
                    request.contains(&format!("authorization: bearer {raw_oauth}")),
                    "expected Authorization: Bearer header, got:\n{request}"
                );
                assert!(
                    !request.contains("x-api-key:"),
                    "unexpected x-api-key header on OAuth request:\n{request}"
                );

                drop(built);
                fs::remove_dir_all(&dir).unwrap();
            });
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::anthropic::tests::anthropic_oms_auth_oauth_sends_bearer_header_and_auto_redacts_secret",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_OAUTH_TOKEN")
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
