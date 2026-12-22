//! Choice of the active provider and model from the command line, the config, the `~/.oms/agent`
//! catalog and the environment.

use std::path::Path;

use serde::Serialize;

use super::{
    ProviderKind,
    discovery::{discover_provider_statuses, oms_catalog_models_file, resolve_oms_agent_dir},
    endpoints::resolve_endpoint_for_spec,
    model_target::parse_model_target_for_provider,
};
use crate::{
    config::{OmsNextConfig, OmsResult},
    modules,
};

/// Secret-free resolved provider specification ready for display or [`super::build_provider`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ResolvedProviderSpec {
    pub kind: ProviderKind,
    pub provider_id: String,
    pub model_id: String,
    pub display_name: String,
    pub endpoint_url: String,
    pub thinking_effort: String,
    pub context_window_tokens: u64,
    pub source: String,
    pub from_oms_catalog: bool,
}

#[cfg(feature = "provider-openai")]
fn try_resolve_oms_catalog(
    agent_dir: &Path,
    selector: Option<&str>,
    cli_endpoint: Option<&str>,
    cfg_endpoint: Option<&str>,
    explicit_effort: Option<&str>,
    fallback_effort: &str,
    explicit_catalog: bool,
) -> OmsResult<Option<ResolvedProviderSpec>> {
    let models_path = agent_dir.join("models.yml");
    if !models_path.is_file() {
        if explicit_catalog {
            return Err(format!(
                "explicit `oms-catalog` provider requested, but catalog file `{}` does not exist",
                models_path.display()
            ));
        }
        return Ok(None);
    }

    let loaded = match oms_model_catalog::load_live_model_from_agent_dir(agent_dir, selector, None)
    {
        Ok(loaded) => loaded,
        Err(err) => {
            if explicit_catalog {
                return Err(format!(
                    "failed resolving model from explicit `oms-catalog` (`{}`): {err}",
                    models_path.display()
                ));
            }
            return Ok(None);
        }
    };

    let endpoint_url = cli_endpoint
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            cfg_endpoint
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .map_or_else(
            || loaded.profile.endpoint_url.clone(),
            |ov| match loaded.profile.api_kind {
                oms_provider_openai::OpenAiApiKind::ChatCompletions => {
                    oms_provider_openai::resolve_chat_completions_endpoint(ov)
                }
                oms_provider_openai::OpenAiApiKind::Responses => {
                    oms_provider_openai::resolve_responses_endpoint(ov)
                }
            },
        );

    let thinking_effort = explicit_effort
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(
            || {
                if loaded.profile.thinking_effort.trim().is_empty() {
                    fallback_effort.to_owned()
                } else {
                    loaded.profile.thinking_effort.clone()
                }
            },
            str::to_ascii_lowercase,
        );

    Ok(Some(ResolvedProviderSpec {
        kind: ProviderKind::OpenAi,
        provider_id: loaded.profile.provider_id.clone(),
        model_id: loaded.profile.model_id.clone(),
        display_name: loaded.profile.display_name.clone(),
        endpoint_url,
        thinking_effort,
        context_window_tokens: loaded.profile.context_window_tokens,
        source: "~/.oms/agent/models.yml".to_owned(),
        from_oms_catalog: true,
    }))
}

fn no_compiled_providers_error() -> String {
    let hint = modules::format_enable_hint("provider-anthropic", None);
    format!(
        "No LLM provider module is compiled into this lean `oms-next` build.\n\
         Pick one or more providers (provider-openai, provider-anthropic, provider-google, \
         provider-bedrock, provider-ollama, provider-azure, provider-vertex, \
         provider-openrouter, provider-xai) or run `oms-next init`.\n\
         {hint}"
    )
}

