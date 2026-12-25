//! Choice of the active provider and model from the command line, the config, the `~/.oms/agent`
//! catalog and the environment.
//!
//! A key and a prompt go only to the server that the user chose:
//! - The catalog counts only if it is named, or if neither the command line nor the config names a
//!   provider. If it cannot be used then, that is an error and never leads to another provider.
//! - An endpoint is for one provider only, see [`Resolver::endpoint_for`].
//! - A running session keeps its [`Target`], see [`Resolver::resolve_again`].

#[cfg(feature = "provider-openai")]
use oms_model_catalog::{LoadedLiveModelProfile, ModelCatalog};
use oms_security_runtime::LiveEpochFence;
use serde::Serialize;

use super::{
    ProviderKind,
    catalog::CatalogFiles,
    choice::{Choice, Named, Origin, non_empty},
    discovery::{environment_statuses, resolve_oms_agent_dir},
    endpoints::resolve_endpoint_for_spec,
    model_target::parse_model_target_for_provider,
    target::{Target, TargetProvider},
};
use crate::{
    config::{OmsNextConfig, OmsResult},
    modules,
    runtime_stack::RuntimeLaunchOptions,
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

/// A [`Target`], and what its provider is built from.
#[derive(Debug)]
pub(crate) struct ResolvedTarget {
    pub(crate) target: Target,
    /// The model with the key of its provider, if it is one of the catalog. The build uses this,
    /// so that it cannot find another key than the one that was chosen.
    #[cfg(feature = "provider-openai")]
    pub(super) catalog_model: Option<Box<LoadedLiveModelProfile>>,
}

fn no_compiled_providers_error() -> String {
    let hint = modules::format_enable_hint("provider-anthropic", None);
    format!(
        "No LLM provider module is compiled into this lean `oms-next` build.\n\
         Pick one or more providers (provider-openai, provider-anthropic, provider-google, \
         provider-bedrock, provider-ollama, provider-azure, provider-vertex, \
         provider-openrouter, provider-xai, provider-copilot) or run `oms-next init`.\n\
         {hint}"
    )
}

fn context_window(kind: ProviderKind, model_id: &str) -> u64 {
    #[cfg(feature = "provider-bedrock")]
    if kind == ProviderKind::Bedrock {
        return oms_provider_bedrock::BedrockModelCapabilities::for_model(model_id)
            .default_context_window;
    }
    #[cfg(not(feature = "provider-bedrock"))]
    let _ = model_id;
    kind.default_context_window()
}

/// Resolve what a session runs on: the [`Target`] that it is pinned to, or else, in this order:
/// 1. `--provider` and `--model`
/// 2. `default_provider` and `default_model` in the config
/// 3. The catalog in `~/.oms/agent`, if it exists
/// 4. The first provider in this build that has a key in the environment, or else a local Ollama
///
/// The `epochs` are for the keys of the catalog.
pub(crate) fn resolve_target(
    cfg: &OmsNextConfig,
    opts: &RuntimeLaunchOptions,
    epochs: Option<&LiveEpochFence>,
) -> OmsResult<ResolvedTarget> {
    let resolver = Resolver::new(cfg, opts, epochs)?;
    if let Some(target) = &opts.routing.pinned {
        return resolver.resolve_again(target);
    }
    let asked = Choice::read(
        opts.provider_override.as_deref(),
        opts.model_override.as_deref(),
        Origin::User,
    )?;
    resolver.resolve(&asked, resolver.config_provider, None)
}

/// Everything that a choice depends on. The catalog is read at most once.
pub(super) struct Resolver<'a> {
    cfg: &'a OmsNextConfig,
    opts: &'a RuntimeLaunchOptions,
    config: Choice<'a>,
    pub(super) config_provider: Option<Named>,
    /// Whether the provider in use keeps its endpoint.
    pub(super) keeps_server: bool,
    catalog: CatalogFiles,
    #[cfg(feature = "provider-openai")]
    epochs: Option<&'a LiveEpochFence>,
}

