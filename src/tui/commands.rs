//! Slash commands that the runtime worker executes.

use oms_frontend_tui::{InteractiveRuntimeUpdate, NoticeLevel, ThinkingEffort};
use tokio::sync::watch;

use super::{
    LEAN_CORE_MODEL_LABEL, OFFLINE_MODEL_LABEL, TuiWorkerState,
    live_stack::hot_swap_stack,
    notices::{send_multiline_notice, send_notice},
    reports::{
        handle_beads_command, handle_board_command, handle_doctor_command, handle_memory_command,
        handle_status_command, handle_tools_command,
    },
    wait_for_shutdown,
};
use crate::{
    config::{CONFIG_HOME_UNKNOWN, ExecutionModeChoice, OmsNextConfig, default_config_path},
    modules::format_enable_hint,
    providers::{
        ProviderKind, discover_provider_statuses, parse_model_target_for_provider, provider_name,
        spec_supports_thinking_effort,
    },
    runtime_stack::scrub_with_redactor,
};

/// Returns `true` if shutdown was signaled while executing a runtime slash command.
pub(super) async fn handle_runtime_command(
    state: &mut TuiWorkerState,
    raw_cmd: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let trimmed = raw_cmd.trim();

    if let Some(pref_rest) = trimmed.strip_prefix("__pref:") {
        handle_preference_sync(state, pref_rest).await;
        return false;
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let arg = parts.next().map_or("", str::trim);

    match cmd.as_str() {
        "/model" => Box::pin(handle_model_command(state, arg, shutdown_rx)).await,
        "/provider" | "/providers" => {
            Box::pin(handle_provider_command(state, arg, shutdown_rx)).await
        }
        "/tools" => {
            handle_tools_command(state).await;
            false
        }
        "/memory" => {
            handle_memory_command(state, arg).await;
            false
        }
        "/beads" => {
            handle_beads_command(state).await;
            false
        }
        "/board" => {
            handle_board_command(state).await;
            false
        }
        "/mode" => Box::pin(handle_mode_command(state, arg, shutdown_rx)).await,
        "/plan" => {
            let current_mode = active_mode(state);
            let next_mode = if current_mode == ExecutionModeChoice::Plan {
                ExecutionModeChoice::Normal
            } else {
                ExecutionModeChoice::Plan
            };
            Box::pin(switch_mode(state, next_mode, shutdown_rx)).await
        }
        "/goal" => Box::pin(handle_goal_command(state, arg, shutdown_rx)).await,
        "/compact" => {
            handle_compact_command(state).await;
            false
        }
        "/btw" => handle_btw_command(state, arg, shutdown_rx).await,
        "/doctor" => {
            handle_doctor_command(state).await;
            false
        }
        "/status" | "/session" => {
            handle_status_command(state).await;
            false
        }
        _ => {
            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "CMD",
                &format!("Unhandled runtime command `{trimmed}`"),
            )
            .await;
            false
        }
    }
}

/// Persist ONLY `.theme` and `.composer_shape` back to the exact active config path
/// (`config_path`, or `default_config_path()` only if `config_path.is_none()`), never
/// clobbering default config when `--config` was used and never persisting transient session
/// mode/model overrides.
async fn handle_preference_sync(state: &mut TuiWorkerState, pref_rest: &str) {
    let mut parts = pref_rest.splitn(2, ':');
    let Some(theme_raw) = parts.next() else {
        return;
    };
    let Some(shape_raw) = parts.next() else {
        return;
    };
    let new_theme = theme_raw.trim();
    let new_shape = shape_raw.trim();

    if !new_theme.is_empty() {
        state.cfg.theme = new_theme.to_owned();
    }
    if !new_shape.is_empty() {
        state.cfg.composer_shape = new_shape.to_owned();
    }

    let Some(target_path) = state.config_path.clone().or_else(default_config_path) else {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "PREFS",
            &format!(
                "Applied UI theme/shape in memory, but cannot resolve config path ({CONFIG_HOME_UNKNOWN})."
            ),
        )
        .await;
        return;
    };

    let mut disk_cfg = match OmsNextConfig::load_from_path(&target_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "PREFS",
                &format!(
                    "Applied UI theme/shape in memory, but failed reading `{}`: {err}",
                    target_path.display()
                ),
            )
            .await;
            return;
        }
    };

    if !new_theme.is_empty() {
        disk_cfg.theme = new_theme.to_owned();
    }
    if !new_shape.is_empty() {
        disk_cfg.composer_shape = new_shape.to_owned();
    }

    if let Err(err) = disk_cfg.save_to_path(&target_path) {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "PREFS",
            &format!(
                "Applied UI theme/shape in memory, but failed saving `{}`: {err}",
                target_path.display()
            ),
        )
        .await;
    }
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
async fn handle_model_command(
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

async fn handle_provider_command(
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

async fn handle_mode_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let mode = active_mode(state);
        let mw_note = if cfg!(feature = "middleware-core") {
            "middleware-core compiled"
        } else {
            "middleware-core not compiled (enable for Plan/Explore gates)"
        };
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODE",
            &format!(
                "Active mode: {} · Valid: normal, plan, explore · {mw_note}",
                mode.as_str()
            ),
        )
        .await;
        return false;
    }

    let Some(next_mode) = ExecutionModeChoice::parse(arg) else {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODE",
            &format!("Unknown mode `{arg}`. Valid modes: normal, plan, explore"),
        )
        .await;
        return false;
    };

    Box::pin(switch_mode(state, next_mode, shutdown_rx)).await
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
async fn switch_mode(
    state: &mut TuiWorkerState,
    next_mode: ExecutionModeChoice,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let mut next_cfg = state.cfg.clone();
    next_cfg.mode = next_mode;
    let mut next_opts = state.opts.clone();
    next_opts.mode_override = Some(next_mode);

    if state.active.is_some() {
        return hot_swap_stack(state, next_cfg, next_opts, None, "MODE", shutdown_rx).await;
    }

    state.cfg = next_cfg;
    state.opts = next_opts;
    let status = if state.offline {
        format!("offline ({})", next_mode.as_str())
    } else {
        format!("lean core ({})", next_mode.as_str())
    };
    let _ = state
        .update_tx
        .send(InteractiveRuntimeUpdate::ChromeUpdate {
            model_label: None,
            thinking_effort: None,
            context_window_tokens: None,
            status_label: Some(status),
        })
        .await;
    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "MODE",
        &format!("Execution mode set to `{}`", next_mode.as_str()),
    )
    .await;
    false
}

