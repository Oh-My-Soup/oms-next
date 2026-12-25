//! `OpenAI` provider behind a scoped credential broker.

use std::{path::Path, sync::Arc};

#[cfg(feature = "auth")]
use oms_auth::{
    BrokerRegistrationSpec, BrokeredCredentialHandle, ProviderId, StoredCredentialMeta,
};
use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_model_catalog::LoadedLiveModelProfile;
use oms_provider_openai::{
    AnyOpenAiProvider, ChatCompletionsCompat, CodexResponsesConfig, CodexResponsesProvider,
    OpenAiApiKind, OpenAiChatCompletionsConfig, OpenAiChatCompletionsProvider,
    OpenAiResponsesConfig, OpenAiResponsesProvider, PROVIDER_MODULE_ID,
};
#[cfg(feature = "auth")]
use oms_provider_openai::{
    ChatGptAccountId, DEFAULT_CODEX_RESPONSES_ENDPOINT, DEFAULT_OPENAI_RESPONSES_ENDPOINT,
    is_official_codex_endpoint, resolve_codex_compact_endpoint, resolve_codex_responses_endpoint,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::{ContributionResolver, EpochProvider, HttpCredentialBroker};
use oms_security_runtime::LiveEpochFence;
#[cfg(feature = "auth")]
use oms_security_runtime::canonical_origin;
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

/// Build a strict [`BrokerRegistrationSpec`] targeting the official `OpenAI` Codex backend
/// (`https://chatgpt.com/backend-api/codex/responses` and `/compact`), refusing any non-official
/// host fail-closed so `ChatGPT` OAuth bearer tokens can never be redirected or exfiltrated (`R19`).
#[cfg(feature = "auth")]
fn codex_broker_registration_spec(base_or_endpoint_url: &str) -> OmsResult<BrokerRegistrationSpec> {
    let responses_url = resolve_codex_responses_endpoint(base_or_endpoint_url);
    if !is_official_codex_endpoint(&responses_url) {
        return Err(format!(
            "refusing to bind `openai-codex` OAuth credentials to non-official endpoint `{}` (expected `https://chatgpt.com/backend-api/...`)",
            hide_url_secrets(&responses_url)
        ));
    }
    let compact_url = resolve_codex_compact_endpoint(&responses_url);
    if !is_official_codex_endpoint(&compact_url) {
        return Err(format!(
            "refusing to bind `openai-codex` OAuth credentials to non-official compact endpoint `{}`",
            hide_url_secrets(&compact_url)
        ));
    }

    let parsed_responses = Url::parse(&responses_url)
        .map_err(|error| format!("invalid Codex endpoint URL: {error}"))?;
    let parsed_compact = Url::parse(&compact_url)
        .map_err(|error| format!("invalid Codex compact endpoint URL: {error}"))?;
    let origin = canonical_origin(&parsed_responses)
        .map_err(|error| format!("invalid Codex endpoint origin: {error}"))?;

    let mut prefixes = vec![parsed_responses.path().to_owned()];
    let compact_path = parsed_compact.path().to_owned();
    if !prefixes.contains(&compact_path) {
        prefixes.push(compact_path);
    }

    Ok(
        BrokerRegistrationSpec::bearer(PROVIDER_MODULE_ID, vec![origin])
            .with_allowed_path_prefixes(prefixes)
            .with_allowed_methods(vec!["POST".to_owned()])
            .with_max_redirect_policy(RedirectPolicy::DenyAll),
    )
}

/// Construct a validated [`CodexResponsesConfig`] from an opaque `oms-auth`
/// [`BrokeredCredentialHandle`] and optional [`StoredCredentialMeta`].
#[cfg(feature = "auth")]
fn codex_config_from_brokered_handle(
    model: String,
    handle: &BrokeredCredentialHandle,
    meta: Option<&StoredCredentialMeta>,
) -> OmsResult<CodexResponsesConfig> {
    if handle.provider != ProviderId::openai_codex() {
        return Err(format!(
            "Codex provider requires `openai-codex` credential handle, got `{}`",
            handle.provider
        ));
    }
    if handle.provider_instance != PROVIDER_MODULE_ID {
        return Err(format!(
            "Codex credential handle provider_instance `{}` does not match `{PROVIDER_MODULE_ID}`",
            handle.provider_instance
        ));
    }
    if !handle
        .credential_header
        .eq_ignore_ascii_case("authorization")
    {
        return Err(format!(
            "Codex credential handle must bind `authorization` header, got `{}`",
            handle.credential_header
        ));
    }
    if handle.credential_prefix.as_deref() != Some("Bearer ") {
        return Err(
            "Codex credential handle must bind `Bearer ` prefix on `authorization` header"
                .to_owned(),
        );
    }

    let mut cfg = CodexResponsesConfig::new(
        model,
        handle.account_affinity.clone(),
        handle.secret_handle.clone(),
    );

    if let Some(stored) = meta {
        if stored.id != handle.credential_id
            || stored.provider != handle.provider
            || stored.account_affinity != handle.account_affinity
            || stored.identity_key != handle.identity_key
        {
            return Err(
                "Codex credential metadata does not match brokered handle identity".to_owned(),
            );
        }
        if let Some(account_id) = stored.account_id.as_deref() {
            let chatgpt_id = ChatGptAccountId::new(account_id)
                .map_err(|error| format!("invalid Codex account_id: {error}"))?;
            cfg = cfg.with_chatgpt_account_id(chatgpt_id);
        }
    }

    cfg.validate()
        .map_err(|error| format!("invalid Codex configuration: {error}"))?;
    Ok(cfg)
}

/// Build the provider of `catalog_model`, with the key that was loaded with it. Without one,
/// `spec` is a model of `OpenAI` itself.
#[cfg_attr(
    not(feature = "auth"),
    expect(
        clippy::unused_async,
        reason = "only awaits OAuth token refresh when the auth feature is enabled"
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "provider constructor binds spec, epochs, store, session, paths, instructions, hook, and catalog once"
)]
pub(super) async fn build_openai_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    exposed_workspace: Option<&Path>,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
    catalog_model: Option<LoadedLiveModelProfile>,
) -> OmsResult<BuiltProvider> {
    let epoch_provider: Arc<dyn EpochProvider> = Arc::new(epochs.clone());

    if let Some(mut loaded) = catalog_model {
        let desired_url = loaded.profile.api_kind.resolve_endpoint(&spec.endpoint_url);
        if !desired_url.is_empty() && desired_url != loaded.profile.endpoint_url {
            loaded.retarget_endpoint(&desired_url).map_err(|error| {
                format!(
                    "failed to use endpoint `{}`: {error}",
                    hide_url_secrets(&desired_url)
                )
            })?;
        }

        // Propagate any runtime/CLI thinking_effort override into the catalog profile.
        if !spec.thinking_effort.trim().is_empty() {
            spec.thinking_effort
                .trim()
                .clone_into(&mut loaded.profile.thinking_effort);
        }

        let capabilities = provider_capabilities(
            &loaded.profile.endpoint_url,
            Some(&loaded.profile.secret_handle),
        )?;
        let broker: Arc<dyn HttpCredentialBroker> = Arc::clone(&loaded.http_broker) as _;
        let redactor = loaded.redactor.clone();
        let replay_store = session_replay_store(&store, session_id, &redactor);
        let image_resolver = session_image_resolver(&store, session_id);
        let contributions: Arc<dyn ContributionResolver> = Arc::new(
            SqliteContributionResolver::new(store, session_id, Some(redactor.clone())),
        );
        let any_provider = match loaded.profile.api_kind {
            OpenAiApiKind::ChatCompletions => {
                let mut cfg = loaded
                    .profile
                    .to_chat_completions_config()
                    .map_err(|error| {
                        format!("invalid OpenAI Chat Completions catalog config: {error}")
                    })?;
                cfg.instructions_override = system_instructions;
                if spec.thinking_effort.eq_ignore_ascii_case("off")
                    || spec.thinking_effort.eq_ignore_ascii_case("none")
                {
                    cfg.reasoning_effort = None;
                }
                let mut provider = OpenAiChatCompletionsProvider::new(cfg, broker)
                    .map_err(|error| {
                        format!("failed to construct OpenAiChatCompletionsProvider: {error}")
                    })?
                    .with_epoch_provider(epoch_provider)
                    .with_replay_store(replay_store)
                    .with_contribution_resolver(contributions)
                    .with_image_resolver(image_resolver);
                if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
                    provider = provider.with_thinking_callback(cb);
                }
                AnyOpenAiProvider::ChatCompletions(provider)
            }
            OpenAiApiKind::Responses => {
                let mut cfg = loaded
                    .profile
                    .to_responses_config()
                    .map_err(|error| format!("invalid OpenAI Responses catalog config: {error}"))?;
                cfg.instructions_override = system_instructions;
                let provider = OpenAiResponsesProvider::new(cfg, broker)
                    .map_err(|error| {
                        format!("failed to construct OpenAiResponsesProvider: {error}")
                    })?
                    .with_epoch_provider(epoch_provider)
                    .with_replay_store(replay_store)
                    .with_contribution_resolver(contributions)
                    .with_image_resolver(image_resolver);
                AnyOpenAiProvider::Responses(provider)
            }
            OpenAiApiKind::CodexResponses => {
                let affinity = loaded.profile.account_affinity().map_err(|error| {
                    format!("invalid OpenAI Codex catalog account affinity: {error}")
                })?;
                let mut cfg = CodexResponsesConfig::with_endpoint(
                    loaded.profile.endpoint_url.clone(),
                    loaded.profile.model_id.clone(),
                    affinity,
                    loaded.profile.secret_handle.clone(),
                )
                .with_redirect_policy(RedirectPolicy::DenyAll);
                cfg.instructions_override = system_instructions;
                if !loaded.profile.thinking_effort.trim().is_empty()
                    && !spec.thinking_effort.eq_ignore_ascii_case("off")
                    && !spec.thinking_effort.eq_ignore_ascii_case("none")
                {
                    cfg.reasoning_effort = Some(loaded.profile.thinking_effort.trim().to_owned());
                }
                let provider = CodexResponsesProvider::new(cfg, broker)
                    .map_err(|error| {
                        format!("failed to construct CodexResponsesProvider: {error}")
                    })?
                    .with_epoch_provider(epoch_provider)
                    .with_replay_store(replay_store)
                    .with_contribution_resolver(contributions)
                    .with_image_resolver(image_resolver);
                AnyOpenAiProvider::CodexResponses(provider)
            }
        };

        return Ok(BuiltProvider {
            spec: spec.clone(),
            provider: any_provider.into_arc_provider(),
            redactor,
            capabilities,
        });
    }

    // Direct `OPENAI_API_KEY` or `oms-auth` (`openai` / `openai-codex`) mode.
    let api_kind =
        OpenAiApiKind::from_endpoint(&spec.endpoint_url).unwrap_or(OpenAiApiKind::Responses);
    let resolved_endpoint = api_kind.resolve_endpoint(&spec.endpoint_url);
    let parsed = Url::parse(&resolved_endpoint).map_err(|error| {
        format!(
            "invalid OpenAI endpoint URL `{}`: {error}",
            hide_url_secrets(&resolved_endpoint)
        )
    })?;
    let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
        vec![parsed.path().to_owned()]
    } else {
        Vec::new()
    };

    // Codex Responses targets the ChatGPT backend and uses ONLY stored `openai-codex` OAuth
    // credentials — never an `OPENAI_API_KEY` from the environment.
    if api_kind == OpenAiApiKind::CodexResponses {
        #[cfg(feature = "auth")]
        {
            if let Some(built) = build_codex_provider_from_auth(
                spec,
                epochs,
                store,
                session_id,
                data_dir,
                exposed_workspace,
                system_instructions,
                &resolved_endpoint,
            )
            .await?
            {
                return Ok(built);
            }
            return Err(
                "missing credentials for OpenAI Codex endpoint: authenticate with `oms-next auth login openai-codex` (Codex Responses uses stored OAuth login rather than OPENAI_API_KEY)"
                    .to_owned(),
            );
        }
        #[cfg(not(feature = "auth"))]
        {
            let _ = (data_dir, exposed_workspace, allowed_paths);
            return Err(
                "OpenAI Codex Responses endpoint requires the `auth` module and a stored `openai-codex` OAuth login"
                    .to_owned(),
            );
        }
    }

    let (redactor, secret_handle, affinity, broker): (
        _,
        SecretHandleId,
        _,
        Arc<dyn HttpCredentialBroker>,
    ) = if let Ok((_, api_key)) = require_first_env(&["OPENAI_API_KEY"], "openai") {
        let redactor = build_redactor_for_secrets(&[("openai_api_key", &api_key)])?;
        let secret_handle = SecretHandleId::new("openai-api-key")
            .map_err(|error| format!("invalid secret handle: {error}"))?;
        let affinity = build_key_affinity("oms-next-openai", &api_key)?;
        let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
            epochs,
            &redactor,
            Some(HttpSecret {
                handle: secret_handle.clone(),
                value: api_key,
                target_url: &resolved_endpoint,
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
            if let Some(registered) = crate::auth::select_and_register_provider_credential(
                crate::auth::BrokeredAuthRequest {
                    data_dir,
                    workspace: exposed_workspace,
                    kind: super::ProviderKind::OpenAi,
                    session_id,
                    model_id: &spec.model_id,
                    endpoint_url: &resolved_endpoint,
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
            {
                let handle = registered.handle;
                (
                    redactor,
                    handle.secret_handle,
                    handle.account_affinity,
                    registered.broker,
                )
            } else {
                let trimmed_ep = spec.endpoint_url.trim().trim_end_matches('/');
                let codex_endpoint = if trimmed_ep == DEFAULT_OPENAI_RESPONSES_ENDPOINT {
                    DEFAULT_CODEX_RESPONSES_ENDPOINT.to_owned()
                } else {
                    resolve_codex_responses_endpoint(&spec.endpoint_url)
                };
                if let Some(built) = build_codex_provider_from_auth(
                    spec,
                    epochs,
                    store,
                    session_id,
                    data_dir,
                    exposed_workspace,
                    system_instructions,
                    &codex_endpoint,
                )
                .await?
                {
                    return Ok(built);
                }
                return Err(
                    "missing credentials for `openai` provider: set OPENAI_API_KEY (or authenticate with `oms-next auth login openai-codex` / `oms-next auth add openai`)"
                        .to_owned(),
                );
            }
        }
        #[cfg(not(feature = "auth"))]
        {
            let _ = (data_dir, exposed_workspace, allowed_paths);
            return Err("missing credentials for `openai` provider: set OPENAI_API_KEY".to_owned());
        }
    };

    let replay_store = session_replay_store(&store, session_id, &redactor);
    let image_resolver = session_image_resolver(&store, session_id);
    let contributions: Arc<dyn ContributionResolver> = Arc::new(SqliteContributionResolver::new(
        store,
        session_id,
        Some(redactor.clone()),
    ));
    let capabilities = provider_capabilities(&resolved_endpoint, Some(&secret_handle))?;

    let any_provider = match api_kind {
        OpenAiApiKind::CodexResponses => {
            return Err(
                "OpenAI Codex Responses endpoint requires a stored `openai-codex` OAuth login"
                    .to_owned(),
            );
        }
        OpenAiApiKind::ChatCompletions => {
            let mut cfg = OpenAiChatCompletionsConfig::new(
                resolved_endpoint,
                spec.model_id.clone(),
                affinity,
                secret_handle,
            )
            .with_compat(ChatCompletionsCompat::default())
            .with_redirect_policy(RedirectPolicy::DenyAll);
            if let Some(sys) = system_instructions {
                cfg = cfg.with_instructions_override(sys);
            }
            if !spec.thinking_effort.eq_ignore_ascii_case("off")
                && !spec.thinking_effort.trim().is_empty()
            {
                cfg = cfg.with_reasoning_effort(spec.thinking_effort.clone());
            }
            let mut provider = OpenAiChatCompletionsProvider::new(cfg, broker)
                .map_err(|error| {
                    format!("failed to construct OpenAiChatCompletionsProvider: {error}")
                })?
                .with_epoch_provider(epoch_provider)
                .with_replay_store(replay_store)
                .with_contribution_resolver(contributions)
                .with_image_resolver(image_resolver);
            if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
                provider = provider.with_thinking_callback(cb);
            }
            AnyOpenAiProvider::ChatCompletions(provider)
        }
        OpenAiApiKind::Responses => {
            let mut cfg = OpenAiResponsesConfig::new(
                resolved_endpoint,
                spec.model_id.clone(),
                affinity,
                secret_handle,
            )
            .with_redirect_policy(RedirectPolicy::DenyAll);
            if let Some(sys) = system_instructions {
                cfg = cfg.with_instructions_override(sys);
            }
            if !spec.thinking_effort.eq_ignore_ascii_case("off")
                && !spec.thinking_effort.eq_ignore_ascii_case("none")
                && !spec.thinking_effort.trim().is_empty()
            {
                cfg = cfg.with_reasoning_effort(spec.thinking_effort.trim());
            }
            let provider = OpenAiResponsesProvider::new(cfg, broker)
                .map_err(|error| format!("failed to construct OpenAiResponsesProvider: {error}"))?
                .with_epoch_provider(epoch_provider)
                .with_replay_store(replay_store)
                .with_contribution_resolver(contributions)
                .with_image_resolver(image_resolver);
            AnyOpenAiProvider::Responses(provider)
        }
    };

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: any_provider.into_arc_provider(),
        redactor,
        capabilities,
    })
}

