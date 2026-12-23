//! Slash commands that the runtime worker executes.

use oms_frontend_tui::{InteractiveRuntimeUpdate, NoticeLevel};
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    model_commands::{handle_model_command, handle_provider_command},
    notices::{send_multiline_notice, send_notice},
    reports::{
        handle_beads_command, handle_board_command, handle_doctor_command, handle_memory_command,
        handle_status_command, handle_tools_command,
    },
    stack_switch::hot_swap_stack,
    wait_for_shutdown,
};
use crate::{
    config::{CONFIG_HOME_UNKNOWN, ExecutionModeChoice, OmsNextConfig, default_config_path},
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