fn build_spec_for_kind(
    kind: ProviderKind,
    model_id: String,
    effort: String,
    cli_endpoint: Option<&str>,
    cfg_endpoint: Option<&str>,
    source: String,
) -> ResolvedProviderSpec {
    let effective_model = if model_id.trim().is_empty() {
        kind.default_model().to_owned()
    } else {
        model_id
    };
    let endpoint_url =
        resolve_endpoint_for_spec(kind, &effective_model, cli_endpoint, cfg_endpoint);
    let display_name = format!("{}/{}", kind.as_str(), effective_model);
    let context_window_tokens = {
        #[cfg(feature = "provider-bedrock")]
        if kind == ProviderKind::Bedrock {
            oms_provider_bedrock::BedrockModelCapabilities::for_model(&effective_model)
                .default_context_window
        } else {
            kind.default_context_window()
        }
        #[cfg(not(feature = "provider-bedrock"))]
        {
            kind.default_context_window()
        }
    };
    ResolvedProviderSpec {
        kind,
        provider_id: kind.as_str().to_owned(),
        model_id: effective_model,
        display_name,
        endpoint_url,
        thinking_effort: effort,
        context_window_tokens,
        source,
        from_oms_catalog: false,
    }
}

/// A provider and model choice from the command line or from the persistent config.
struct Selection<'a> {
    #[cfg(feature = "provider-openai")]
    explicit_catalog: bool,
    provider_kind: Option<ProviderKind>,
    model_raw: Option<&'a str>,
    model_kind: Option<ProviderKind>,
    model_id: String,
    model_effort: Option<String>,
}

impl<'a> Selection<'a> {
    #[cfg_attr(
        not(feature = "provider-openai"),
        expect(
            unused_variables,
            reason = "the raw provider name only matters for the OpenAI catalog"
        )
    )]
    fn new(
        provider_raw: Option<&'a str>,
        provider_kind: Option<ProviderKind>,
        model_raw: Option<&'a str>,
    ) -> Self {
        // Preserve different provider prefixes inside model IDs (e.g. `--provider openrouter
        // --model anthropic/claude-sonnet-4` keeps `anthropic/claude-sonnet-4`), stripping ONLY a
        // matching outer prefix when an explicit provider is supplied.
        let (model_kind, model_id, model_effort) = model_raw
            .map_or((None, String::new(), None), |raw| {
                parse_model_target_for_provider(raw, provider_kind)
            });
        Self {
            #[cfg(feature = "provider-openai")]
            explicit_catalog: provider_raw
                .is_some_and(|name| name.eq_ignore_ascii_case("oms-catalog")),
            provider_kind,
            model_raw,
            model_kind,
            model_id,
            model_effort,
        }
    }

    /// Whether this choice from the config is about another provider than the one that `chosen`
    /// led to.
    #[cfg_attr(
        not(feature = "provider-openai"),
        expect(
            unused_variables,
            reason = "the raw provider name only matters for the OpenAI catalog"
        )
    )]
    fn is_for_another_provider(&self, chosen: &Selection<'_>, chosen_kind: ProviderKind) -> bool {
        // The catalog has keys of its own, although its models also run on the OpenAI module.
        #[cfg(feature = "provider-openai")]
        if chosen.names_a_provider()
            && self.names_a_provider()
            && self.explicit_catalog != chosen.explicit_catalog
        {
            return true;
        }
        self.provider_kind
            .or(self.model_kind)
            .is_some_and(|kind| kind != chosen_kind)
    }

    /// Whether the provider is part of the choice, also as the prefix of the model.
    #[cfg(feature = "provider-openai")]
    const fn names_a_provider(&self) -> bool {
        self.provider_kind.is_some() || self.model_kind.is_some()
    }

    const fn is_present(&self) -> bool {
        self.provider_kind.is_some() || self.model_raw.is_some()
    }
}

/// Where a [`Selection`] comes from.
#[derive(Clone, Copy)]
enum SelectionSource {
    Cli,
    Config,
}