#[cfg(feature = "auth")]
#[expect(
    clippy::too_many_arguments,
    reason = "Codex auth builder binds spec, epochs, store, session, paths, instructions, and endpoint once"
)]
async fn build_codex_provider_from_auth(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    exposed_workspace: Option<&Path>,
    system_instructions: Option<String>,
    codex_endpoint: &str,
) -> OmsResult<Option<BuiltProvider>> {
    // Check whether an `openai-codex` credential exists BEFORE validating `codex_endpoint`, so a
    // user targeting a local `OPENAI_BASE_URL` without a key sees a missing-key error rather than
    // a Codex-endpoint refusal.
    let Some(existing) = crate::auth::open_existing_credential_store(data_dir, exposed_workspace)?
    else {
        return Ok(None);
    };
    let has_codex = !existing
        .list_metadata(Some(&ProviderId::openai_codex()))
        .map_err(|error| {
            format!("failed querying `openai-codex` credentials in agent.db: {error}")
        })?
        .is_empty();
    drop(existing);
    if !has_codex {
        return Ok(None);
    }

    let redactor = build_redactor_for_secrets(&[])?;
    let scoped = build_http_broker(epochs.clone(), &redactor, None)?;
    let broker_spec = codex_broker_registration_spec(codex_endpoint)?;

    let Some(registered) = crate::auth::select_and_register_for_provider_id(
        data_dir,
        exposed_workspace,
        &ProviderId::openai_codex(),
        session_id,
        &spec.model_id,
        broker_spec,
        scoped,
    )
    .await?
    else {
        return Ok(None);
    };

    let mut cfg = codex_config_from_brokered_handle(
        spec.model_id.clone(),
        &registered.handle,
        Some(&registered.meta),
    )?
    .with_redirect_policy(RedirectPolicy::DenyAll);
    codex_endpoint.clone_into(&mut cfg.endpoint_url);
    cfg.instructions_override = system_instructions;
    if !spec.thinking_effort.eq_ignore_ascii_case("off")
        && !spec.thinking_effort.eq_ignore_ascii_case("none")
        && !spec.thinking_effort.trim().is_empty()
    {
        cfg.reasoning_effort = Some(spec.thinking_effort.trim().to_owned());
    }
    cfg.validate()
        .map_err(|error| format!("invalid Codex configuration: {error}"))?;

    let capabilities =
        provider_capabilities(codex_endpoint, Some(&registered.handle.secret_handle))?;
    let epoch_provider: Arc<dyn EpochProvider> = Arc::new(epochs);
    let replay_store = session_replay_store(&store, session_id, &redactor);
    let image_resolver = session_image_resolver(&store, session_id);
    let contributions: Arc<dyn ContributionResolver> = Arc::new(SqliteContributionResolver::new(
        store,
        session_id,
        Some(redactor.clone()),
    ));
    let provider = CodexResponsesProvider::new(cfg, registered.broker)
        .map_err(|error| format!("failed to construct CodexResponsesProvider: {error}"))?
        .with_epoch_provider(epoch_provider)
        .with_replay_store(replay_store)
        .with_contribution_resolver(contributions)
        .with_image_resolver(image_resolver);

    let mut resolved_spec = spec.clone();
    codex_endpoint.clone_into(&mut resolved_spec.endpoint_url);

    Ok(Some(BuiltProvider {
        spec: resolved_spec,
        provider: AnyOpenAiProvider::CodexResponses(provider).into_arc_provider(),
        redactor,
        capabilities,
    }))
}