impl<'a> Resolver<'a> {
    #[cfg_attr(
        not(feature = "provider-openai"),
        expect(unused_variables, reason = "only the catalog needs the epochs here")
    )]
    pub(super) fn new(
        cfg: &'a OmsNextConfig,
        opts: &'a RuntimeLaunchOptions,
        epochs: Option<&'a LiveEpochFence>,
    ) -> OmsResult<Self> {
        let config = Choice::read(
            cfg.default_provider.as_deref(),
            cfg.default_model.as_deref(),
            Origin::Config,
        )?;
        Ok(Self {
            cfg,
            opts,
            config,
            config_provider: config.named(),
            keeps_server: false,
            catalog: CatalogFiles::new(resolve_oms_agent_dir(opts.agent_dir(cfg))),
            #[cfg(feature = "provider-openai")]
            epochs,
        })
    }

    /// Resolve what `asked` names. `base` is the provider for a choice that names none, and
    /// `catalog_provider` the one in the catalog to look at first.
    pub(super) fn resolve(
        &self,
        asked: &Choice<'_>,
        base: Option<Named>,
        catalog_provider: Option<&str>,
    ) -> OmsResult<ResolvedTarget> {
        let named = self.named_by(asked, base)?;
        // The model in the config belongs to the provider in the config.
        let model = asked
            .model
            .or_else(|| self.config.model.filter(|_| named == self.config_provider));
        let source = if asked.is_present() { "cli" } else { "config" };
        match named {
            Some(Named::Direct(kind)) => self.direct(kind, model, source),
            Some(Named::Catalog) => self.named_catalog(model, catalog_provider),
            None => self.unnamed(model, catalog_provider, source),
        }
    }

    /// The provider that `asked` names. With the catalog as `base`, the name in front of the model
    /// can be one of its providers, which then wins over a built-in one with that name.
    fn named_by(&self, asked: &Choice<'_>, base: Option<Named>) -> OmsResult<Option<Named>> {
        if asked.provider.is_some() {
            return Ok(asked.provider);
        }
        let Some((prefix, kind)) = asked.prefix() else {
            return Ok(base);
        };
        if base == Some(Named::Catalog) && self.catalog.has_provider(prefix)? {
            return Ok(base);
        }
        Ok(Some(Named::Direct(kind)))
    }

    /// Nobody names a provider: the catalog, or else the first one that has a key.
    fn unnamed(
        &self,
        model: Option<&str>,
        catalog_provider: Option<&str>,
        source: &str,
    ) -> OmsResult<ResolvedTarget> {
        let in_catalog = self
            .implicit_catalog(model, catalog_provider)
            .map_err(|error| {
                format!(
                    "{error}\nTo use another provider, name it with `--provider` or as `default_provider` in the config."
                )
            })?;
        if let Some(resolved) = in_catalog {
            return Ok(resolved);
        }

        let statuses = environment_statuses(Some(&self.opts.data_dir));
        let ready = statuses
            .iter()
            .find(|status| status.compiled && status.configured);
        if let Some(status) = ready {
            let source = model.map_or(status.source.as_str(), |_| source);
            return self.direct(status.kind, model, source);
        }
        // A local Ollama needs no key.
        if ProviderKind::Ollama.is_compiled() {
            let source = model.map_or("local-default:ollama", |_| source);
            return self.direct(ProviderKind::Ollama, model, source);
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
        if compiled_hints.is_empty() {
            return Err(no_compiled_providers_error());
        }
        Err(format!(
            "No configured provider credentials found for compiled provider(s):\n{}\nRun `oms-next init` or export one of the environment variables above.",
            compiled_hints.join("\n")
        ))
    }

    fn direct(
        &self,
        kind: ProviderKind,
        model: Option<&str>,
        source: &str,
    ) -> OmsResult<ResolvedTarget> {
        if !kind.is_compiled() {
            return Err(modules::format_enable_hint(kind.feature_name(), None));
        }
        let (model_id, model_effort) = model
            .map(|raw| {
                let (_, model_id, effort) = parse_model_target_for_provider(raw, Some(kind));
                (model_id, effort)
            })
            .filter(|(model_id, _)| !model_id.is_empty())
            .unwrap_or_else(|| (kind.default_model().to_owned(), None));
        let endpoint = self.endpoint_for(&TargetProvider::Direct(kind))?;
        let spec = ResolvedProviderSpec {
            kind,
            provider_id: kind.as_str().to_owned(),
            display_name: format!("{}/{model_id}", kind.as_str()),
            endpoint_url: resolve_endpoint_for_spec(kind, &model_id, endpoint),
            thinking_effort: self.effort(model_effort.as_deref()),
            context_window_tokens: context_window(kind, &model_id),
            source: source.to_owned(),
            from_oms_catalog: false,
            model_id,
        };
        Ok(ResolvedTarget {
            target: Target {
                spec,
                model_effort,
                endpoint: endpoint.map(str::to_owned),
                #[cfg(feature = "provider-openai")]
                catalog_endpoint: None,
            },
            #[cfg(feature = "provider-openai")]
            catalog_model: None,
        })
    }

    /// The endpoint of the options or the config, if it is meant for `provider`.
    ///
    /// - The one in the config is for the provider in the config. If that names none, a catalog
    ///   has the default model, so the endpoint is for the provider of that model.
    /// - Otherwise an endpoint is for the first provider that the session chooses.
    fn endpoint_for(&self, provider: &TargetProvider) -> OmsResult<Option<&'a str>> {
        let routing = &self.opts.routing;
        let in_use = routing
            .pinned
            .as_ref()
            .filter(|target| self.keeps_server && target.provider() == *provider);
        if let Some(target) = in_use {
            return Ok(target.endpoint.as_deref());
        }
        let owner = &routing.endpoint_owner;
        let from_options = non_empty(self.opts.endpoint_override.as_deref());
        if from_options.is_some() && owner.is(provider) {
            return Ok(from_options);
        }
        let Some(from_config) = non_empty(self.cfg.endpoint_override.as_deref()) else {
            return Ok(None);
        };
        let is_meant = match (self.config_provider, provider) {
            (Some(Named::Direct(configured)), _) => *provider == TargetProvider::Direct(configured),
            (Some(Named::Catalog) | None, TargetProvider::Catalog(id)) => {
                let configured = self.catalog.provider_of(self.config.model).map_err(|error| {
                    format!("it is not clear which provider `endpoint_override` in the config is for: {error}")
                })?;
                configured == *id
            }
            (Some(Named::Catalog), TargetProvider::Direct(_)) => false,
            (None, TargetProvider::Direct(_)) => !self.catalog.exists() && owner.is(provider),
        };
        Ok(is_meant.then_some(from_config))
    }

    /// The effort in the options, or else the one that comes with the model, or else the one in the
    /// config.
    fn effort(&self, of_model: Option<&str>) -> String {
        non_empty(self.opts.thinking_effort_override.as_deref())
            .or(of_model)
            .or_else(|| non_empty(Some(&self.cfg.thinking_effort)))
            .unwrap_or("high")
            .to_ascii_lowercase()
    }

    /// Resolve the target of a running session for its next runtime. Only the effort can change.
    ///
    /// Fails if the catalog no longer has the model, or has another server for it.
    #[cfg_attr(
        not(feature = "provider-openai"),
        expect(
            clippy::unnecessary_wraps,
            reason = "only the OpenAI provider reads the catalog"
        )
    )]
    fn resolve_again(&self, pinned: &Target) -> OmsResult<ResolvedTarget> {
        let mut target = pinned.clone();
        target.spec.thinking_effort = self.effort(target.model_effort.as_deref());
        Ok(ResolvedTarget {
            #[cfg(feature = "provider-openai")]
            catalog_model: self.load_pinned(&target)?,
            target,
        })
    }
}