impl SelectionSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Config => "config",
        }
    }

    /// Error for an explicit `oms-catalog` choice without a catalog directory.
    #[cfg(feature = "provider-openai")]
    const fn missing_catalog_dir_error(self) -> &'static str {
        match self {
            Self::Cli => {
                "explicit `oms-catalog` provider requested, but cannot resolve `~/.oms/agent` directory (HOME / OMS_AGENT_DIR unset)"
            }
            Self::Config => {
                "config `default_provider = \"oms-catalog\"` requested, but cannot resolve `~/.oms/agent` directory (HOME / OMS_AGENT_DIR unset)"
            }
        }
    }
}

/// Inputs that apply to every [`Selection`].
struct ResolutionOptions<'a> {
    agent_dir: Option<&'a Path>,
    cli_endpoint: Option<&'a str>,
    cfg_endpoint: Option<&'a str>,
    explicit_effort: Option<String>,
    default_effort: String,
    first_compiled_configured: Option<ProviderKind>,
}

/// Resolve `selection`. `persisted` is the config choice that fills in what a command line choice
/// leaves open.
fn resolve_selection(
    selection: Selection<'_>,
    persisted: Option<Selection<'_>>,
    source: SelectionSource,
    options: ResolutionOptions<'_>,
) -> OmsResult<ResolvedProviderSpec> {
    let chosen_kind = selection
        .provider_kind
        .or(selection.model_kind)
        .or_else(|| {
            persisted
                .as_ref()
                .and_then(|config| config.provider_kind.or(config.model_kind))
        })
        .or(options.first_compiled_configured)
        .or_else(|| {
            ProviderKind::Ollama
                .is_compiled()
                .then_some(ProviderKind::Ollama)
        })
        .or_else(|| {
            ProviderKind::ALL
                .into_iter()
                .find(|kind| kind.is_compiled())
        })
        .ok_or_else(no_compiled_providers_error)?;

    if !chosen_kind.is_compiled() {
        return Err(modules::format_enable_hint(
            chosen_kind.feature_name(),
            None,
        ));
    }

    // The endpoint in the config is for the provider in the config. The key of another provider must
    // not go there.
    let cfg_endpoint = options.cfg_endpoint.filter(|_| {
        !persisted
            .as_ref()
            .is_some_and(|config| config.is_for_another_provider(&selection, chosen_kind))
    });

    // Distinguish explicit `oms-catalog` selection (propagates errors) from
    // implicit auto-discovery (falls through cleanly on error).
    #[cfg(feature = "provider-openai")]
    if chosen_kind == ProviderKind::OpenAi
        && (selection.explicit_catalog
            || (selection.provider_kind.is_none()
                && selection.model_kind.is_none()
                && oms_catalog_models_file(options.agent_dir).is_some()))
    {
        match options.agent_dir {
            Some(dir) => {
                if let Some(spec) = try_resolve_oms_catalog(
                    dir,
                    selection.model_raw,
                    options.cli_endpoint,
                    cfg_endpoint,
                    options
                        .explicit_effort
                        .as_deref()
                        .or(selection.model_effort.as_deref()),
                    &options.default_effort,
                    selection.explicit_catalog,
                )? {
                    return Ok(spec);
                }
            }
            None if selection.explicit_catalog => {
                return Err(source.missing_catalog_dir_error().to_owned());
            }
            None => {}
        }
    }

    let effort = options
        .explicit_effort
        .or(selection.model_effort)
        .unwrap_or(options.default_effort);
    let model = if selection.model_id.is_empty() {
        persisted
            .filter(|config| {
                config.provider_kind == Some(chosen_kind) && !config.model_id.is_empty()
            })
            .map_or_else(
                || chosen_kind.default_model().to_owned(),
                |config| config.model_id,
            )
    } else {
        selection.model_id
    };
    Ok(build_spec_for_kind(
        chosen_kind,
        model,
        effort,
        options.cli_endpoint,
        cfg_endpoint,
        source.as_str().to_owned(),
    ))
}