#[cfg(feature = "auth")]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_broker_registration_spec_rejects_unofficial_hosts_and_accepts_chatgpt_backend() {
        let valid = codex_broker_registration_spec(DEFAULT_CODEX_RESPONSES_ENDPOINT).unwrap();
        assert_eq!(valid.allowed_origins, vec!["https://chatgpt.com:443"]);
        assert_eq!(
            valid.allowed_path_prefixes,
            vec![
                "/backend-api/codex/responses",
                "/backend-api/codex/responses/compact"
            ]
        );
        assert_eq!(valid.allowed_methods, vec!["POST"]);

        for bad in [
            "https://evil.example/backend-api/codex/responses",
            "https://chatgpt.com.evil.example/backend-api/codex/responses",
            "http://chatgpt.com/backend-api/codex/responses",
            "https://chatgpt.com/backend-api-evil/codex/responses",
            "https://chatgpt.com/backend-api/../other/codex/responses",
        ] {
            let err = codex_broker_registration_spec(bad).unwrap_err();
            assert!(
                err.contains("non-official"),
                "expected rejection for {bad}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn codex_brokered_handle_sends_bearer_and_chatgpt_account_id_with_redaction() {
        use oms_contracts::{
            AttemptId, AuthorizationDomain, BranchId, CanonicalMessage, ContentBlock,
            ContentDigest, MessageRole, ProviderRequestPlan, RunId, TurnId,
        };
        use oms_sdk::Provider as _;
        use tokio::{
            io::{AsyncReadExt as _, AsyncWriteExt as _},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}/backend-api/codex/responses");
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
            let resp =
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            socket.write_all(resp.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        });

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-codex-broker-{}-{nanos}",
            std::process::id()
        ));
        let ws = dir.join("workspace");
        let data = dir.join("data");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&data).unwrap();

        let raw_token = "eyJhbGciOiJSUzI1NiJ9.codex-wire-secret-88990011.sig";
        let auth_store = crate::auth::open_credential_store(&data, Some(&ws)).unwrap();
        let secret = oms_auth::CredentialSecret::oauth(
            oms_auth::OAuthTokenSecret::new(oms_auth::SecretString::new(raw_token).unwrap())
                .with_account_id("acct-codex-wire-42"),
        );
        auth_store
            .upsert_credential(&ProviderId::openai_codex(), &secret, false)
            .unwrap();
        drop(auth_store);

        let epochs = LiveEpochFence::initial();
        let redactor = build_redactor_for_secrets(&[]).unwrap();
        let scoped = build_http_broker(epochs.clone(), &redactor, None).unwrap();
        let origin = canonical_origin(&Url::parse(&endpoint).unwrap()).unwrap();
        let loopback_spec = BrokerRegistrationSpec::bearer(PROVIDER_MODULE_ID, vec![origin])
            .with_allowed_path_prefixes(vec!["/backend-api/codex/responses".to_owned()])
            .with_allowed_methods(vec!["POST".to_owned()])
            .with_max_redirect_policy(RedirectPolicy::DenyAll);

        let registered = crate::auth::select_and_register_for_provider_id(
            &data,
            Some(&ws),
            &ProviderId::openai_codex(),
            SessionId::new(42),
            "gpt-5-codex",
            loopback_spec,
            scoped,
        )
        .await
        .unwrap()
        .expect("expected codex credential");

        let mut cfg = codex_config_from_brokered_handle(
            "gpt-5-codex".to_owned(),
            &registered.handle,
            Some(&registered.meta),
        )
        .unwrap()
        .with_redirect_policy(RedirectPolicy::DenyAll);
        cfg.endpoint_url = endpoint;

        let provider = CodexResponsesProvider::new(cfg, registered.broker)
            .unwrap()
            .with_epoch_provider(Arc::new(epochs));
        let plan = ProviderRequestPlan {
            session_id: SessionId::new(42),
            branch_id: BranchId::initial(),
            run_id: RunId::initial(),
            turn_id: TurnId::initial(),
            attempt_id: AttemptId::initial(),
            model: "gpt-5-codex".to_owned(),
            messages: vec![CanonicalMessage {
                entry_id: 1,
                parent_entry_id: None,
                turn_id: TurnId::initial(),
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "hello codex".to_owned(),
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
            plan_digest: ContentDigest::sha256_of(b"codex-plan"),
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let _outcome = provider.stream_turn(plan, tx).await;

        let wire = server.await.unwrap();
        let wire_lower = wire.to_ascii_lowercase();
        assert!(
            wire.contains(raw_token) && wire_lower.contains("authorization: bearer "),
            "expected bearer token on wire:\n{wire}"
        );
        assert!(
            wire_lower.contains("chatgpt-account-id: acct-codex-wire-42"),
            "expected ChatGPT-Account-ID header on wire:\n{wire}"
        );
        assert_eq!(
            redactor.redact_bytes(format!("leak={raw_token}").as_bytes()),
            b"leak=[REDACTED]"
        );

        drop(provider);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn openai_and_codex_oms_auth_build_providers_and_auto_redact_secrets() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_OPENAI_AUTH";

        if std::env::var_os(PROBE_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let dir = std::env::temp_dir().join(format!(
                    "oms-next-openai-auth-{}-{nanos}",
                    std::process::id()
                ));
                let ws = dir.join("workspace");
                let data_openai = dir.join("data-openai");
                let data_codex = dir.join("data-codex");
                std::fs::create_dir_all(&ws).unwrap();
                std::fs::create_dir_all(&data_openai).unwrap();
                std::fs::create_dir_all(&data_codex).unwrap();

                // 1. Standard `openai` API key in agent.db
                let raw_key = "sk-proj-test-openai-oms-auth-secret-112233";
                let auth_store =
                    crate::auth::open_credential_store(&data_openai, Some(&ws)).unwrap();
                let secret = oms_auth::CredentialSecret::api_key(oms_auth::ApiKeySecret::new(
                    oms_auth::SecretString::new(raw_key).unwrap(),
                ));
                auth_store
                    .upsert_credential(&ProviderId::new("openai").unwrap(), &secret, false)
                    .unwrap();
                drop(auth_store);

                let store = SqliteSessionStore::open(data_openai.join("sessions.sqlite")).unwrap();
                let spec = ResolvedProviderSpec {
                    kind: super::super::ProviderKind::OpenAi,
                    provider_id: "openai".to_owned(),
                    model_id: "gpt-5.4".to_owned(),
                    display_name: "openai/gpt-5.4".to_owned(),
                    endpoint_url: DEFAULT_OPENAI_RESPONSES_ENDPOINT.to_owned(),
                    thinking_effort: "off".to_owned(),
                    context_window_tokens: 256_000,
                    source: "oms-auth:agent.db".to_owned(),
                    from_oms_catalog: false,
                };
                let built = build_openai_provider(
                    &spec,
                    LiveEpochFence::initial(),
                    store,
                    SessionId::new(1),
                    &data_openai,
                    Some(&ws),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(
                    built
                        .redactor
                        .redact_bytes(format!("key={raw_key}").as_bytes()),
                    b"key=[REDACTED]"
                );
                drop(built);

                // 2. `openai-codex` OAuth token in agent.db -> routes to CodexResponsesProvider
                let raw_codex = "eyJhbGciOiJSUzI1NiJ9.codex-oauth-secret-44556677.sig";
                let codex_store =
                    crate::auth::open_credential_store(&data_codex, Some(&ws)).unwrap();
                let codex_secret = oms_auth::CredentialSecret::oauth(
                    oms_auth::OAuthTokenSecret::new(
                        oms_auth::SecretString::new(raw_codex).unwrap(),
                    )
                    .with_account_id("acct-codex-1"),
                );
                codex_store
                    .upsert_credential(&ProviderId::openai_codex(), &codex_secret, false)
                    .unwrap();
                drop(codex_store);

                let store2 = SqliteSessionStore::open(data_codex.join("sessions.sqlite")).unwrap();
                let built_codex = build_openai_provider(
                    &spec,
                    LiveEpochFence::initial(),
                    store2,
                    SessionId::new(2),
                    &data_codex,
                    Some(&ws),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(
                    built_codex.spec.endpoint_url,
                    DEFAULT_CODEX_RESPONSES_ENDPOINT
                );
                assert_eq!(
                    built_codex
                        .redactor
                        .redact_bytes(format!("codex={raw_codex}").as_bytes()),
                    b"codex=[REDACTED]"
                );
                drop(built_codex);

                std::fs::remove_dir_all(&dir).unwrap();
            });
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::openai::tests::openai_and_codex_oms_auth_build_providers_and_auto_redact_secrets",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env_remove("OPENAI_API_KEY")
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
    fn codex_endpoint_uses_codex_login_over_openai_api_key_and_local_url_reports_missing_key() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_CODEX_VS_OPENAI_ENV";

        if std::env::var_os(PROBE_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let dir = std::env::temp_dir()
                    .join(format!("oms-next-codex-env-{}-{nanos}", std::process::id()));
                let ws = dir.join("workspace");
                let data_codex = dir.join("data-codex");
                let data_empty = dir.join("data-empty");
                std::fs::create_dir_all(&ws).unwrap();
                std::fs::create_dir_all(&data_codex).unwrap();
                std::fs::create_dir_all(&data_empty).unwrap();

                // 1. Even with OPENAI_API_KEY set in env, targeting Codex endpoint MUST use the
                //    stored `openai-codex` OAuth login instead of sending OPENAI_API_KEY.
                let raw_codex = "eyJhbGciOiJSUzI1NiJ9.codex-wins-over-api-key-112233.sig";
                let auth_store =
                    crate::auth::open_credential_store(&data_codex, Some(&ws)).unwrap();
                let secret = oms_auth::CredentialSecret::oauth(
                    oms_auth::OAuthTokenSecret::new(
                        oms_auth::SecretString::new(raw_codex).unwrap(),
                    )
                    .with_account_id("acct-codex-override"),
                );
                auth_store
                    .upsert_credential(&ProviderId::openai_codex(), &secret, false)
                    .unwrap();
                drop(auth_store);

                let store = SqliteSessionStore::open(data_codex.join("sessions.sqlite")).unwrap();
                let codex_spec = ResolvedProviderSpec {
                    kind: super::super::ProviderKind::OpenAi,
                    provider_id: "openai".to_owned(),
                    model_id: "gpt-5-codex".to_owned(),
                    display_name: "openai/gpt-5-codex".to_owned(),
                    endpoint_url: DEFAULT_CODEX_RESPONSES_ENDPOINT.to_owned(),
                    thinking_effort: "off".to_owned(),
                    context_window_tokens: 256_000,
                    source: "oms-auth:agent.db".to_owned(),
                    from_oms_catalog: false,
                };
                let built = build_openai_provider(
                    &codex_spec,
                    LiveEpochFence::initial(),
                    store,
                    SessionId::new(1),
                    &data_codex,
                    Some(&ws),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(
                    built
                        .redactor
                        .redact_bytes(format!("codex={raw_codex}").as_bytes()),
                    b"codex=[REDACTED]"
                );
                drop(built);

                std::fs::remove_dir_all(&dir).unwrap();
            });
            return;
        }

        // Sub-case A: OPENAI_API_KEY present + Codex endpoint -> uses stored Codex login.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::openai::tests::codex_endpoint_uses_codex_login_over_openai_api_key_and_local_url_reports_missing_key",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("OPENAI_API_KEY", "sk-should-not-go-to-chatgpt-com-999999")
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
    fn local_openai_endpoint_without_key_or_codex_login_reports_missing_credentials() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_LOCAL_OPENAI_MISSING_KEY";

        if std::env::var_os(PROBE_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let dir = std::env::temp_dir().join(format!(
                    "oms-next-local-openai-{}-{nanos}",
                    std::process::id()
                ));
                let ws = dir.join("workspace");
                let data = dir.join("data");
                std::fs::create_dir_all(&ws).unwrap();
                std::fs::create_dir_all(&data).unwrap();

                let store = SqliteSessionStore::open(data.join("sessions.sqlite")).unwrap();
                let local_spec = ResolvedProviderSpec {
                    kind: super::super::ProviderKind::OpenAi,
                    provider_id: "openai".to_owned(),
                    model_id: "local-model".to_owned(),
                    display_name: "openai/local-model".to_owned(),
                    endpoint_url: "http://127.0.0.1:18080/v1/responses".to_owned(),
                    thinking_effort: "off".to_owned(),
                    context_window_tokens: 128_000,
                    source: "env:OPENAI_BASE_URL".to_owned(),
                    from_oms_catalog: false,
                };
                let Err(err) = build_openai_provider(
                    &local_spec,
                    LiveEpochFence::initial(),
                    store,
                    SessionId::new(1),
                    &data,
                    Some(&ws),
                    None,
                    None,
                    None,
                )
                .await
                else {
                    panic!("expected missing credentials error for local OpenAI endpoint");
                };
                assert!(
                    err.contains("missing credentials for `openai` provider"),
                    "must report missing credentials rather than Codex endpoint refusal: {err}"
                );
                std::fs::remove_dir_all(&dir).unwrap();
            });
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::openai::tests::local_openai_endpoint_without_key_or_codex_login_reports_missing_credentials",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env_remove("OPENAI_API_KEY")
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