#[cfg(feature = "provider-openai")]
impl Resolver<'_> {
    fn named_catalog(
        &self,
        model: Option<&str>,
        provider: Option<&str>,
    ) -> OmsResult<ResolvedTarget> {
        self.load(self.catalog.required()?, model, provider)
    }

    fn implicit_catalog(
        &self,
        model: Option<&str>,
        provider: Option<&str>,
    ) -> OmsResult<Option<ResolvedTarget>> {
        self.catalog
            .get()?
            .map(|catalog| self.load(catalog, model, provider))
            .transpose()
    }

    /// Load `model`, a role, `model[:effort]` or `provider/model[:effort]`. If several providers
    /// have the model, `provider` comes first.
    fn load(
        &self,
        catalog: &ModelCatalog,
        model: Option<&str>,
        provider: Option<&str>,
    ) -> OmsResult<ResolvedTarget> {
        let names_provider = |model: &str| {
            model
                .split_once('/')
                .is_some_and(|(prefix, _)| catalog.has_provider(prefix))
        };
        let preferred = provider
            .zip(model)
            .filter(|(_, model)| !catalog.has_role(model) && !names_provider(model))
            .map(|(provider, model)| format!("{provider}/{model}"))
            .filter(|selector| catalog.find(Some(selector)).is_ok());
        let loaded = catalog
            .load(preferred.as_deref().or(model), self.epochs.cloned())
            .map_err(|error| self.catalog.problem(&error))?;

        let profile = &loaded.profile;
        let endpoint = self.endpoint_for(&TargetProvider::Catalog(profile.provider_id.clone()))?;
        let endpoint_url = endpoint.map_or_else(
            || profile.endpoint_url.clone(),
            |endpoint| match profile.api_kind {
                oms_provider_openai::OpenAiApiKind::ChatCompletions => {
                    oms_provider_openai::resolve_chat_completions_endpoint(endpoint)
                }
                oms_provider_openai::OpenAiApiKind::Responses => {
                    oms_provider_openai::resolve_responses_endpoint(endpoint)
                }
                oms_provider_openai::OpenAiApiKind::CodexResponses => {
                    oms_provider_openai::resolve_codex_responses_endpoint(endpoint)
                }
            },
        );
        let model_effort = non_empty(Some(&profile.thinking_effort)).map(str::to_owned);
        let target = Target {
            spec: ResolvedProviderSpec {
                kind: ProviderKind::OpenAi,
                provider_id: profile.provider_id.clone(),
                model_id: profile.model_id.clone(),
                display_name: profile.display_name.clone(),
                endpoint_url,
                thinking_effort: self.effort(model_effort.as_deref()),
                context_window_tokens: profile.context_window_tokens,
                source: "~/.oms/agent/models.yml".to_owned(),
                from_oms_catalog: true,
            },
            model_effort,
            endpoint: endpoint.map(str::to_owned),
            catalog_endpoint: Some(profile.endpoint_url.clone()),
        };
        Ok(ResolvedTarget {
            target,
            catalog_model: Some(Box::new(loaded)),
        })
    }

    /// Load the model of `target` again, if it is one of the catalog.
    fn load_pinned(&self, target: &Target) -> OmsResult<Option<Box<LoadedLiveModelProfile>>> {
        let spec = &target.spec;
        if !spec.from_oms_catalog {
            return Ok(None);
        }
        let selector = format!("{}/{}", spec.provider_id, spec.model_id);
        let loaded = self
            .catalog
            .required()
            .and_then(|catalog| {
                catalog
                    .load(Some(&selector), self.epochs.cloned())
                    .map_err(|error| self.catalog.problem(&error))
            })
            .map_err(|error| {
                format!("the session runs on `{selector}`, which cannot be used any more: {error}")
            })?;
        let profile = &loaded.profile;
        // A role in the catalog can have this name too.
        let is_same_model =
            profile.provider_id == spec.provider_id && profile.model_id == spec.model_id;
        if !is_same_model || target.catalog_endpoint.as_ref() != Some(&profile.endpoint_url) {
            return Err(format!(
                "the session runs on `{selector}`, and the catalog in `~/.oms/agent` now has another model or server for it; choose the model again, or start a new session"
            ));
        }
        Ok(Some(Box::new(loaded)))
    }
}

