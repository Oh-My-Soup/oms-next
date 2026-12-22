//! `OpenAI` provider behind a scoped credential broker.

use std::{path::Path, sync::Arc};

use oms_contracts::{RedirectPolicy, SecretHandleId, SessionId};
use oms_model_catalog::{default_oms_agent_dir, load_live_model_from_agent_dir};
use oms_provider_openai::{
    AnyOpenAiProvider, ChatCompletionsCompat, OpenAiApiKind, OpenAiChatCompletionsConfig,
    OpenAiChatCompletionsProvider, OpenAiResponsesConfig, OpenAiResponsesProvider,
    resolve_chat_completions_endpoint, resolve_responses_endpoint,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::{ContributionResolver, EpochProvider, HttpCredentialBroker};
use oms_security_runtime::{BrokerSecretEntry, LiveEpochFence, canonical_origin};
use oms_storage_sqlite::SqliteSessionStore;
use url::Url;

use super::{
    BuiltProvider, ResolvedProviderSpec, ThinkingDeltaHook,
    credentials::{
        build_account_affinity, build_http_broker, build_redactor_for_secrets, require_first_env,
        wrap_redacted_thinking_hook,
    },
};
use crate::config::OmsResult;

pub(super) fn build_openai_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
    thinking_hook: Option<ThinkingDeltaHook>,
    oms_agent_dir: Option<&Path>,
) -> OmsResult<BuiltProvider> {
    let epoch_provider: Arc<dyn EpochProvider> = Arc::new(epochs.clone());

    if spec.from_oms_catalog {
        let dir = oms_agent_dir
            .map(Path::to_path_buf)
            .or_else(default_oms_agent_dir)
            .ok_or_else(|| "cannot resolve `~/.oms/agent` catalog directory".to_owned())?;
        let full_selector = format!(
            "{}/{}:{}",
            spec.provider_id, spec.model_id, spec.thinking_effort
        );
        let mut loaded = load_live_model_from_agent_dir(
            &dir,
            Some(full_selector.as_str()),
            Some(epochs.clone()),
        )
        .or_else(|_| {
            load_live_model_from_agent_dir(&dir, Some(spec.model_id.as_str()), Some(epochs.clone()))
        })
        .or_else(|_| load_live_model_from_agent_dir(&dir, None, Some(epochs)))
        .map_err(|error| {
            format!("failed to load brokered live model from `~/.oms/agent`: {error}")
        })?;

        let desired_url = match loaded.profile.api_kind {
            OpenAiApiKind::ChatCompletions => resolve_chat_completions_endpoint(&spec.endpoint_url),
            OpenAiApiKind::Responses => resolve_responses_endpoint(&spec.endpoint_url),
        };
        if !desired_url.is_empty() && desired_url != loaded.profile.endpoint_url {
            let parsed = Url::parse(&desired_url).map_err(|error| {
                format!("invalid catalog endpoint override `{desired_url}`: {error}")
            })?;
            let origin = canonical_origin(&parsed)
                .map_err(|error| format!("invalid catalog endpoint origin: {error}"))?;
            let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
                vec![parsed.path().to_owned()]
            } else {
                Vec::new()
            };
            let secret_str = String::from_utf8(loaded.protected_secret.literal.clone())
                .map_err(|_| "brokered catalog API key is not valid UTF-8".to_owned())?;
            loaded
                .http_broker
                .register_secret(
                    BrokerSecretEntry::new(
                        loaded.profile.secret_handle.clone(),
                        secret_str,
                        vec![origin],
                        allowed_paths,
                    )
                    .map_err(|error| {
                        format!("failed to re-register brokered catalog secret: {error}")
                    })?,
                )
                .map_err(|error| format!("failed to update catalog HTTP broker: {error}"))?;
            loaded.profile.endpoint_url = desired_url;
        }

        // Propagate any runtime/CLI thinking_effort override into the catalog profile (`H31`).
        if !spec.thinking_effort.trim().is_empty() {
            spec.thinking_effort
                .trim()
                .clone_into(&mut loaded.profile.thinking_effort);
        }

        let broker: Arc<dyn HttpCredentialBroker> = Arc::clone(&loaded.http_broker) as _;
        let redactor = loaded.redactor.clone();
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
                    .with_contribution_resolver(contributions);
                AnyOpenAiProvider::Responses(provider)
            }
        };

        return Ok(BuiltProvider {
            spec: spec.clone(),
            provider: any_provider.into_arc_provider(),
            redactor,
        });
    }

    // Direct `OPENAI_API_KEY` mode (Responses API or Chat Completions when endpoint ends with `/chat/completions`).
    let (_, api_key) = require_first_env(&["OPENAI_API_KEY"], "openai")?;
    let redactor = build_redactor_for_secrets(&[("openai_api_key", &api_key)])?;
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
    let parsed = Url::parse(&resolved_endpoint)
        .map_err(|error| format!("invalid OpenAI endpoint URL `{resolved_endpoint}`: {error}"))?;
    let allowed_paths = if parsed.path().starts_with('/') && !parsed.path().is_empty() {
        vec![parsed.path().to_owned()]
    } else {
        Vec::new()
    };
    let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
        epochs,
        &redactor,
        Some((
            secret_handle.clone(),
            api_key,
            &resolved_endpoint,
            allowed_paths,
        )),
    )? as _;
    let affinity = build_account_affinity("oms-next-openai")?;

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
            .with_contribution_resolver(contributions);
        AnyOpenAiProvider::Responses(provider)
    };

    Ok(BuiltProvider {
        spec: spec.clone(),
        provider: any_provider.into_arc_provider(),
        redactor,
    })
}