/// Resolve the active provider specification following strict priority:
/// 1. CLI `--provider` / `--model`
/// 2. Persistent `cfg.default_provider` / `cfg.default_model`
/// 3. `~/.oms/agent/` catalog when `provider-openai` is compiled and `models.yml` exists
/// 4. First compiled AND env-configured provider (or local Ollama if compiled and no env keys exist)
/// 5. Crisp error with [`modules::format_enable_hint`] when no provider is compiled or configured.
///
/// `thinking_effort_override` (`--effort`, `/model <effort>`, or `Shift+Tab`) applies to direct
/// providers and to `oms-catalog` entries.
pub(crate) fn resolve_active_provider_spec_with_effort(
    cfg: &OmsNextConfig,
    cli_provider: Option<&str>,
    cli_model: Option<&str>,
    cli_endpoint: Option<&str>,
    thinking_effort_override: Option<&str>,
    oms_agent_dir: Option<&Path>,
) -> OmsResult<ResolvedProviderSpec> {
    let agent_dir = resolve_oms_agent_dir(
        oms_agent_dir.or_else(|| cfg.oms_agent_dir.as_deref().map(Path::new)),
    );
    let cfg_endpoint = cfg.endpoint_override.as_deref();
    let explicit_effort = thinking_effort_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let default_effort = explicit_effort.clone().unwrap_or_else(|| {
        if cfg.thinking_effort.trim().is_empty() {
            "high".to_owned()
        } else {
            cfg.thinking_effort.trim().to_ascii_lowercase()
        }
    });

    let cli_provider_raw = cli_provider
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let cli_model_raw = cli_model.map(str::trim).filter(|value| !value.is_empty());
    let cfg_provider_raw = cfg
        .default_provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let cfg_model_raw = cfg
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let cli_provider_kind = match cli_provider_raw {
        Some(raw) => Some(ProviderKind::parse(raw).ok_or_else(|| {
            format!(
                "unknown provider `{raw}` (expected one of: openai, anthropic, google, bedrock, ollama, azure, vertex, openrouter, xai, oms-catalog)"
            )
        })?),
        None => None,
    };

    let cfg_provider_kind = match cfg_provider_raw {
        Some(raw) => Some(ProviderKind::parse(raw).ok_or_else(|| {
            format!(
                "unknown default_provider `{raw}` in config (expected one of: openai, anthropic, google, bedrock, ollama, azure, vertex, openrouter, xai, oms-catalog)"
            )
        })?),
        None => None,
    };

    let cli = Selection::new(cli_provider_raw, cli_provider_kind, cli_model_raw);
    let persisted = Selection::new(cfg_provider_raw, cfg_provider_kind, cfg_model_raw);

    let statuses = discover_provider_statuses(agent_dir.as_deref());
    let first_compiled_configured = statuses
        .iter()
        .find(|status| status.compiled && status.configured)
        .map(|status| status.kind);
    let any_compiled = ProviderKind::ALL.iter().any(|kind| kind.is_compiled());
    let options = ResolutionOptions {
        agent_dir: agent_dir.as_deref(),
        cli_endpoint,
        cfg_endpoint,
        explicit_effort,
        default_effort,
        first_compiled_configured,
    };

    // Priority 1: Explicit CLI `--provider` and/or `--model`
    if cli.is_present() {
        return resolve_selection(cli, Some(persisted), SelectionSource::Cli, options);
    }

    // Priority 2: Persistent config `default_provider` / `default_model`
    if persisted.is_present() {
        return resolve_selection(persisted, None, SelectionSource::Config, options);
    }

    // Priority 3: `~/.oms/agent/models.yml` implicit auto-discovery when `provider-openai` is compiled
    #[cfg(feature = "provider-openai")]
    if let Some(dir) = options.agent_dir {
        if let Some(spec) = try_resolve_oms_catalog(
            dir,
            None,
            cli_endpoint,
            cfg_endpoint,
            options.explicit_effort.as_deref(),
            &options.default_effort,
            false,
        )? {
            return Ok(spec);
        }
    }

    // Priority 4: First compiled AND env-configured provider
    if let Some(status) = statuses
        .iter()
        .find(|status| status.compiled && status.configured)
    {
        return Ok(build_spec_for_kind(
            status.kind,
            status.default_model.clone(),
            options.default_effort,
            cli_endpoint,
            cfg_endpoint,
            status.source.clone(),
        ));
    }

    // Local Ollama needs no API key: if compiled and no env-configured cloud provider exists, default to local Ollama.
    if ProviderKind::Ollama.is_compiled() {
        return Ok(build_spec_for_kind(
            ProviderKind::Ollama,
            ProviderKind::Ollama.default_model().to_owned(),
            options.default_effort,
            cli_endpoint,
            cfg_endpoint,
            "local-default:ollama".to_owned(),
        ));
    }

    // Priority 5: No compiled providers vs compiled-but-unconfigured providers
    if !any_compiled {
        if oms_catalog_models_file(options.agent_dir).is_some() {
            return Err(format!(
                "Detected `~/.oms/agent/models.yml`, but `provider-openai` is not enabled in this lean build.\n{}",
                modules::format_enable_hint("provider-openai", None)
            ));
        }
        return Err(no_compiled_providers_error());
    }

    let compiled_hints: Vec<String> = statuses
        .iter()
        .filter(|status| status.compiled)
        .map(|status| {
            format!(
                "  - {} (set {})",
                status.kind.as_str(),
                status.env_hints.join(" / ")
            )
        })
        .collect();
    Err(format!(
        "No configured provider credentials found for compiled provider(s):\n{}\nRun `oms-next init` or export one of the environment variables above.",
        compiled_hints.join("\n")
    ))
}