/// Set or clear the active session goal, hot-rebuilding the live stack so the goal is
/// injected cleanly into `system_instructions`.
async fn handle_goal_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let msg = match &state.opts.goal_override {
            Some(goal) => format!("Active session goal: {goal}"),
            None => {
                "No session goal set. Usage: `/goal <description>` or `/goal clear`.".to_owned()
            }
        };
        send_notice(&state.update_tx, NoticeLevel::Warning, "GOAL", &msg).await;
        return false;
    }

    let clearing = matches!(arg.to_ascii_lowercase().as_str(), "clear" | "none" | "off");
    let next_goal = if clearing { None } else { Some(arg.to_owned()) };

    let mut next_opts = state.opts.clone();
    next_opts.goal_override.clone_from(&next_goal);

    if state.active.is_some() {
        let shutdown = hot_swap_stack(
            state,
            state.cfg.clone(),
            next_opts,
            None,
            "GOAL",
            shutdown_rx,
        )
        .await;
        // After a failed switch the old goal is still in use, and the user has seen the error.
        if !shutdown && state.active.is_some() && state.opts.goal_override == next_goal {
            let msg = match &next_goal {
                Some(goal) => format!("Active session goal applied to runtime context: {goal}"),
                None => "Cleared active session goal from runtime context.".to_owned(),
            };
            send_notice(&state.update_tx, NoticeLevel::Warning, "GOAL", &msg).await;
        }
        return shutdown;
    }

    state.opts = next_opts;
    let msg = match &next_goal {
        Some(goal) => format!("Session goal set: {goal}"),
        None => "Cleared active session goal.".to_owned(),
    };
    send_notice(&state.update_tx, NoticeLevel::Warning, "GOAL", &msg).await;
    false
}

/// Run Verus-verified `SessionCoordinator::compact_session` and report exact token/message
/// counts, applied Shake stage, and continuation invalidation.
async fn handle_compact_command(state: &mut TuiWorkerState) {
    let Some(live) = state.active.as_mut() else {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "COMPACT",
            "No active live session to compact.",
        )
        .await;
        return;
    };

    let context_limit = live.stack.provider_spec.context_window_tokens.max(1);
    match live.stack.coordinator.compact_session(context_limit).await {
        Ok(res) => {
            let drained = live
                .stack
                .coordinator
                .drain_pending_retention()
                .await
                .unwrap_or(0);
            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "COMPACT",
                &format!(
                    "Session #{} · tokens {} -> {} · messages {} -> {} · stage={} · continuation_invalidated={} · retention_flushed={}",
                    live.stack.session_id.as_u64(),
                    res.before_tokens,
                    res.after_tokens,
                    res.messages_before,
                    res.messages_after,
                    res.stage_applied,
                    res.continuation_invalidated,
                    drained
                ),
            )
            .await;
        }
        Err(err) => {
            let clean = scrub_with_redactor(&live.stack.redactor, &err.to_string());
            send_notice(
                &state.update_tx,
                NoticeLevel::Error,
                "COMPACT",
                &format!("Compaction failed: {clean}"),
            )
            .await;
        }
    }
}

/// Execute a read-only `/btw <question>` side query via
/// `SessionCoordinator::run_side_question` without touching transcript, continuation, or retention.
/// The journal records that a request was sent.
async fn handle_btw_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "BTW",
            "Usage: `/btw <side question>` (answered without modifying session transcript, continuation, or memory).",
        )
        .await;
        return false;
    }

    let Some(live) = state.active.as_mut() else {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "BTW",
            "No active live provider to answer `/btw` side question.",
        )
        .await;
        return false;
    };

    let res = tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown_rx) => return true,
        ans = live.stack.coordinator.run_side_question(arg) => ans,
    };

    match res {
        Ok(answer) => {
            let text = if answer.trim().is_empty() {
                "(empty response)".to_owned()
            } else {
                answer
            };
            send_multiline_notice(&state.update_tx, NoticeLevel::Warning, "BTW", &text).await;
        }
        Err(err) => {
            let clean = scrub_with_redactor(&live.stack.redactor, &err.to_string());
            send_notice(
                &state.update_tx,
                NoticeLevel::Error,
                "BTW",
                &format!("Side question failed: {clean}"),
            )
            .await;
        }
    }
    false
}

pub(super) fn active_mode(state: &TuiWorkerState) -> ExecutionModeChoice {
    state.active.as_ref().map_or_else(
        || state.opts.mode_override.unwrap_or(state.cfg.mode),
        |live| live.stack.mode,
    )
}
