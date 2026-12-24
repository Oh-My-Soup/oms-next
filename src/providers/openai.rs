//! `OpenAI` provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_model_catalog::LoadedLiveModelProfile;
use oms_provider_openai::{
    AnyOpenAiProvider, ChatCompletionsCompat, CodexResponsesConfig, CodexResponsesProvider,
    OpenAiApiKind, OpenAiChatCompletionsConfig, OpenAiChatCompletionsProvider,
    OpenAiResponsesConfig, OpenAiResponsesProvider, PROVIDER_MODULE_ID,
    resolve_chat_completions_endpoint, resolve_codex_responses_endpoint,
    resolve_responses_endpoint,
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
pub(super) fn build_openai_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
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

    // Direct `OPENAI_API_KEY` mode (Responses API or Chat Completions when endpoint ends with `/chat/completions`).
    let (_, api_key) = require_first_env(&["OPENAI_API_KEY"], "openai")?;
    let redactor = build_redactor_for_secrets(&[("openai_api_key", &api_key)])?;
    let replay_store = session_replay_store(&store, session_id, &redactor);
    let contributions: Arc<dyn ContributionResolver> = Arc::new(SqliteContributionResolver::new(
        store,
        session_id,
        Some(redactor.clone()),
    ));
    let secret_handle = SecretHandleId::new("openai-api-key")
        .map_err(|error| format!("invalid secret handle: {error}"))?;
    let use_chat = spec
        .endpoint_url
        .trim()
        .trim_end_matches('/')
        .ends_with("/chat/completions");
    let resolved_endpoint = if use_chat {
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
    let affinity = build_key_affinity("oms-next-openai", &api_key)?;
    let capabilities = provider_capabilities(&resolved_endpoint, Some(&secret_handle))?;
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

    let any_provider = if use_chat {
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