/// Without the module the catalog cannot be used.
#[cfg(not(feature = "provider-openai"))]
impl Resolver<'_> {
    fn named_catalog(&self, _: Option<&str>, _: Option<&str>) -> OmsResult<ResolvedTarget> {
        self.catalog.require_none()?;
        Err(modules::format_enable_hint("provider-openai", None))
    }

    /// Prompts for the servers in a catalog must not go to a provider that nobody has named.
    fn implicit_catalog(
        &self,
        _: Option<&str>,
        _: Option<&str>,
    ) -> OmsResult<Option<ResolvedTarget>> {
        self.catalog.require_none().map(|()| None)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use super::*;
    use crate::{mesh_options::MeshOptions, providers::Routing};

    /// A directory for a catalog, removed at the end of the test.
    struct AgentDir(PathBuf);

    impl AgentDir {
        fn new(label: &str) -> Self {
            let name = format!("oms-next-routing-{label}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// With the model `mine` of the provider `own`, which has `key` as its line for the key.
        fn with_catalog(label: &str, key: &str) -> Self {
            let dir = Self::new(label);
            let models = format!(
                "providers:\n  own:\n    baseUrl: https://own.example/v1\n{key}    models:\n      - id: mine\n"
            );
            fs::write(dir.0.join("models.yml"), models).unwrap();
            dir
        }
    }

    impl Drop for AgentDir {
        fn drop(&mut self) {
            // A failed test has already reported its own problem.
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn options(dir: &Path, provider: Option<&str>, model: Option<&str>) -> RuntimeLaunchOptions {
        RuntimeLaunchOptions {
            workspace: dir.to_owned(),
            data_dir: dir.to_owned(),
            explicit_data_dir: true,
            session_id: None,
            branch_id: None,
            require_existing_session: false,
            provider_override: provider.map(str::to_owned),
            model_override: model.map(str::to_owned),
            endpoint_override: None,
            thinking_effort_override: None,
            routing: Routing::default(),
            tools_override: None,
            memory_override: None,
            observer_override: None,
            mode_override: None,
            goal_override: None,
            goal_budget: crate::runtime_stack::GoalLaunchBudget::default(),
            auto_approve: false,
            approval_mode_override: None,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: Some(dir.to_owned()),
            mesh: MeshOptions::default(),
        }
    }

    #[cfg(any(feature = "provider-anthropic", feature = "provider-openai"))]
    fn config(provider: Option<&str>, model: Option<&str>) -> OmsNextConfig {
        OmsNextConfig {
            default_provider: provider.map(str::to_owned),
            default_model: model.map(str::to_owned),
            ..OmsNextConfig::default()
        }
    }

    #[cfg(any(feature = "provider-anthropic", feature = "provider-openai"))]
    fn resolve(
        dir: &AgentDir,
        cfg: &OmsNextConfig,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> OmsResult<ResolvedProviderSpec> {
        resolve_target(cfg, &options(&dir.0, provider, model), None)
            .map(|resolved| resolved.target.spec)
    }

    #[cfg(feature = "provider-anthropic")]
    #[test]
    fn the_configured_endpoint_gets_only_requests_of_the_configured_provider() {
        const PROXY: &str = "proxy.example";
        let dir = AgentDir::new("endpoint");
        let cfg = |provider, model| OmsNextConfig {
            endpoint_override: Some(format!("https://{PROXY}")),
            ..config(provider, model)
        };
        let endpoint = |cfg: &OmsNextConfig, provider, model| {
            resolve(&dir, cfg, provider, model).unwrap().endpoint_url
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

        let same = cfg(Some("claude"), None);
        assert!(endpoint(&same, None, None).contains(PROXY));
        assert!(endpoint(&same, Some("anthropic"), Some("other")).contains(PROXY));
        // Nothing says which provider this endpoint is for.
        assert!(endpoint(&cfg(None, None), Some("anthropic"), None).contains(PROXY));
    }

    /// Prompts for the servers in the catalog must not reach `OpenAI` or another provider.
    #[cfg(feature = "provider-openai")]
    #[test]
    fn a_catalog_that_cannot_be_used_is_not_passed_over() {
        let default = config(None, None);
        let with_model = config(None, Some("mine"));
        let with_openai = config(Some("openai"), None);
        let with_catalog = config(Some("oms-catalog"), None);

        let no_key = AgentDir::with_catalog("no-key", "");
        let number = AgentDir::with_catalog("number", "    apiKey: 12345678\n");
        for dir in [&no_key, &number] {
            for (cfg, model) in [
                (&default, None),
                (&default, Some("mine")),
                (&with_model, None),
                (&with_catalog, Some("mine")),
                (&with_openai, Some("oms-catalog/mine")),
            ] {
                let error = resolve(dir, cfg, None, model).unwrap_err();
                assert!(error.contains("apiKey"), "{error}");
            }
            // Here the user named OpenAI.
            for (cfg, provider, model, model_id) in [
                (&default, Some("openai"), Some("gpt-5"), "gpt-5"),
                (&default, None, Some("openai/gpt-5"), "gpt-5"),
                (&with_openai, None, Some("gpt-5"), "gpt-5"),
                (&with_openai, None, Some("mine"), "mine"),
            ] {
                let spec = resolve(dir, cfg, provider, model).unwrap();
                assert!(!spec.from_oms_catalog);
                assert_eq!(spec.model_id, model_id);
            }
        }

        let usable = AgentDir::with_catalog("usable", "    apiKey: \"sk-own-0123456789\"\n");
        for model in [
            None,
            Some("mine"),
            Some("own/mine"),
            Some("oms-catalog/mine"),
        ] {
            let spec = resolve(&usable, &default, None, model).unwrap();
            assert!(spec.from_oms_catalog, "{model:?}");
            assert!(spec.endpoint_url.starts_with("https://own.example/"));
        }
        assert!(resolve(&usable, &default, None, Some("typo")).is_err());
        let error = resolve(&usable, &default, Some("openai"), Some("oms-catalog/mine"));
        assert!(error.unwrap_err().contains("leave the provider out"));
    }

    #[cfg(feature = "provider-openai")]
    #[test]
    fn a_catalog_that_vanishes_changes_neither_the_key_nor_the_target() {
        let dir = AgentDir::with_catalog("vanishes", "    apiKey: \"sk-own-0123456789\"\n");
        let cfg = config(None, None);
        let mut opts = options(&dir.0, None, None);
        let resolved = resolve_target(&cfg, &opts, None).unwrap();
        fs::remove_file(dir.0.join("models.yml")).unwrap();

        // The build gets the key that was read together with the server.
        let loaded = resolved.catalog_model.unwrap();
        assert_eq!(loaded.protected_secret.literal, b"sk-own-0123456789");
        assert_eq!(
            loaded.profile.endpoint_url,
            resolved.target.spec.endpoint_url
        );

        opts.routing.pin(resolved.target);
        let error = resolve_target(&cfg, &opts, None).unwrap_err();
        assert!(error.contains("`own/mine`"), "{error}");
    }

    #[cfg(not(feature = "provider-openai"))]
    #[test]
    fn a_catalog_stops_a_build_that_cannot_use_it_unless_a_provider_is_named() {
        let dir = AgentDir::with_catalog("lean", "");
        let cfg = OmsNextConfig::default();
        for model in [None, Some("mine")] {
            let error = resolve_target(&cfg, &options(&dir.0, None, model), None).unwrap_err();
            assert!(
                error.contains("`provider-openai` is not enabled"),
                "{error}"
            );
        }
        #[cfg(feature = "provider-ollama")]
        assert!(resolve_target(&cfg, &options(&dir.0, Some("ollama"), None), None).is_ok());
    }
}
