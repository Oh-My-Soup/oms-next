//! Slash commands that choose the provider, the model and its reasoning effort.

use oms_frontend_tui::{SettingChange, SettingKey, ThinkingEffort};
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    settings::{SettingChanges, apply_setting_changes},
    stack_switch::{StackChange, StackStart, hot_swap_stack, show_no_runtime},
    ui::grouped,
};
use crate::{
    modules::format_enable_hint,
    providers::{
        ProviderKind, ProviderStatus, ResolvedProviderSpec, discover_provider_statuses,
        parse_model_target_for_provider, provider_name, spec_supports_thinking_effort,
    },
};

pub(super) async fn handle_model_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        state.ui.info("MODEL", model_overview(state)).await;
        return false;
    }
    // `Shift+Tab` in the interface sends this too.
    if let Some(effort) = ThinkingEffort::parse(arg) {
        return switch_effort(state, effort, shutdown_rx).await;
    }

    let previous = current_provider(state);
    // When the active provider is OpenRouter (whose model IDs routinely carry vendor
    // prefixes like `anthropic/claude-sonnet-4`), preserve distinct vendor prefixes and strip
    // ONLY a matching `openrouter/` outer prefix.
    let explicit_for_parse =
        (previous == Some(ProviderKind::OpenRouter.as_str())).then_some(ProviderKind::OpenRouter);
    let (parsed_kind, model_id, parsed_effort) =
        parse_model_target_for_provider(arg, explicit_for_parse);
    if let Some(kind) = parsed_kind.filter(|kind| !kind.is_compiled()) {
        state
            .ui
            .warning("MODEL", format_enable_hint(kind.feature_name(), None))
            .await;
        return false;
    }

    let mut change = StackChange::none(state);
    if let Some(kind) = parsed_kind {
        choose_provider(&mut change, provider_name(kind, arg), previous);
    }
    change.opts.model_override = Some(if model_id.is_empty() {
        parsed_kind.map_or_else(|| arg.to_owned(), |kind| kind.default_model().to_owned())
    } else {
        model_id
    });
    if let Some(effort) = parsed_effort.as_deref().and_then(ThinkingEffort::parse) {
        change.opts.thinking_effort_override = Some(effort.as_str().to_owned());
        change.effort = Some(effort);
    }
    switch_model(state, change, "MODEL", shutdown_rx).await
}

/// The name of a model, with its IDs unless they are the name.
pub(super) fn model_name(spec: &ResolvedProviderSpec) -> String {
    let id = format!("{}/{}", spec.provider_id, spec.model_id);
    if spec.display_name == id {
        id
    } else {
        format!("{} ({id})", spec.display_name)
    }
}

fn model_overview(state: &TuiWorkerState) -> String {
    let active = match &state.active {
        Some(live) => {
            let spec = &live.stack.provider_spec;
            format!(
                "Model: {}\nEffort: {} · context window: {} tokens · selected by: {}",
                model_name(spec),
                state.current_effort.as_str(),
                grouped(spec.context_window_tokens),
                spec.source
            )
        }
        None => format!(
            "Model: none ({}) · effort: {}",
            state.idle_label(),
            state.current_effort.as_str()
        ),
    };
    let ready: Vec<String> = provider_statuses(state)
        .into_iter()
        .filter(|status| status.compiled && status.configured)
        .map(|status| format!("{} ({})", status.kind.as_str(), status.default_model))
        .collect();
    let ready = if ready.is_empty() {
        "none, see `/provider`".to_owned()
    } else {
        ready.join(", ")
    };
    format!(
        "{active}\nProviders that are ready: {ready}\nSwitch with `/model <model>`, `/model <provider>/<model>` or `/model <effort>`."
    )
}

fn provider_statuses(state: &TuiWorkerState) -> Vec<ProviderStatus> {
    discover_provider_statuses(state.opts.oms_agent_dir.as_deref())
}

/// Use another provider. An endpoint belongs to the provider that it was given for.
fn choose_provider(change: &mut StackChange, name: &str, previous: Option<&str>) {
    if previous != Some(name) {
        change.opts.endpoint_override = None;
        change.cfg.endpoint_override = None;
    }
    change.opts.provider_override = Some(name.to_owned());
}

async fn switch_model(
    state: &mut TuiWorkerState,
    change: StackChange,
    code: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    match hot_swap_stack(state, change, code, shutdown_rx).await {
        StackStart::Running => {}
        StackStart::Failed(_) => return false,
        StackStart::ShuttingDown => return true,
    }
    if let Some(live) = &state.active {
        let text = format!(
            "Now using {} with effort {}.",
            model_name(&live.stack.provider_spec),
            state.current_effort.as_str()
        );
        state.ui.success(code, text).await;
    }
    false
}

