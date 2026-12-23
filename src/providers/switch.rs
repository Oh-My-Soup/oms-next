//! Choosing another provider or model than the one that a session has now.

use super::{ProviderKind, kind::provider_name, model_target::parse_model_target_for_provider};
use crate::{
    config::{OmsNextConfig, OmsResult},
    modules::format_enable_hint,
    runtime_stack::RuntimeLaunchOptions,
};

/// Choose a provider by its name. `current` is the one in use: an endpoint belongs to the provider
/// that it was given for.
pub(crate) fn choose_provider(
    cfg: &mut OmsNextConfig,
    opts: &mut RuntimeLaunchOptions,
    name: &str,
    current: Option<&str>,
) {
    if current != Some(name) {
        opts.endpoint_override = None;
        cfg.endpoint_override = None;
    }
    opts.provider_override = Some(name.to_owned());
}

/// Choose the model that `target` names as `[provider/]model[:effort]`. Returns the effort, if
/// there is one in it.
///
/// Fails if the provider is not in this build.
pub(crate) fn choose_model(
    cfg: &mut OmsNextConfig,
    opts: &mut RuntimeLaunchOptions,
    target: &str,
    current: Option<&str>,
) -> OmsResult<Option<String>> {
    // When the active provider is OpenRouter (whose model IDs routinely carry vendor
    // prefixes like `anthropic/claude-sonnet-4`), preserve distinct vendor prefixes and strip
    // ONLY a matching `openrouter/` outer prefix.
    let explicit =
        (current == Some(ProviderKind::OpenRouter.as_str())).then_some(ProviderKind::OpenRouter);
    let (kind, model_id, effort) = parse_model_target_for_provider(target, explicit);
    if let Some(kind) = kind {
        if !kind.is_compiled() {
            return Err(format_enable_hint(kind.feature_name(), None));
        }
        choose_provider(cfg, opts, provider_name(kind, target), current);
    }
    opts.model_override = Some(if model_id.is_empty() {
        kind.map_or_else(|| target.to_owned(), |kind| kind.default_model().to_owned())
    } else {
        model_id
    });
    if effort.is_some() {
        opts.thinking_effort_override.clone_from(&effort);
    }
    Ok(effort)
}
