//! Choosing another provider or model than the one that a session has now.

use super::{
    ProviderKind,
    choice::{Choice, Named, Origin},
    model_target::parse_model_target,
    resolution::{Resolver, resolve_target},
    target::TargetProvider,
};
use crate::{
    config::{OmsNextConfig, OmsResult},
    runtime_stack::RuntimeLaunchOptions,
};

/// Choose a provider by its name, with its model in the config or else its default one, and pin it
/// in `opts`.
#[cfg(feature = "frontend-tui")]
pub(crate) fn choose_provider(
    cfg: &OmsNextConfig,
    opts: &mut RuntimeLaunchOptions,
    name: &str,
) -> OmsResult<()> {
    pin_choice(cfg, opts, Choice::read(Some(name), None, Origin::User)?)
}

/// Choose the model that `target` names as `[provider/]model[:effort]`, and pin it in `opts`.
/// Without a provider in `target`, the one in use stays if it can have the model. Returns the
/// effort, if there is one in `target`.
#[cfg(any(feature = "frontend-tui", feature = "frontend-acp", feature = "mesh"))]
pub(crate) fn choose_model(
    cfg: &OmsNextConfig,
    opts: &mut RuntimeLaunchOptions,
    target: &str,
) -> OmsResult<Option<String>> {
    choose_model_of(cfg, opts, None, target)
}

/// Like `choose_model`, for a client that can name the provider apart from the model.
pub(crate) fn choose_model_of(
    cfg: &OmsNextConfig,
    opts: &mut RuntimeLaunchOptions,
    provider: Option<&str>,
    target: &str,
) -> OmsResult<Option<String>> {
    let choice = Choice::read(provider, Some(target), Origin::User)?;
    let (_, _, effort) = parse_model_target(target);
    if effort.is_some() {
        opts.thinking_effort_override.clone_from(&effort);
    }
    pin_choice(cfg, opts, choice)?;
    Ok(effort)
}

fn pin_choice(
    cfg: &OmsNextConfig,
    opts: &mut RuntimeLaunchOptions,
    mut asked: Choice<'_>,
) -> OmsResult<()> {
    let in_use = if let Some(target) = &opts.routing.pinned {
        Some(target.provider())
    } else {
        // Nothing has run yet. What would have run says whom the endpoint is for.
        let first = resolve_target(cfg, opts, None)
            .ok()
            .map(|resolved| resolved.target.provider());
        opts.routing.set_endpoint_owner(first.clone());
        first
    };
    let named_in_use = in_use.as_ref().map(TargetProvider::named).or_else(|| {
        let provider = opts.provider_override.as_deref();
        let model = opts.model_override.as_deref();
        Choice::read(provider, model, Origin::User).ok()?.named()
    });
    // The models of OpenRouter have the names of other providers in front.
    let openrouter = Some(Named::Direct(ProviderKind::OpenRouter));
    if asked.provider.is_none() && named_in_use == openrouter {
        asked.provider = openrouter;
    }
    let catalog_provider = match &in_use {
        Some(TargetProvider::Catalog(id)) => Some(id.as_str()),
        Some(TargetProvider::Direct(_)) | None => None,
    };

    let mut resolver = Resolver::new(cfg, opts, None)?;
    // Another model alone is no reason to leave the server. The config can have another one now.
    resolver.keeps_server = asked.model.is_some();
    let base = named_in_use.or(resolver.config_provider);
    let target = resolver.resolve(&asked, base, catalog_provider)?.target;
    opts.routing.pin(target);
    Ok(())
}
