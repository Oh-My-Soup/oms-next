//! Slash commands that choose the provider, the model and its reasoning effort.

use oms_frontend_tui::{InteractiveRuntimeUpdate, NoticeLevel, ThinkingEffort};
use tokio::sync::watch;

use super::{
    LEAN_CORE_MODEL_LABEL, OFFLINE_MODEL_LABEL, TuiWorkerState,
    notices::{send_multiline_notice, send_notice},
    stack_switch::hot_swap_stack,
};
use crate::{
    modules::format_enable_hint,
    providers::{
        ProviderKind, discover_provider_statuses, parse_model_target_for_provider, provider_name,
        spec_supports_thinking_effort,
    },
};

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
pub(super) async fn handle_model_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let statuses = discover_provider_statuses(state.opts.oms_agent_dir.as_deref());
        let ready: Vec<String> = statuses
            .iter()
            .filter(|status| status.compiled && status.configured)
            .map(|status| format!("{} ({})", status.kind.as_str(), status.default_model))
            .collect();
        let active_summary = match &state.active {
            Some(live) => format!(
                "Active: {} ({}/{}) · effort={} · ctx={} · source={}",
                live.stack.provider_spec.display_name,
                live.stack.provider_spec.provider_id,
                live.stack.provider_spec.model_id,
                state.current_effort.as_str(),
                live.stack.provider_spec.context_window_tokens,
                live.stack.provider_spec.source
            ),
            None => format!(
                "Active: none ({}) · effort={}",
                if state.offline {
                    OFFLINE_MODEL_LABEL
                } else {
                    LEAN_CORE_MODEL_LABEL
                },
                state.current_effort.as_str()
            ),
        };
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODEL",
            &active_summary,
        )
        .await;
        let ready_summary = if ready.is_empty() {
            "Ready providers: none (run `/provider` or `oms-next init`)".to_owned()
        } else {
            format!("Ready providers: {}", ready.join(", "))
        };
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODEL",
            &ready_summary,
        )
        .await;
        return false;
    }

    // `/model <effort>` (including routed `Shift+Tab`) updates `thinking_effort_override`
    // AND hot-rebuilds the live runtime stack so the new effort is genuinely sent on the wire.
    if let Some(effort) = ThinkingEffort::parse(arg) {
        let mut next_cfg = state.cfg.clone();
        effort.as_str().clone_into(&mut next_cfg.thinking_effort);
        let mut next_opts = state.opts.clone();
        next_opts.thinking_effort_override = Some(effort.as_str().to_owned());

        if state.active.is_some() {
            let shutdown = hot_swap_stack(
                state,
                next_cfg,
                next_opts,
                Some(effort),
                "MODEL",
                shutdown_rx,
            )
            .await;
            if !shutdown {
                if let Some(live) = &state.active {
                    if !spec_supports_thinking_effort(&live.stack.provider_spec) {
                        send_notice(
                            &state.update_tx,
                            NoticeLevel::Warning,
                            "MODEL",
                            &format!(
                                "Note: active provider/model `{}` ignores reasoning effort `{}` on the wire.",
                                live.stack.provider_spec.display_name,
                                effort.as_str()
                            ),
                        )
                        .await;
                    }
                }
            }
            return shutdown;
        }

        state.current_effort = effort;
        state.cfg = next_cfg;
        state.opts = next_opts;
        let _ = state
            .update_tx
            .send(InteractiveRuntimeUpdate::ChromeUpdate {
                model_label: None,
                thinking_effort: Some(effort),
                context_window_tokens: None,
                status_label: None,
            })
            .await;
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODEL",
            &format!("Thinking effort set to `{}`", effort.as_str()),
        )
        .await;
        return false;
    }

    let previous = current_provider(state);

    // When the active provider is OpenRouter (whose model IDs routinely carry vendor
    // prefixes like `anthropic/claude-sonnet-4`), preserve distinct vendor prefixes and strip
    // ONLY a matching `openrouter/` outer prefix.
    let explicit_for_parse =
        (previous == Some(ProviderKind::OpenRouter.as_str())).then_some(ProviderKind::OpenRouter);
    let (parsed_kind, model_id, parsed_effort) =
        parse_model_target_for_provider(arg, explicit_for_parse);
    if let Some(kind) = parsed_kind {
        if !kind.is_compiled() {
            send_multiline_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "MODULE",
                &format_enable_hint(kind.feature_name(), None),
            )
            .await;
            return false;
        }
    }

    let mut next_cfg = state.cfg.clone();
    let mut next_opts = state.opts.clone();
    if let Some(kind) = parsed_kind {
        let name = provider_name(kind, arg);
        if previous != Some(name) {
            next_opts.endpoint_override = None;
            next_cfg.endpoint_override = None;
        }
        next_opts.provider_override = Some(name.to_owned());
    }
    let resolved_model_arg = if model_id.is_empty() {
        parsed_kind.map_or_else(|| arg.to_owned(), |kind| kind.default_model().to_owned())
    } else {
        model_id
    };
    next_opts.model_override = Some(resolved_model_arg);

    let explicit_effort = parsed_effort.as_deref().and_then(ThinkingEffort::parse);
    if let Some(eff) = explicit_effort {
        eff.as_str().clone_into(&mut next_cfg.thinking_effort);
        next_opts.thinking_effort_override = Some(eff.as_str().to_owned());
    }

    hot_swap_stack(
        state,
        next_cfg,
        next_opts,
        explicit_effort,
        "MODEL",
        shutdown_rx,
    )
    .await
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
    if arg.is_empty() {
        let statuses = discover_provider_statuses(state.opts.oms_agent_dir.as_deref());
        let active_id = state
            .active
            .as_ref()
            .map_or("none", |live| live.stack.provider_spec.provider_id.as_str());

        let compiled_count = statuses.iter().filter(|status| status.compiled).count();
        let ready_count = statuses
            .iter()
            .filter(|status| status.compiled && status.configured)
            .count();

        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "PROVIDER",
            &format!(
                "Active: {active_id} · {compiled_count}/{} compiled · {ready_count} ready · Switch: /provider <name>",
                statuses.len()
            ),
        )
        .await;

        for chunk in statuses.chunks(3) {
            let line = chunk
                .iter()
                .map(|st| {
                    let badge = match (st.compiled, st.configured) {
                        (true, true) => "[compiled][ready]".to_owned(),
                        (true, false) => {
                            let hint = st.env_hints.first().map_or("unconfigured", String::as_str);
                            format!("[compiled][set {hint}]")
                        }
                        (false, _) => "[not compiled]".to_owned(),
                    };
                    format!("{} {badge}", st.kind.as_str())
                })
                .collect::<Vec<_>>()
                .join("  |  ");
            send_notice(&state.update_tx, NoticeLevel::Warning, "PROVIDER", &line).await;
        }

        if compiled_count < statuses.len() {
            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "PROVIDER",
                "Enable missing provider: `oms-next module enable provider-<name> && oms-next module apply`",
            )
            .await;
        }
        return false;
    }

    let Some(kind) = ProviderKind::parse(arg) else {
        let names = ProviderKind::ALL
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "PROVIDER",
            &format!("Unknown provider `{arg}`. Supported: {names}"),
        )
        .await;
        return false;
    };

    if !kind.is_compiled() {
        send_multiline_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODULE",
            &format_enable_hint(kind.feature_name(), None),
        )
        .await;
        return false;
    }

    let mut next_cfg = state.cfg.clone();
    let mut next_opts = state.opts.clone();
    let previous = current_provider(state);
    let name = provider_name(kind, arg);
    if previous != Some(name) {
        next_opts.endpoint_override = None;
        next_cfg.endpoint_override = None;
    }
    next_opts.provider_override = Some(name.to_owned());
    // The catalog names its own default model.
    next_opts.model_override = (name == kind.as_str()).then(|| kind.default_model().to_owned());

    hot_swap_stack(state, next_cfg, next_opts, None, "PROVIDER", shutdown_rx).await
}