/// Show the reasoning effort, or change it for this run. With `save` it also goes into the config.
pub(super) async fn handle_effort_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "EFFORT";
    let levels = SettingKey::ThinkingEffort.choices();
    if arg.is_empty() {
        let current = state.current_effort.as_str();
        let mut lines = vec![format!("Effort: {current}")];
        lines.extend(levels.iter().map(|level| {
            let mark = if level.value == current { "▸" } else { " " };
            format!("{mark} {:<8} {}", level.value, level.description)
        }));
        lines.push(
            "`/effort <level>` changes it for now, and `/effort <level> save` also in the config."
                .to_owned(),
        );
        state.ui.info(CODE, lines.join("\n")).await;
        return false;
    }

    let mut words = arg.split_whitespace();
    let effort = words.next().and_then(ThinkingEffort::parse);
    match (effort, words.next(), words.next()) {
        (Some(effort), None, None) => switch_effort(state, effort, shutdown_rx).await,
        (Some(effort), Some(word), None) if word.eq_ignore_ascii_case("save") => {
            let change = SettingChange {
                number: state.applied_change,
                value: effort.as_str().to_owned(),
            };
            let changes = SettingChanges::new(SettingKey::ThinkingEffort, change);
            let is_ending = Box::pin(apply_setting_changes(state, changes, shutdown_rx)).await;
            warn_if_effort_is_ignored(state).await;
            is_ending
        }
        _ => {
            let names: Vec<&str> = levels.iter().map(|level| level.value).collect();
            state
                .ui
                .warning(
                    CODE,
                    format!(
                        "There is no effort `{arg}`. It is one of {}, with `save` behind it to keep it.",
                        names.join(", ")
                    ),
                )
                .await;
            false
        }
    }
}

/// Use another effort until the program ends. The new runtime sends it to the model.
async fn switch_effort(
    state: &mut TuiWorkerState,
    effort: ThinkingEffort,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "EFFORT";
    let mut change = StackChange::none(state);
    change.opts.thinking_effort_override = Some(effort.as_str().to_owned());
    change.effort = Some(effort);
    if state.active.is_some() {
        match hot_swap_stack(state, change, CODE, shutdown_rx).await {
            StackStart::Running => {}
            StackStart::Failed(_) => return false,
            StackStart::ShuttingDown => return true,
        }
    } else {
        state.opts = change.opts;
        state.current_effort = effort;
        show_no_runtime(state).await;
    }
    state
        .ui
        .success(CODE, format!("Effort is now {}.", effort.as_str()))
        .await;
    warn_if_effort_is_ignored(state).await;
    false
}

async fn warn_if_effort_is_ignored(state: &TuiWorkerState) {
    let Some(live) = &state.active else {
        return;
    };
    let spec = &live.stack.provider_spec;
    if !spec_supports_thinking_effort(spec) {
        let text = format!(
            "{} has no reasoning effort, so this changes nothing for it.",
            spec.display_name
        );
        state.ui.warning("EFFORT", text).await;
    }
}

/// The name of the provider in use, or of the one that the user chose while none runs.
fn current_provider(state: &TuiWorkerState) -> Option<&'static str> {
    if let Some(live) = &state.active {
        return Some(live.stack.provider_spec.provider_name());
    }
    let chosen = state.opts.provider_override.as_deref()?;
    Some(provider_name(ProviderKind::parse(chosen)?, chosen))
}

pub(super) async fn handle_provider_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "PROVIDER";
    if arg.is_empty() {
        state.ui.info(CODE, provider_overview(state)).await;
        return false;
    }

    let Some(kind) = ProviderKind::parse(arg) else {
        let names: Vec<&str> = ProviderKind::ALL.iter().map(|kind| kind.as_str()).collect();
        let text = format!(
            "There is no provider `{arg}`. The providers are {}.",
            names.join(", ")
        );
        state.ui.warning(CODE, text).await;
        return false;
    };
    if !kind.is_compiled() {
        state
            .ui
            .warning(CODE, format_enable_hint(kind.feature_name(), None))
            .await;
        return false;
    }

    let previous = current_provider(state);
    let name = provider_name(kind, arg);
    let mut change = StackChange::none(state);
    choose_provider(&mut change, name, previous);
    // The catalog names its own default model.
    change.opts.model_override = (name == kind.as_str()).then(|| kind.default_model().to_owned());
    switch_model(state, change, CODE, shutdown_rx).await
}

fn provider_overview(state: &TuiWorkerState) -> String {
    let active = state
        .active
        .as_ref()
        .map_or("none", |live| live.stack.provider_spec.provider_id.as_str());
    let statuses = provider_statuses(state);
    let mut lines = vec![format!("Provider: {active}")];
    lines.extend(statuses.iter().map(|status| {
        let readiness = match (status.compiled, status.configured) {
            (true, true) => "ready".to_owned(),
            (true, false) => match status.env_hints.first() {
                Some(hint) => format!("needs {hint}"),
                None => "needs credentials".to_owned(),
            },
            (false, _) => "not in this build".to_owned(),
        };
        format!("  {:<12} {readiness}", status.kind.as_str())
    }));
    lines.push("Switch with `/provider <name>`.".to_owned());
    if statuses.iter().any(|status| !status.compiled) {
        lines.push(
            "Add one to this build with `oms-next module enable provider-<name> && oms-next module apply`."
                .to_owned(),
        );
    }
    lines.join("\n")
}
