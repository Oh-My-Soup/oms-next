//! Offline unit tests for encrypted credential storage, CLI `auth` commands, and startup /
//! mid-session OAuth token refresh coordination.

use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use oms_auth::{
    ApiKeySecret, AuthError, BrokerRegistrationSpec, CredentialSecret, OAuthEngine,
    OAuthHttpRequest, OAuthHttpResponse, OAuthHttpTransport, OAuthSleeper, OAuthTokenSecret,
    ProviderId, SecretString, ZeroizingBytes,
};
use oms_contracts::{CredentialScope, HttpBrokerRequest, RedirectPolicy, SessionId};
use oms_security_runtime::{
    LiveEpochFence, ScopedHttpCredentialBroker, StreamingLiteralRedactor, canonical_origin,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    sync::oneshot,
};
use url::Url;

use super::{
    BrokeredAuthRequest,
    commands::{add_api_key_credential, login_with_engine, run_auth_login_cmd},
    has_stored_credential, inspect_auth_store, list_stored_credentials, open_credential_store,
    refresh_broker::select_and_register_for_provider_id_with_transport,
    run_auth_remove_cmd, select_and_register_provider_credential,
};
use crate::providers::ProviderKind;

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "oms-next-auth-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockOAuthTransport {
    responses: Mutex<VecDeque<OAuthHttpResponse>>,
    seen_urls: Mutex<Vec<String>>,
}

impl MockOAuthTransport {
    fn new(responses: Vec<OAuthHttpResponse>) -> Self {
        Self {
            responses: Mutex::new(VecDeque::from(responses)),
            seen_urls: Mutex::new(Vec::new()),
        }
    }

    fn json_ok(value: &serde_json::Value) -> OAuthHttpResponse {
        OAuthHttpResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]),
            body: ZeroizingBytes::new(value.to_string().into_bytes()),
        }
    }
}

#[async_trait]
impl OAuthHttpTransport for MockOAuthTransport {
    async fn send(&self, request: OAuthHttpRequest) -> Result<OAuthHttpResponse, AuthError> {
        self.seen_urls.lock().unwrap().push(request.url);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| AuthError::OAuthHttp {
                status: None,
                message: "mock OAuth transport had no queued response".to_owned(),
            })
    }
}

struct InstantSleeper;

#[async_trait]
impl OAuthSleeper for InstantSleeper {
    async fn sleep(&self, _duration: Duration) {}
}

#[test]
fn credential_store_refuses_opening_inside_workspace() {
    let dir = temp_dir("containment");
    let ws = dir.join("workspace");
    let data_inside = ws.join("data");
    fs::create_dir_all(&data_inside).unwrap();

    let err = open_credential_store(&data_inside, Some(&ws)).unwrap_err();
    assert!(err.contains("inside workspace"), "{err}");

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn credential_store_refuses_opening_inside_home_when_home_is_exposed_workspace() {
    const PROBE_ENV: &str = "OMS_NEXT_TEST_AUTH_HOME_CONTAINMENT";

    if let Ok(home_raw) = std::env::var(PROBE_ENV) {
        let home = PathBuf::from(home_raw);
        let data_inside_home = home.join(".local/share/oms-next");
        fs::create_dir_all(&data_inside_home).unwrap();
        let err = open_credential_store(&data_inside_home, Some(&home)).unwrap_err();
        assert!(err.contains("inside workspace"), "{err}");

        let data_outside_home = home.parent().unwrap().join("external-data");
        fs::create_dir_all(&data_outside_home).unwrap();
        let store = open_credential_store(&data_outside_home, Some(&home)).unwrap();
        drop(store);
        return;
    }

    let dir = temp_dir("home-containment");
    let home = dir.join("fake-home");
    fs::create_dir_all(&home).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "auth::tests::credential_store_refuses_opening_inside_home_when_home_is_exposed_workspace",
            "--nocapture",
        ])
        .env(PROBE_ENV, &home)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    fs::remove_dir_all(&dir).unwrap();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
}

