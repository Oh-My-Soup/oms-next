//! `OpenAI` provider behind a scoped credential broker.

use std::{path::Path, sync::Arc};

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_model_catalog::LoadedLiveModelProfile;
use oms_provider_openai::{
    AnyOpenAiProvider, ChatCompletionsCompat, CodexResponsesConfig, CodexResponsesProvider,
    OpenAiApiKind, OpenAiChatCompletionsConfig, OpenAiChatCompletionsProvider,
    OpenAiResponsesConfig, OpenAiResponsesProvider, PROVIDER_MODULE_ID,
    resolve_chat_completions_endpoint, resolve_codex_responses_endpoint,
    resolve_responses_endpoint,
};
#[cfg(feature = "auth")]
use oms_provider_openai::{
    DEFAULT_CODEX_RESPONSES_ENDPOINT, DEFAULT_OPENAI_RESPONSES_ENDPOINT,
    codex_broker_registration_spec,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::{ContributionResolver, EpochProvider, HttpCredentialBroker};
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

/// Build the provider of `catalog_model`, with the key that was loaded with it. Without one,
/// `spec` is a model of `OpenAI` itself.
#[expect(
    clippy::too_many_arguments,
    reason = "provider constructor binds spec, epochs, store, session, paths, instructions, hook, and catalog once"
)]
pub(super) fn build_openai_provider(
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
        let desired_url = match loaded.profile.api_kind {
            OpenAiApiKind::ChatCompletions => resolve_chat_completions_endpoint(&spec.endpoint_url),
            OpenAiApiKind::Responses => resolve_responses_endpoint(&spec.endpoint_url),
            OpenAiApiKind::CodexResponses => resolve_codex_responses_endpoint(&spec.endpoint_url),
        };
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
                    .with_contribution_resolver(contributions);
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
                    .with_contribution_resolver(contributions);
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
                    .with_contribution_resolver(contributions);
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
    let trimmed_ep = spec.endpoint_url.trim().trim_end_matches('/');
    let use_codex = trimmed_ep.ends_with("/codex/responses");
    let use_chat = trimmed_ep.ends_with("/chat/completions");
    let resolved_endpoint = if use_codex {
        resolve_codex_responses_endpoint(&spec.endpoint_url)
    } else if use_chat {
        resolve_chat_completions_endpoint(&spec.endpoint_url)
    } else {
        resolve_responses_endpoint(&spec.endpoint_url)
    };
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
            if use_codex {
                if let Some(built) = build_codex_provider_from_auth(
                    spec,
                    epochs.clone(),
                    store.clone(),
                    session_id,
                    data_dir,
                    exposed_workspace,
                    system_instructions.clone(),
                    &resolved_endpoint,
                )? {
                    return Ok(built);
                }
            }

            let redactor = build_redactor_for_secrets(&[])?;
            let scoped = build_http_broker(epochs.clone(), &redactor, None)?;
            if let Some(handle) = crate::auth::select_and_register_provider_credential(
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
                &scoped,
            )? {
                let broker: Arc<dyn HttpCredentialBroker> = scoped as _;
                (
                    redactor,
                    handle.secret_handle,
                    handle.account_affinity,
                    broker,
                )
            } else {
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
                )? {
                    return Ok(built);
                }
                return Err(
                    "missing credentials for `openai` provider: set OPENAI_API_KEY (or store an `openai` / `openai-codex` credential in `oms-auth`)"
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
    let contributions: Arc<dyn ContributionResolver> = Arc::new(SqliteContributionResolver::new(
        store,
        session_id,
        Some(redactor.clone()),
    ));
    let capabilities = provider_capabilities(&resolved_endpoint, Some(&secret_handle))?;

    let any_provider = if use_codex {
        let mut cfg = CodexResponsesConfig::with_endpoint(
            resolved_endpoint,
            spec.model_id.clone(),
            affinity,
            secret_handle,
        )
        .with_redirect_policy(RedirectPolicy::DenyAll);
        cfg.instructions_override = system_instructions;
        if !spec.thinking_effort.eq_ignore_ascii_case("off")
            && !spec.thinking_effort.eq_ignore_ascii_case("none")
            && !spec.thinking_effort.trim().is_empty()
        {
            cfg.reasoning_effort = Some(spec.thinking_effort.trim().to_owned());
        }
        let provider = CodexResponsesProvider::new(cfg, broker)
            .map_err(|error| format!("failed to construct CodexResponsesProvider: {error}"))?
            .with_epoch_provider(epoch_provider)
            .with_replay_store(replay_store)
            .with_contribution_resolver(contributions);
        AnyOpenAiProvider::CodexResponses(provider)
    } else if use_chat {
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
            .map_err(|error| format!("failed to construct OpenAiChatCompletionsProvider: {error}"))?
            .with_epoch_provider(epoch_provider)
            .with_replay_store(replay_store)
            .with_contribution_resolver(contributions);
        if let Some(cb) = wrap_redacted_thinking_hook(thinking_hook, redactor.clone()) {
            provider = provider.with_thinking_callback(cb);
        }
        AnyOpenAiProvider::ChatCompletions(provider)
    } else {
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
            .with_contribution_resolver(contributions);
        AnyOpenAiProvider::Responses(provider)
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
fn build_codex_provider_from_auth(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    data_dir: &Path,
    exposed_workspace: Option<&Path>,
    system_instructions: Option<String>,
    codex_endpoint: &str,
) -> OmsResult<Option<BuiltProvider>> {
    use oms_auth::{AccountPoolManager, ProviderId, SelectionOptions};

    let Some(auth_store) =
        crate::auth::open_existing_credential_store(data_dir, exposed_workspace)?
    else {
        return Ok(None);
    };
    let codex_provider = ProviderId::openai_codex();
    let active = auth_store
        .list_metadata(Some(&codex_provider))
        .map_err(|error| {
            format!("failed querying `openai-codex` credentials in agent.db: {error}")
        })?;
    if active.is_empty() {
        return Ok(None);
    }

    let redactor = build_redactor_for_secrets(&[])?;
    let scoped = build_http_broker(epochs.clone(), &redactor, None)?;
    let broker_spec = codex_broker_registration_spec(codex_endpoint)
        .map_err(|error| format!("invalid Codex endpoint for brokered credential: {error}"))?;

    let pool = AccountPoolManager::new(Arc::new(auth_store));
    let options = SelectionOptions::for_session(session_id).with_model_id(&spec.model_id);
    let (selected, handle) = pool
        .select_and_register_in_broker(&codex_provider, &options, &scoped, &broker_spec)
        .map_err(|error| format!("failed selecting brokered `openai-codex` account: {error}"))?;

    let mut cfg = CodexResponsesConfig::from_brokered_handle(
        spec.model_id.clone(),
        &handle,
        Some(&selected.meta),
    )
    .map_err(|error| format!("invalid brokered Codex configuration: {error}"))?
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

    let capabilities = provider_capabilities(codex_endpoint, Some(&handle.secret_handle))?;
    let epoch_provider: Arc<dyn EpochProvider> = Arc::new(epochs);
    let replay_store = session_replay_store(&store, session_id, &redactor);
    let contributions: Arc<dyn ContributionResolver> = Arc::new(SqliteContributionResolver::new(
        store,
        session_id,
        Some(redactor.clone()),
    ));
    let broker: Arc<dyn HttpCredentialBroker> = scoped as _;
    let provider = CodexResponsesProvider::new(cfg, broker)
        .map_err(|error| format!("failed to construct CodexResponsesProvider: {error}"))?
        .with_epoch_provider(epoch_provider)
        .with_replay_store(replay_store)
        .with_contribution_resolver(contributions);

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
    fn openai_and_codex_oms_auth_build_providers_and_auto_redact_secrets() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_OPENAI_AUTH";

        if std::env::var_os(PROBE_ENV).is_some() {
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
            let auth_store = crate::auth::open_credential_store(&data_openai, Some(&ws)).unwrap();
            let secret = oms_auth::CredentialSecret::api_key(oms_auth::ApiKeySecret::new(
                oms_auth::SecretString::new(raw_key).unwrap(),
            ));
            auth_store
                .upsert_credential(
                    &oms_auth::ProviderId::new("openai").unwrap(),
                    &secret,
                    false,
                )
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
            let codex_store = crate::auth::open_credential_store(&data_codex, Some(&ws)).unwrap();
            let codex_secret = oms_auth::CredentialSecret::oauth(
                oms_auth::OAuthTokenSecret::new(oms_auth::SecretString::new(raw_codex).unwrap())
                    .with_account_id("acct-codex-1"),
            );
            codex_store
                .upsert_credential(&oms_auth::ProviderId::openai_codex(), &codex_secret, false)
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
}