#[cfg(test)]
#[cfg(feature = "provider-anthropic")]
mod tests {
    use super::*;

    fn endpoint(cfg: &OmsNextConfig, provider: Option<&str>, model: Option<&str>) -> String {
        resolve_active_provider_spec_with_effort(cfg, provider, model, None, None, None)
            .unwrap()
            .endpoint_url
    }

    #[test]
    fn the_configured_endpoint_gets_only_requests_of_the_configured_provider() {
        const PROXY: &str = "proxy.example";
        let cfg = |provider: Option<&str>, model: Option<&str>| OmsNextConfig {
            default_provider: provider.map(str::to_owned),
            default_model: model.map(str::to_owned),
            endpoint_override: Some(format!("https://{PROXY}")),
            ..OmsNextConfig::default()
        };

        for other in [
            cfg(Some("ollama"), None),
            cfg(Some("oms-catalog"), None),
            cfg(None, Some("xai/grok-4")),
        ] {
            for (provider, model) in [
                (Some("anthropic"), None),
                (None, Some("anthropic/claude-sonnet-4-6")),
            ] {
                let url = endpoint(&other, provider, model);
                assert!(!url.contains(PROXY), "{url}");
            }
        }

        #[cfg(feature = "provider-openai")]
        {
            // Both run on the OpenAI module, but the catalog has keys of its own.
            let catalog = cfg(Some("oms-catalog"), None);
            for (provider, model) in [(Some("openai"), None), (None, Some("openai/gpt-5"))] {
                let url = endpoint(&catalog, provider, model);
                assert!(!url.contains(PROXY), "{url}");
            }
        }

        let same = cfg(Some("claude"), None);
        assert!(endpoint(&same, None, None).contains(PROXY));
        assert!(endpoint(&same, Some("anthropic"), Some("other")).contains(PROXY));
        // Nothing says which provider this endpoint is for.
        assert!(endpoint(&cfg(None, None), Some("anthropic"), None).contains(PROXY));
    }
}