#[tokio::test]
async fn stored_credential_registers_opaque_handle_in_broker_and_auto_redacts_api_key_and_oauth() {
    let dir = temp_dir("broker");
    let ws = dir.join("workspace");
    let data = dir.join("data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&data).unwrap();

    let raw_secret = "sk-test-oms-auth-secret-9876543210";
    let store = open_credential_store(&data, Some(&ws)).unwrap();
    let secret =
        CredentialSecret::ApiKey(ApiKeySecret::new(SecretString::new(raw_secret).unwrap()));
    store
        .upsert_credential(&ProviderId::anthropic(), &secret, false)
        .unwrap();
    drop(store);

    assert!(has_stored_credential(&data, ProviderKind::Anthropic));
    assert!(!has_stored_credential(&data, ProviderKind::Xai));

    let redactor = StreamingLiteralRedactor::with_default_limit(Vec::new()).unwrap();
    let redactor_clone = redactor.clone();
    let broker = Arc::new(
        ScopedHttpCredentialBroker::new(LiveEpochFence::initial())
            .unwrap()
            .with_redactor(redactor)
            .unwrap(),
    );
    let registered = select_and_register_provider_credential(
        BrokeredAuthRequest {
            data_dir: &data,
            workspace: Some(&ws),
            kind: ProviderKind::Anthropic,
            session_id: SessionId::new(1),
            model_id: "claude-sonnet-4-6",
            endpoint_url: "https://api.anthropic.com/v1/messages",
            allowed_paths: vec!["/v1/messages".to_owned()],
            provider_module_id: "oms/provider-anthropic",
            credential_header: "x-api-key",
            credential_prefix: None,
            oauth_credential_header: Some("authorization"),
            oauth_credential_prefix: Some("Bearer "),
        },
        broker,
    )
    .await
    .unwrap()
    .expect("expected brokered handle");
    let handle = registered.handle;

    let debug_str = format!("{handle:?}");
    assert!(!debug_str.contains(raw_secret), "{debug_str}");
    assert_eq!(handle.provider, ProviderId::anthropic());
    assert_eq!(handle.credential_header, "x-api-key");
    assert_eq!(handle.credential_prefix, None);
    assert_eq!(
        redactor_clone.redact_bytes(format!("leaked {raw_secret}!").as_bytes()),
        b"leaked [REDACTED]!"
    );

    // Verify OAuth credentials select `authorization` + `Bearer ` and auto-redact too.
    let oauth_data = dir.join("oauth-data");
    fs::create_dir_all(&oauth_data).unwrap();
    let raw_oauth = "sk-ant-oat01-secret-oauth-token-123456";
    let oauth_store = open_credential_store(&oauth_data, Some(&ws)).unwrap();
    let oauth_secret =
        CredentialSecret::oauth(OAuthTokenSecret::new(SecretString::new(raw_oauth).unwrap()));
    oauth_store
        .upsert_credential(&ProviderId::anthropic(), &oauth_secret, false)
        .unwrap();
    drop(oauth_store);

    let oauth_redactor = StreamingLiteralRedactor::with_default_limit(Vec::new()).unwrap();
    let oauth_redactor_clone = oauth_redactor.clone();
    let oauth_broker = Arc::new(
        ScopedHttpCredentialBroker::new(LiveEpochFence::initial())
            .unwrap()
            .with_redactor(oauth_redactor)
            .unwrap(),
    );
    let oauth_registered = select_and_register_provider_credential(
        BrokeredAuthRequest {
            data_dir: &oauth_data,
            workspace: Some(&ws),
            kind: ProviderKind::Anthropic,
            session_id: SessionId::new(2),
            model_id: "claude-sonnet-4-6",
            endpoint_url: "https://api.anthropic.com/v1/messages",
            allowed_paths: vec!["/v1/messages".to_owned()],
            provider_module_id: "oms/provider-anthropic",
            credential_header: "x-api-key",
            credential_prefix: None,
            oauth_credential_header: Some("authorization"),
            oauth_credential_prefix: Some("Bearer "),
        },
        oauth_broker,
    )
    .await
    .unwrap()
    .expect("expected oauth handle");

    assert_eq!(oauth_registered.handle.credential_header, "authorization");
    assert_eq!(
        oauth_registered.handle.credential_prefix.as_deref(),
        Some("Bearer ")
    );
    assert_eq!(
        oauth_redactor_clone.redact_bytes(format!("leaked {raw_oauth}!").as_bytes()),
        b"leaked [REDACTED]!"
    );

    let summary = inspect_auth_store(&data);
    assert!(summary.compiled);
    assert!(summary.initialized);
    assert_eq!(summary.credential_count, 1);
    assert_eq!(summary.providers, vec!["anthropic"]);

    drop(registered.broker);
    drop(oauth_registered);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn auth_add_and_remove_manage_encrypted_api_key_credentials() {
    let dir = temp_dir("add-remove");
    let data = dir.join("data");
    fs::create_dir_all(&data).unwrap();

    let meta = add_api_key_credential(
        &data,
        "claude",
        "sk-ant-test-key-001122334455".to_owned(),
        Some("work-key"),
    )
    .unwrap();
    assert_eq!(meta.provider, ProviderId::anthropic());
    assert_eq!(meta.label.as_deref(), Some("work-key"));
    assert_eq!(
        list_stored_credentials(&data, Some(&ProviderId::anthropic()))
            .unwrap()
            .len(),
        1
    );

    run_auth_remove_cmd(&data, meta.id.as_u64(), false).unwrap();
    assert_eq!(
        list_stored_credentials(&data, Some(&ProviderId::anthropic())).unwrap(),
        [] as [oms_auth::StoredCredentialMeta; 0]
    );

    let err = run_auth_remove_cmd(&data, meta.id.as_u64(), false).unwrap_err();
    assert!(err.contains("not found"), "{err}");

    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn auth_login_pkce_and_device_code_persist_oauth_tokens_offline() {
    let dir = temp_dir("oauth-login");
    let data = dir.join("data");
    fs::create_dir_all(&data).unwrap();

    let store = Arc::new(open_credential_store(&data, None).unwrap());
    let transport = Arc::new(MockOAuthTransport::new(vec![
        // 1. PKCE token exchange for openai-codex
        MockOAuthTransport::json_ok(&serde_json::json!({
            "access_token": "codex-access-token-1234567890",
            "refresh_token": "codex-refresh-token-1234567890",
            "expires_in": 3600
        })),
        // 2. Device authorization initiation for github-copilot
        MockOAuthTransport::json_ok(&serde_json::json!({
            "device_code": "dev-code-1",
            "user_code": "ABCD-1234",
            "verification_uri": "https://github.com/login/device",
            "expires_in": 900,
            "interval": 1
        })),
        // 3. Device token polling response for github-copilot
        MockOAuthTransport::json_ok(&serde_json::json!({
            "access_token": "ghu_device_code_token_0987654321",
            "token_type": "bearer"
        })),
    ]));
    let engine = OAuthEngine::with_sleeper(Arc::clone(&store), transport, Arc::new(InstantSleeper));

    // PKCE flow completed via manual pasted callback URL carrying matching state.
    let (paste_tx, paste_rx) = oneshot::channel();
    let codex_meta = login_with_engine(
        &engine,
        &ProviderId::openai_codex(),
        Some(0),
        Some(paste_rx),
        move |authorize_url, redirect_uri| {
            let parsed = Url::parse(authorize_url).unwrap();
            let state = parsed
                .query_pairs()
                .find(|(key, _)| key == "state")
                .map(|(_, val)| val.into_owned())
                .unwrap();
            paste_tx
                .send(format!("{redirect_uri}?code=test-auth-code&state={state}"))
                .unwrap();
        },
        |_| panic!("PKCE flow must not invoke device-code prompt"),
    )
    .await
    .unwrap();
    assert_eq!(codex_meta.provider, ProviderId::openai_codex());

    // Device-code flow for github-copilot.
    let mut saw_user_code = String::new();
    let copilot_meta = login_with_engine(
        &engine,
        &ProviderId::github_copilot(),
        None,
        None,
        |_, _| panic!("device-code flow must not invoke PKCE prompt"),
        |prompt| {
            saw_user_code.clone_from(&prompt.user_code);
        },
    )
    .await
    .unwrap();
    assert_eq!(saw_user_code, "ABCD-1234");
    assert_eq!(copilot_meta.provider, ProviderId::github_copilot());

    let summary = inspect_auth_store(&data);
    assert_eq!(summary.credential_count, 2);
    assert_eq!(summary.providers, vec!["github-copilot", "openai-codex"]);

    drop(engine);
    drop(store);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn oauth_broker_refreshes_expiring_token_at_startup_and_mid_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("http://{addr}/v1/messages");

    let server = tokio::spawn(async move {
        let mut seen_auth_headers = Vec::new();
        for _ in 0..2 {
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
            let raw = String::from_utf8_lossy(&buf);
            let auth_line = raw
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or("")
                .trim()
                .to_owned();
            seen_auth_headers.push(auth_line);
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            socket.write_all(resp.as_bytes()).await.unwrap();
        }
        seen_auth_headers
    });

    let dir = temp_dir("oauth-refresh");
    let ws = dir.join("workspace");
    let data = dir.join("data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&data).unwrap();

    // Seed an already-expired OAuth credential with a refresh token.
    let expired_token = "tok-expired-initial-1111111111";
    let startup_refreshed_token = "tok-startup-fresh-2222222222";
    let mid_session_refreshed_token = "tok-midsession-fresh-3333333333";

    let store = open_credential_store(&data, Some(&ws)).unwrap();
    let initial_oauth = OAuthTokenSecret::new(SecretString::new(expired_token).unwrap())
        .with_refresh_token(SecretString::new("refresh-token-1").unwrap())
        .with_expires_at_unix_ms(1);
    let meta = store
        .upsert_credential(
            &ProviderId::anthropic(),
            &CredentialSecret::oauth(initial_oauth),
            false,
        )
        .unwrap();
    drop(store);

    let mock_oauth = Arc::new(MockOAuthTransport::new(vec![
        // 1. Startup proactive refresh returns a token expiring in 1 second (already within the
        //    60-second proactive skew window, so the second request will refresh again).
        MockOAuthTransport::json_ok(&serde_json::json!({
            "access_token": startup_refreshed_token,
            "refresh_token": "refresh-token-2",
            "expires_in": 3600
        })),
        // 2. Mid-session refresh triggered after the stored token expires.
        MockOAuthTransport::json_ok(&serde_json::json!({
            "access_token": mid_session_refreshed_token,
            "refresh_token": "refresh-token-3",
            "expires_in": 3600
        })),
    ]));

    let epochs = LiveEpochFence::initial();
    let redactor = StreamingLiteralRedactor::with_default_limit(Vec::new()).unwrap();
    let scoped = Arc::new(
        ScopedHttpCredentialBroker::new(epochs.clone())
            .unwrap()
            .with_redactor(redactor.clone())
            .unwrap(),
    );
    let origin = canonical_origin(&Url::parse(&endpoint).unwrap()).unwrap();
    let spec = BrokerRegistrationSpec::bearer("oms/provider-anthropic", vec![origin])
        .with_allowed_path_prefixes(vec!["/v1/messages".to_owned()])
        .with_allowed_methods(vec!["POST".to_owned()])
        .with_max_redirect_policy(RedirectPolicy::DenyAll)
        .with_oauth_header("authorization", Some("Bearer "));

    let registered = select_and_register_for_provider_id_with_transport(
        &data,
        Some(&ws),
        &ProviderId::anthropic(),
        SessionId::new(9),
        "claude-sonnet-4-6",
        spec,
        scoped,
        Some(mock_oauth.clone()),
    )
    .await
    .unwrap()
    .expect("expected OAuth credential");

    // Request #1 must already carry the startup-refreshed access token.
    let current_epochs = epochs.current();
    let make_req = || HttpBrokerRequest {
        method: "POST".to_owned(),
        url: endpoint.clone(),
        headers: BTreeMap::new(),
        body: Vec::new(),
        secret_handle: Some(registered.handle.secret_handle.clone()),
        credential_header: Some("authorization".to_owned()),
        credential_prefix: Some("Bearer ".to_owned()),
        credential_scope: Some(CredentialScope {
            provider_instance: "oms/provider-anthropic".to_owned(),
            account: registered.handle.account_affinity.clone(),
        }),
        redirect_policy: RedirectPolicy::DenyAll,
        timeout_ms: 5_000,
        lease_epoch: current_epochs.lease_epoch,
        policy_epoch: current_epochs.policy_epoch,
        capability_epoch: current_epochs.capability_epoch,
    };
    let resp1 = registered.broker.execute_http(make_req()).await.unwrap();
    assert_eq!(resp1.status, 200);

    // Simulate mid-session expiry by persisting an expired timestamp on the same credential row.
    let store2 = open_credential_store(&data, Some(&ws)).unwrap();
    let expiring_oauth = OAuthTokenSecret::new(SecretString::new(startup_refreshed_token).unwrap())
        .with_refresh_token(SecretString::new("refresh-token-2").unwrap())
        .with_expires_at_unix_ms(1);
    store2
        .update_credential_secret(meta.id, &CredentialSecret::oauth(expiring_oauth))
        .unwrap();
    drop(store2);

    // Request #2 reuses the SAME logical secret_handle; OAuthRefreshingBroker refreshes and
    // re-registers the new token transparently!
    let resp2 = registered.broker.execute_http(make_req()).await.unwrap();
    assert_eq!(resp2.status, 200);

    let headers = server.await.unwrap();
    assert_eq!(headers.len(), 2);
    assert!(
        headers[0].contains(startup_refreshed_token),
        "first request should use startup-refreshed token: {:?}",
        headers[0]
    );
    assert!(
        headers[1].contains(mid_session_refreshed_token),
        "second request should use mid-session refreshed token: {:?}",
        headers[1]
    );
    assert_eq!(mock_oauth.seen_urls.lock().unwrap().len(), 2);
    // Both refreshed tokens MUST be protected in the shared StreamingLiteralRedactor.
    assert_eq!(
        redactor.redact_bytes(
            format!("t1={startup_refreshed_token} t2={mid_session_refreshed_token}").as_bytes()
        ),
        b"t1=[REDACTED] t2=[REDACTED]"
    );

    drop(registered);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn auth_login_refuses_google_and_auth_add_rejects_unsupported_providers() {
    let dir = temp_dir("provider-guards");
    let data = dir.join("data");
    fs::create_dir_all(&data).unwrap();

    for raw in ["google", "gemini"] {
        let err = run_auth_login_cmd(&data, raw, None, false)
            .await
            .unwrap_err();
        assert!(
            err.contains("OAuth login for `google` is not yet available")
                && err.contains("GEMINI_API_KEY")
                && err.contains("oms-next auth add google"),
            "unexpected google login error for `{raw}`: {err}"
        );
    }

    for unsupported in ["azure", "antropic", "github-copilot"] {
        let err = add_api_key_credential(
            &data,
            unsupported,
            "sk-unsupported-test-key-0123456789".to_owned(),
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("does not read API keys from `agent.db`")
                && err.contains("openai")
                && err.contains("anthropic")
                && err.contains("google")
                && err.contains("openrouter")
                && err.contains("xai"),
            "unexpected auth add error for `{unsupported}`: {err}"
        );
    }

    let google_meta = add_api_key_credential(
        &data,
        "gemini",
        "AIzaSy-test-supported-google-key-012345".to_owned(),
        None,
    )
    .unwrap();
    assert_eq!(google_meta.provider, ProviderId::google());

    fs::remove_dir_all(&dir).unwrap();
}

/// Mock OAuth token server enforcing strict single-use refresh tokens (like `OpenAI` Codex):
/// accepting each refresh token at most once and returning `400 invalid_grant` on any reuse.
struct SingleUseRefreshTransport {
    state: Mutex<(String, u64, usize)>,
}

impl SingleUseRefreshTransport {
    fn new(initial_refresh_token: &str) -> Self {
        Self {
            state: Mutex::new((initial_refresh_token.to_owned(), 1, 0)),
        }
    }

    fn request_count(&self) -> usize {
        self.state.lock().unwrap().2
    }
}

#[async_trait]
impl OAuthHttpTransport for SingleUseRefreshTransport {
    async fn send(&self, request: OAuthHttpRequest) -> Result<OAuthHttpResponse, AuthError> {
        let body = String::from_utf8_lossy(request.body.as_slice()).into_owned();
        // Yield briefly to maximize overlap if callers fail to serialize before calling `send`.
        tokio::time::sleep(Duration::from_millis(25)).await;
        let mut guard = self.state.lock().unwrap();
        guard.2 += 1;
        let (expected_refresh, generation, _) = &mut *guard;
        let submitted_matches = body.contains(expected_refresh.as_str());
        if !submitted_matches {
            let err_json = serde_json::json!({
                "error": "invalid_grant",
                "error_description": "refresh token has already been used"
            });
            return Ok(OAuthHttpResponse {
                status: 400,
                headers: BTreeMap::from([(
                    "content-type".to_owned(),
                    "application/json".to_owned(),
                )]),
                body: ZeroizingBytes::new(err_json.to_string().into_bytes()),
            });
        }
        let gen = *generation;
        *generation += 1;
        let next_refresh = format!("single-use-refresh-gen-{gen}");
        *expected_refresh = next_refresh.clone();
        let ok_json = serde_json::json!({
            "access_token": format!("fresh-access-token-gen-{gen}-000000"),
            "refresh_token": next_refresh,
            "expires_in": 3600
        });
        Ok(OAuthHttpResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]),
            body: ZeroizingBytes::new(ok_json.to_string().into_bytes()),
        })
    }
}

#[tokio::test]
async fn concurrent_sessions_serialize_single_use_oauth_refresh_with_file_lock() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("http://{addr}/v1/messages");

    let server = tokio::spawn(async move {
        let mut seen = Vec::new();
        for _ in 0..3 {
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
            let raw = String::from_utf8_lossy(&buf);
            let auth = raw
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or("")
                .trim()
                .to_owned();
            seen.push(auth);
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            socket.write_all(resp.as_bytes()).await.unwrap();
        }
        seen
    });

    let dir = temp_dir("single-use-lock");
    let ws = dir.join("workspace");
    let data = dir.join("data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&data).unwrap();

    let store = open_credential_store(&data, Some(&ws)).unwrap();
    let initial = OAuthTokenSecret::new(SecretString::new("expired-access-000000").unwrap())
        .with_refresh_token(SecretString::new("single-use-refresh-gen-0").unwrap())
        .with_expires_at_unix_ms(1);
    let meta = store
        .upsert_credential(
            &ProviderId::anthropic(),
            &CredentialSecret::oauth(initial),
            false,
        )
        .unwrap();
    drop(store);

    let transport = Arc::new(SingleUseRefreshTransport::new("single-use-refresh-gen-0"));
    let origin = canonical_origin(&Url::parse(&endpoint).unwrap()).unwrap();
    let make_spec = || {
        BrokerRegistrationSpec::bearer("oms/provider-anthropic", vec![origin.clone()])
            .with_allowed_path_prefixes(vec!["/v1/messages".to_owned()])
            .with_allowed_methods(vec!["POST".to_owned()])
            .with_max_redirect_policy(RedirectPolicy::DenyAll)
            .with_oauth_header("authorization", Some("Bearer "))
    };

    // 1. Startup race: 3 independent sessions open separate stores & coordinators concurrently.
    let mut startup_futs = Vec::new();
    let mut epochs_list = Vec::new();
    for idx in 1..=3_u64 {
        let epochs = LiveEpochFence::initial();
        let scoped = Arc::new(ScopedHttpCredentialBroker::new(epochs.clone()).unwrap());
        epochs_list.push(epochs);
        let data_c = data.clone();
        let ws_c = ws.clone();
        let spec = make_spec();
        let transport_c = Arc::clone(&transport) as Arc<dyn OAuthHttpTransport>;
        startup_futs.push(tokio::spawn(async move {
            select_and_register_for_provider_id_with_transport(
                &data_c,
                Some(&ws_c),
                &ProviderId::anthropic(),
                SessionId::new(idx),
                "claude-sonnet-4-6",
                spec,
                scoped,
                Some(transport_c),
            )
            .await
            .unwrap()
            .expect("expected registered credential")
        }));
    }
    let mut sessions = Vec::new();
    for handle in startup_futs {
        sessions.push(handle.await.unwrap());
    }
    assert_eq!(
        transport.request_count(),
        1,
        "all 3 concurrent sessions must serialize into a single startup refresh exchange"
    );

    // 2. Mid-session race: expire the stored token and fire all 3 sessions concurrently.
    let store2 = open_credential_store(&data, Some(&ws)).unwrap();
    let expiring =
        OAuthTokenSecret::new(SecretString::new("fresh-access-token-gen-1-000000").unwrap())
            .with_refresh_token(SecretString::new("single-use-refresh-gen-1").unwrap())
            .with_expires_at_unix_ms(1);
    store2
        .update_credential_secret(meta.id, &CredentialSecret::oauth(expiring))
        .unwrap();
    drop(store2);

    let mut req_futs = Vec::new();
    for (registered, epochs) in sessions.into_iter().zip(epochs_list.into_iter()) {
        let endpoint_c = endpoint.clone();
        req_futs.push(tokio::spawn(async move {
            let current = epochs.current();
            let req = HttpBrokerRequest {
                method: "POST".to_owned(),
                url: endpoint_c,
                headers: BTreeMap::new(),
                body: Vec::new(),
                secret_handle: Some(registered.handle.secret_handle.clone()),
                credential_header: Some("authorization".to_owned()),
                credential_prefix: Some("Bearer ".to_owned()),
                credential_scope: Some(CredentialScope {
                    provider_instance: "oms/provider-anthropic".to_owned(),
                    account: registered.handle.account_affinity.clone(),
                }),
                redirect_policy: RedirectPolicy::DenyAll,
                timeout_ms: 5_000,
                lease_epoch: current.lease_epoch,
                policy_epoch: current.policy_epoch,
                capability_epoch: current.capability_epoch,
            };
            let resp = registered.broker.execute_http(req).await.unwrap();
            assert_eq!(resp.status, 200);
            drop(registered);
        }));
    }
    for fut in req_futs {
        fut.await.unwrap();
    }

    assert_eq!(
        transport.request_count(),
        2,
        "all 3 concurrent mid-session calls must serialize into a single refresh exchange"
    );
    let headers = server.await.unwrap();
    assert_eq!(headers.len(), 3);
    for header in headers {
        assert!(
            header.contains("fresh-access-token-gen-2-000000"),
            "every concurrent session must send the newly rotated token: {header}"
        );
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn proactive_oauth_refresh_503_keeps_using_unexpired_token_while_revoked_grant_fails() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("http://{addr}/v1/messages");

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
        let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        socket.write_all(resp.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    });

    let dir = temp_dir("proactive-503");
    let ws = dir.join("workspace");
    let data = dir.join("data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&data).unwrap();

    // Expire 2 minutes from now: inside Anthropic's 5-minute proactive refresh window, yet valid.
    let now_ms = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let valid_token = "tok-still-valid-proactive-window-999999";
    let store = open_credential_store(&data, Some(&ws)).unwrap();
    let oauth = OAuthTokenSecret::new(SecretString::new(valid_token).unwrap())
        .with_refresh_token(SecretString::new("refresh-tok-503").unwrap())
        .with_expires_at_unix_ms(now_ms.saturating_add(120_000));
    store
        .upsert_credential(
            &ProviderId::anthropic(),
            &CredentialSecret::oauth(oauth),
            false,
        )
        .unwrap();
    drop(store);

    let mock_oauth = Arc::new(MockOAuthTransport::new(vec![
        // 1. Startup proactive refresh gets transient 503 -> must keep using still-valid token.
        OAuthHttpResponse {
            status: 503,
            headers: BTreeMap::new(),
            body: ZeroizingBytes::new(b"service unavailable".to_vec()),
        },
        // 2. Mid-session proactive refresh also gets 503 -> must still complete request.
        OAuthHttpResponse {
            status: 503,
            headers: BTreeMap::new(),
            body: ZeroizingBytes::new(b"service unavailable".to_vec()),
        },
        // 3. Revoked grant (`invalid_grant`) MUST fail closed even before expiry.
        OAuthHttpResponse {
            status: 400,
            headers: BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]),
            body: ZeroizingBytes::new(
                serde_json::json!({
                    "error": "invalid_grant",
                    "error_description": "token revoked"
                })
                .to_string()
                .into_bytes(),
            ),
        },
    ]));

    let epochs = LiveEpochFence::initial();
    let scoped = Arc::new(ScopedHttpCredentialBroker::new(epochs.clone()).unwrap());
    let origin = canonical_origin(&Url::parse(&endpoint).unwrap()).unwrap();
    let spec = BrokerRegistrationSpec::bearer("oms/provider-anthropic", vec![origin])
        .with_allowed_path_prefixes(vec!["/v1/messages".to_owned()])
        .with_allowed_methods(vec!["POST".to_owned()])
        .with_max_redirect_policy(RedirectPolicy::DenyAll)
        .with_oauth_header("authorization", Some("Bearer "));

    let registered = select_and_register_for_provider_id_with_transport(
        &data,
        Some(&ws),
        &ProviderId::anthropic(),
        SessionId::new(11),
        "claude-sonnet-4-6",
        spec,
        scoped,
        Some(mock_oauth.clone()),
    )
    .await
    .unwrap()
    .expect("transient 503 must not block startup while token is still valid");

    let current = epochs.current();
    let make_req = || HttpBrokerRequest {
        method: "POST".to_owned(),
        url: endpoint.clone(),
        headers: BTreeMap::new(),
        body: Vec::new(),
        secret_handle: Some(registered.handle.secret_handle.clone()),
        credential_header: Some("authorization".to_owned()),
        credential_prefix: Some("Bearer ".to_owned()),
        credential_scope: Some(CredentialScope {
            provider_instance: "oms/provider-anthropic".to_owned(),
            account: registered.handle.account_affinity.clone(),
        }),
        redirect_policy: RedirectPolicy::DenyAll,
        timeout_ms: 5_000,
        lease_epoch: current.lease_epoch,
        policy_epoch: current.policy_epoch,
        capability_epoch: current.capability_epoch,
    };

    let resp = registered.broker.execute_http(make_req()).await.unwrap();
    assert_eq!(resp.status, 200);
    let wire = server.await.unwrap();
    assert!(
        wire.contains(valid_token),
        "expected still-valid token on wire:\n{wire}"
    );

    // Third call hits `invalid_grant` -> MUST fail closed!
    let err = registered
        .broker
        .execute_http(make_req())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("invalid_grant") || err.to_string().contains("revoked"),
        "revoked grant must fail closed: {err}"
    );

    drop(registered);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn oauth_broker_execute_http_pinned_forwards_and_refreshes_token() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("http://{addr}/v1/messages");

    let server = tokio::spawn(async move {
        let mut seen_auth_headers = Vec::new();
        for _ in 0..2 {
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
            let raw = String::from_utf8_lossy(&buf);
            let auth_line = raw
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or("")
                .trim()
                .to_owned();
            seen_auth_headers.push(auth_line);
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            socket.write_all(resp.as_bytes()).await.unwrap();
        }
        seen_auth_headers
    });

    let dir = temp_dir("oauth-refresh-pinned");
    let ws = dir.join("workspace");
    let data = dir.join("data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&data).unwrap();

    let initial_token = "tok-pinned-initial-1111111111";
    let refreshed_token = "tok-pinned-fresh-2222222222";
    let future_ms = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        + 3_600_000;

    let store = open_credential_store(&data, Some(&ws)).unwrap();
    let initial_oauth = OAuthTokenSecret::new(SecretString::new(initial_token).unwrap())
        .with_refresh_token(SecretString::new("refresh-pinned-1").unwrap())
        .with_expires_at_unix_ms(future_ms);
    let meta = store
        .upsert_credential(
            &ProviderId::anthropic(),
            &CredentialSecret::oauth(initial_oauth),
            false,
        )
        .unwrap();
    drop(store);

    let mock_oauth = Arc::new(MockOAuthTransport::new(vec![MockOAuthTransport::json_ok(
        &serde_json::json!({
            "access_token": refreshed_token,
            "refresh_token": "refresh-pinned-2",
            "expires_in": 3600
        }),
    )]));

    let epochs = LiveEpochFence::initial();
    let scoped = Arc::new(ScopedHttpCredentialBroker::new(epochs.clone()).unwrap());
    let origin = canonical_origin(&Url::parse(&endpoint).unwrap()).unwrap();
    let spec = BrokerRegistrationSpec::bearer("oms/provider-anthropic", vec![origin])
        .with_allowed_path_prefixes(vec!["/v1/messages".to_owned()])
        .with_allowed_methods(vec!["POST".to_owned()])
        .with_max_redirect_policy(RedirectPolicy::DenyAll)
        .with_oauth_header("authorization", Some("Bearer "));

    let registered = select_and_register_for_provider_id_with_transport(
        &data,
        Some(&ws),
        &ProviderId::anthropic(),
        SessionId::new(12),
        "claude-sonnet-4-6",
        spec,
        scoped,
        Some(mock_oauth.clone()),
    )
    .await
    .unwrap()
    .expect("expected OAuth credential");

    let current = epochs.current();
    let make_req = || HttpBrokerRequest {
        method: "POST".to_owned(),
        url: endpoint.clone(),
        headers: BTreeMap::new(),
        body: Vec::new(),
        secret_handle: Some(registered.handle.secret_handle.clone()),
        credential_header: Some("authorization".to_owned()),
        credential_prefix: Some("Bearer ".to_owned()),
        credential_scope: Some(CredentialScope {
            provider_instance: "oms/provider-anthropic".to_owned(),
            account: registered.handle.account_affinity.clone(),
        }),
        redirect_policy: RedirectPolicy::DenyAll,
        timeout_ms: 5_000,
        lease_epoch: current.lease_epoch,
        policy_epoch: current.policy_epoch,
        capability_epoch: current.capability_epoch,
    };

    let resp1 = registered
        .broker
        .execute_http_pinned(make_req(), &[addr])
        .await
        .unwrap();
    assert_eq!(resp1.status, 200);

    // Expire the stored token and confirm execute_http_pinned rotates it transparently.
    let store2 = open_credential_store(&data, Some(&ws)).unwrap();
    let expiring_oauth = OAuthTokenSecret::new(SecretString::new(initial_token).unwrap())
        .with_refresh_token(SecretString::new("refresh-pinned-1").unwrap())
        .with_expires_at_unix_ms(1);
    store2
        .update_credential_secret(meta.id, &CredentialSecret::oauth(expiring_oauth))
        .unwrap();
    drop(store2);

    let resp2 = registered
        .broker
        .execute_http_pinned(make_req(), &[addr])
        .await
        .unwrap();
    assert_eq!(resp2.status, 200);

    let headers = server.await.unwrap();
    assert_eq!(headers.len(), 2);
    assert!(headers[0].contains(initial_token), "{:?}", headers[0]);
    assert!(headers[1].contains(refreshed_token), "{:?}", headers[1]);
    assert_eq!(mock_oauth.seen_urls.lock().unwrap().len(), 1);

    drop(registered);
    fs::remove_dir_all(&dir).unwrap();
}
