//! Additional TUI slash commands: `/retry`, `/restart`, `/notes`, `/forget-approvals`,
//! `/move` (`/cd`), `/modelpreset`, `/shake`, `/guided-goal`, `/prewalk`, `/loop`, and
//! opt-in extension slash commands (`/wt`, `/commit`, `/jobs`, `/schedule`, `/heartbeat`,
//! `/secrets`, `/trace`, `/advisor`, `/autolearn`, `/vibe`, `/skills`, `/dump`).

#![forbid(unsafe_code)]

use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use oms_contracts::{SessionNote, SessionNoteId};
use oms_frontend_tui::ThinkingEffort;
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    actions::ActionOutcome,
    actions_extra::handle_retry_action,
    commands::NO_RUNTIME,
    settings::config_path,
    stack_switch::{StackChange, StackStart, hot_swap_stack, show_no_runtime},
};
use crate::{
    config::{ExecutionModeChoice, OmsNextConfig},
    model_presets::{apply_preset_to_launch, parse_preset_spec, validate_preset_name},
    modules::format_enable_hint,
    providers::Routing,
    runtime_stack::scrub_with_redactor,
};

/// Result of attempting to dispatch a slash command in `commands_extra`.
pub(super) enum ExtraCommandResult {
    /// Command was not recognized here.
    Unknown,
    /// Command was handled; inner bool indicates whether the TUI is shutting down.
    Handled(bool),
    /// Command requested running a user prompt turn (e.g. `/retry` fallback).
    RunPrompt(String),
}

/// Dispatch extended slash commands cleanly outside `src/tui/commands.rs`.
pub(super) async fn handle_extra_command(
    state: &mut TuiWorkerState,
    name: &str,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ExtraCommandResult {
    match name {
        "/retry" => match handle_retry_action(state).await {
            ActionOutcome::Continue => ExtraCommandResult::Handled(false),
            ActionOutcome::RunPrompt(prompt) => ExtraCommandResult::RunPrompt(prompt),
            ActionOutcome::Ending => ExtraCommandResult::Handled(true),
        },
        "/restart" => {
            ExtraCommandResult::Handled(Box::pin(handle_restart_command(state, shutdown_rx)).await)
        }
        "/notes" => {
            handle_notes_command(state, arg).await;
            ExtraCommandResult::Handled(false)
        }
        "/forget-approvals" => {
            handle_forget_approvals_command(state).await;
            ExtraCommandResult::Handled(false)
        }
        "/move" | "/cd" => ExtraCommandResult::Handled(
            Box::pin(handle_move_command(state, arg, shutdown_rx)).await,
        ),
        "/modelpreset" | "/preset" => ExtraCommandResult::Handled(
            Box::pin(handle_modelpreset_command(state, arg, shutdown_rx)).await,
        ),
        "/shake" => {
            handle_shake_command(state, arg).await;
            ExtraCommandResult::Handled(false)
        }
        "/guided-goal" => ExtraCommandResult::Handled(
            Box::pin(handle_guided_goal_command(state, arg, shutdown_rx)).await,
        ),
        "/prewalk" => ExtraCommandResult::Handled(
            Box::pin(handle_prewalk_command(state, arg, shutdown_rx)).await,
        ),
        "/loop" => {
            handle_loop_command(state, arg).await;
            ExtraCommandResult::Handled(false)
        }
        "/ttsr" => {
            handle_ttsr_command(state).await;
            ExtraCommandResult::Handled(false)
        }
        "/wt" | "/worktree" => {
            handle_worktree_command(state).await;
            ExtraCommandResult::Handled(false)
        }
        "/commit" => {
            handle_opt_in_feature_notice(state, "COMMIT", "tool-git", "oms-next commit").await;
            ExtraCommandResult::Handled(false)
        }
        "/jobs" | "/schedule" | "/heartbeat" | "/heartbeats" => {
            handle_opt_in_feature_notice(state, "JOBS", "async-jobs", "oms-next jobs").await;
            ExtraCommandResult::Handled(false)
        }
        "/secrets" => {
            handle_opt_in_feature_notice(state, "SECRETS", "secrets", "oms-next secrets list")
                .await;
            ExtraCommandResult::Handled(false)
        }
        "/trace" => {
            handle_opt_in_feature_notice(state, "TRACE", "stats", "oms-next stats").await;
            ExtraCommandResult::Handled(false)
        }
        "/advisor" | "/autolearn" | "/vibe" => {
            handle_opt_in_feature_notice(
                state,
                "MIDDLEWARE",
                "middleware-advanced",
                "advise / learn / vibe tools",
            )
            .await;
            ExtraCommandResult::Handled(false)
        }
        "/skills" => {
            handle_opt_in_feature_notice(state, "SKILLS", "session-ops", "oms-next skills list")
                .await;
            ExtraCommandResult::Handled(false)
        }
        "/dump" => {
            handle_opt_in_feature_notice(state, "DUMP", "session-ops", "oms-next anonymize").await;
            ExtraCommandResult::Handled(false)
        }
        _ => ExtraCommandResult::Unknown,
    }
}

async fn handle_restart_command(
    state: &mut TuiWorkerState,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "RESTART";
    if state.active.is_none() {
        state.ui.warning(CODE, NO_RUNTIME).await;
        return false;
    }
    let change = StackChange::none(state);
    match hot_swap_stack(state, change, CODE, shutdown_rx).await {
        StackStart::Running => {
            state
                .ui
                .success(
                    CODE,
                    format!(
                        "Restarted live session runtime cleanly (mode={}, effort={}).",
                        state.mode().as_str(),
                        state.current_effort.as_str()
                    ),
                )
                .await;
            false
        }
        StackStart::Failed(_) => false,
        StackStart::ShuttingDown => true,
    }
}

async fn handle_notes_command(state: &mut TuiWorkerState, arg: &str) {
    const CODE: &str = "NOTES";
    let Some(live) = state.active.as_mut() else {
        state.ui.warning(CODE, NO_RUNTIME).await;
        return;
    };
    let redactor = live.stack.redactor.clone();
    let trimmed = arg.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
        match live.stack.coordinator.list_session_notes() {
            Ok(notes) if notes.is_empty() => {
                state
                    .ui
                    .info(
                        CODE,
                        "No session notes recorded. Add one with `/notes add <text>`.",
                    )
                    .await;
            }
            Ok(notes) => {
                let mut lines = vec![format!("Session Notes ({}):", notes.len())];
                for note in notes {
                    let pin = if note.pinned { " [pinned]" } else { "" };
                    lines.push(format!("  - `{}`{pin}: {}", note.id.as_str(), note.body));
                }
                state.ui.info(CODE, lines.join("\n")).await;
            }
            Err(error) => {
                state
                    .ui
                    .error(CODE, scrub_with_redactor(&redactor, &error.to_string()))
                    .await;
            }
        }
        return;
    }

    if trimmed.eq_ignore_ascii_case("clear") {
        match live.stack.coordinator.clear_session_notes().await {
            Ok(count) => {
                state
                    .ui
                    .success(CODE, format!("Cleared {count} session note(s)."))
                    .await;
            }
            Err(error) => {
                state
                    .ui
                    .error(CODE, scrub_with_redactor(&redactor, &error.to_string()))
                    .await;
            }
        }
        return;
    }

    if let Some(raw_id) = trimmed
        .strip_prefix("rm ")
        .or_else(|| trimmed.strip_prefix("remove "))
        .or_else(|| trimmed.strip_prefix("del "))
    {
        let note_id = match SessionNoteId::new(raw_id.trim()) {
            Ok(id) => id,
            Err(error) => {
                state
                    .ui
                    .warning(CODE, format!("Invalid note ID: {error}"))
                    .await;
                return;
            }
        };
        match live.stack.coordinator.remove_session_note(&note_id).await {
            Ok(true) => {
                state
                    .ui
                    .success(CODE, format!("Removed note `{}`.", note_id.as_str()))
                    .await;
            }
            Ok(false) => {
                state
                    .ui
                    .info(CODE, format!("No note with ID `{}`.", note_id.as_str()))
                    .await;
            }
            Err(error) => {
                state
                    .ui
                    .error(CODE, scrub_with_redactor(&redactor, &error.to_string()))
                    .await;
            }
        }
        return;
    }

    let body = trimmed.strip_prefix("add ").unwrap_or(trimmed).trim();
    if body.is_empty() {
        state
            .ui
            .warning(CODE, "Usage: `/notes [list|add <text>|rm <id>|clear]`")
            .await;
        return;
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    let note_id = match SessionNoteId::new(format!("note-{now_ms}")) {
        Ok(id) => id,
        Err(error) => {
            state.ui.error(CODE, error.to_string()).await;
            return;
        }
    };
    let note = SessionNote {
        id: note_id,
        body: body.to_owned(),
        created_at_unix_ms: now_ms,
        pinned: true,
    };
    match live.stack.coordinator.add_session_note(note).await {
        Ok(saved) => {
            state
                .ui
                .success(
                    CODE,
                    format!(
                        "Saved compaction-surviving note `{}`: {}",
                        saved.id.as_str(),
                        saved.body
                    ),
                )
                .await;
        }
        Err(error) => {
            state
                .ui
                .error(CODE, scrub_with_redactor(&redactor, &error.to_string()))
                .await;
        }
    }
}

async fn handle_forget_approvals_command(state: &mut TuiWorkerState) {
    const CODE: &str = "APPROVALS";
    let Some(live) = state.active.as_mut() else {
        state.ui.warning(CODE, NO_RUNTIME).await;
        return;
    };
    let forgotten = live.stack.coordinator.forget_all_session_approvals();
    if forgotten == 0 {
        state
            .ui
            .info(CODE, "No remembered session approvals were active.")
            .await;
    } else {
        state
            .ui
            .success(
                CODE,
                format!("Forgot {forgotten} remembered session approval(s). Future calls will prompt again."),
            )
            .await;
    }
}

async fn handle_move_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "MOVE";
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        state
            .ui
            .info(
                CODE,
                format!(
                    "Current workspace: `{}`\nRelocate with `/move <destination>` (or `/cd <destination>`).",
                    state.opts.workspace.display()
                ),
            )
            .await;
        return false;
    }
    let destination = PathBuf::from(trimmed);
    let target_dir = if destination.is_absolute() {
        destination
    } else {
        state.opts.workspace.join(destination)
    };
    if !target_dir.is_dir() {
        state
            .ui
            .warning(
                CODE,
                format!(
                    "Target workspace `{}` does not exist as a directory.",
                    target_dir.display()
                ),
            )
            .await;
        return false;
    }

    // Reload clean base config and re-enforce `R13`/`R19` workspace trust boundaries for the new
    // destination so prior workspace rules do not bleed over and the destination's `.oms/config.toml`
    // is applied strictly through the non-escalation sanitizer.
    let cfg_path = config_path(state);
    let mut cfg = match cfg_path.as_ref() {
        Some(path) if path.exists() => match OmsNextConfig::load_from_path(path) {
            Ok(loaded) => loaded,
            Err(problem) => {
                state
                    .ui
                    .error(
                        CODE,
                        format!("Could not reload base config before moving workspace: {problem}"),
                    )
                    .await;
                return false;
            }
        },
        _ => OmsNextConfig::default(),
    };
    state.launch.apply_look(&mut cfg);
    for value in &state.unsaved {
        value.write_to(&mut cfg);
    }
    let mut security_notices = cfg.sanitize_workspace_config(cfg_path.as_deref(), &target_dir);
    match cfg.apply_project_config(&target_dir) {
        Ok(report) => security_notices.extend(report.notices()),
        Err(problem) => {
            state
                .ui
                .error(
                    CODE,
                    format!(
                        "Refused switching workspace to `{}` due to invalid project config: {problem}",
                        target_dir.display()
                    ),
                )
                .await;
            return false;
        }
    }

    let mut change = StackChange::none(state);
    change.cfg = cfg;
    change.opts.workspace = target_dir.clone();
    if state.active.is_some() {
        match hot_swap_stack(state, change, CODE, shutdown_rx).await {
            StackStart::Running => {}
            StackStart::Failed(_) => return false,
            StackStart::ShuttingDown => return true,
        }
    } else {
        state.cfg = change.cfg;
        state.opts.workspace.clone_from(&target_dir);
        show_no_runtime(state).await;
    }
    for notice in security_notices {
        state.ui.warning("SECURITY", notice).await;
    }
    state
        .ui
        .success(
            CODE,
            format!("Workspace switched to `{}`.", target_dir.display()),
        )
        .await;
    false
}

async fn handle_modelpreset_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "PRESET";
    let trimmed = arg.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
        if state.cfg.model_presets.is_empty() {
            state
                .ui
                .info(
                    CODE,
                    "No named model presets saved. Create one with `/modelpreset set <name> <provider/model[:effort]>`.",
                )
                .await;
        } else {
            let mut lines = vec!["Model Presets:".to_owned()];
            for (name, preset) in &state.cfg.model_presets {
                lines.push(format!("  - `{name}`: {}", preset.selector_display()));
            }
            state.ui.info(CODE, lines.join("\n")).await;
        }
        return false;
    }

    if let Some(rest) = trimmed.strip_prefix("set ") {
        let Some((raw_name, raw_spec)) = rest.trim().split_once(char::is_whitespace) else {
            state
                .ui
                .warning(
                    CODE,
                    "Usage: `/modelpreset set <name> <provider/model[:effort]>`",
                )
                .await;
            return false;
        };
        let preset_name = match validate_preset_name(raw_name) {
            Ok(name) => name,
            Err(error) => {
                state.ui.warning(CODE, error).await;
                return false;
            }
        };
        let preset = match parse_preset_spec(raw_spec, None) {
            Ok(preset) => preset,
            Err(error) => {
                state.ui.warning(CODE, error).await;
                return false;
            }
        };
        state
            .cfg
            .model_presets
            .insert(preset_name.clone(), preset.clone());
        let mut save_note = String::new();
        if let Some(path) = config_path(state) {
            if let Ok(mut saved) = OmsNextConfig::load_from_path(&path) {
                saved
                    .model_presets
                    .insert(preset_name.clone(), preset.clone());
                if let Err(error) = saved.save_to_path(&path) {
                    save_note = format!(" (not persisted: {error})");
                }
            }
        }
        state
            .ui
            .success(
                CODE,
                format!(
                    "Saved model preset `{preset_name}` -> `{}`.{save_note}",
                    preset.selector_display()
                ),
            )
            .await;
        return false;
    }

    if let Some(raw_name) = trimmed
        .strip_prefix("rm ")
        .or_else(|| trimmed.strip_prefix("remove "))
    {
        let key = raw_name.trim().to_ascii_lowercase();
        let removed = state.cfg.model_presets.remove(&key).is_some();
        let mut save_note = String::new();
        if let Some(path) = config_path(state) {
            if let Ok(mut saved) = OmsNextConfig::load_from_path(&path) {
                saved.model_presets.remove(&key);
                if let Err(error) = saved.save_to_path(&path) {
                    save_note = format!(" (not persisted: {error})");
                }
            }
        }
        if removed {
            state
                .ui
                .success(CODE, format!("Removed model preset `{key}`.{save_note}"))
                .await;
        } else {
            state
                .ui
                .info(CODE, format!("No model preset named `{key}`."))
                .await;
        }
        return false;
    }

    let preset_name = trimmed.strip_prefix("use ").unwrap_or(trimmed).trim();
    let mut change = StackChange::none(state);
    change.opts.provider_override = None;
    change.opts.model_override = None;
    change.opts.endpoint_override = None;
    change.opts.thinking_effort_override = None;
    change.opts.routing = Routing::default();
    let preset = match apply_preset_to_launch(preset_name, &state.cfg, &mut change.opts) {
        Ok(preset) => preset,
        Err(error) => {
            state.ui.warning(CODE, error).await;
            return false;
        }
    };
    change.effort = preset.effort.as_deref().and_then(ThinkingEffort::parse);
    if state.active.is_some() {
        match hot_swap_stack(state, change, CODE, shutdown_rx).await {
            StackStart::Running => {}
            StackStart::Failed(_) => return false,
            StackStart::ShuttingDown => return true,
        }
    } else {
        state.opts = change.opts;
        state.current_effort = change.effort.unwrap_or_else(|| state.configured_effort());
        show_no_runtime(state).await;
    }
    state
        .ui
        .success(CODE, format!("Activated model preset `{preset_name}`."))
        .await;
    false
}

async fn handle_shake_command(state: &mut TuiWorkerState, arg: &str) {
    const CODE: &str = "SHAKE";
    #[cfg(feature = "middleware-core")]
    {
        let Some(live) = &mut state.active else {
            state.ui.warning(CODE, NO_RUNTIME).await;
            return;
        };
        let label = match arg.trim().to_ascii_lowercase().as_str() {
            "" | "elide" => "elide",
            "images" => "images",
            "thinking" => "thinking",
            other => {
                state
                    .ui
                    .warning(
                        CODE,
                        format!(
                            "Unknown `/shake` mode `{other}` (expected `elide`, `images`, or `thinking`)."
                        ),
                    )
                    .await;
                return;
            }
        };
        let req = oms_runtime::CompactionRequest {
            context_limit_tokens: 128_000,
            mode: oms_contracts::CompactionMode::Shake,
            focus: Some(label.to_owned()),
            force_below_hysteresis: true,
        };
        match live
            .stack
            .coordinator
            .compact_session_with_options(req)
            .await
        {
            Ok(report) => {
                state
                    .ui
                    .success(
                        CODE,
                        format!(
                            "Shake ({label}): {} -> {} tokens ({} -> {} messages).",
                            report.before_tokens,
                            report.after_tokens,
                            report.messages_before,
                            report.messages_after
                        ),
                    )
                    .await;
            }
            Err(error) => {
                state
                    .ui
                    .warning(CODE, format!("Shake skipped: {error}"))
                    .await;
            }
        }
    }
    #[cfg(not(feature = "middleware-core"))]
    {
        let _ = arg;
        state
            .ui
            .warning(CODE, format_enable_hint("middleware-core", None))
            .await;
    }
}

async fn handle_guided_goal_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "GOAL";
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        #[cfg(feature = "middleware-core")]
        if let Some(live) = &state.active {
            if live.stack.goal_controller.is_some() {
                let active_goal = state
                    .opts
                    .goal_override
                    .as_deref()
                    .unwrap_or("(goal controller active)");
                state
                    .ui
                    .info(
                        CODE,
                        format!(
                            "Active guided goal: {active_goal}. Pass `/guided-goal clear` to return to Normal mode."
                        ),
                    )
                    .await;
                return false;
            }
        }
        state
            .ui
            .info(
                CODE,
                "Usage: `/guided-goal <objective>` to enter Goal mode, or `/guided-goal clear` to return to Normal mode.",
            )
            .await;
        return false;
    }
    let clearing = matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "clear" | "off" | "stop"
    );
    let mut change = StackChange::none(state);
    if clearing {
        change.opts.mode_override = Some(ExecutionModeChoice::Normal);
        change.opts.goal_override = None;
    } else {
        change.opts.mode_override = Some(ExecutionModeChoice::Goal);
        change.opts.goal_override = Some(trimmed.to_owned());
    }
    if state.active.is_some() {
        match hot_swap_stack(state, change, CODE, shutdown_rx).await {
            StackStart::Running => {}
            StackStart::Failed(_) => return false,
            StackStart::ShuttingDown => return true,
        }
    } else {
        state.opts = change.opts;
        show_no_runtime(state).await;
    }
    let msg = if clearing {
        "Cleared guided goal and returned to normal mode.".to_owned()
    } else {
        format!("Entered Goal mode with objective: {trimmed}")
    };
    state.ui.success(CODE, msg).await;
    false
}

async fn handle_prewalk_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "PREWALK";
    let next = match arg.trim().to_ascii_lowercase().as_str() {
        "off" | "normal" => ExecutionModeChoice::Normal,
        "on" => ExecutionModeChoice::Prewalk,
        "" => {
            if state.mode() == ExecutionModeChoice::Prewalk {
                ExecutionModeChoice::Normal
            } else {
                ExecutionModeChoice::Prewalk
            }
        }
        other => {
            state
                .ui
                .warning(
                    CODE,
                    format!("Unknown `/prewalk` option `{other}` (use `on` or `off`)."),
                )
                .await;
            return false;
        }
    };
    let mut change = StackChange::none(state);
    change.opts.mode_override = Some(next);
    if state.active.is_some() {
        match hot_swap_stack(state, change, CODE, shutdown_rx).await {
            StackStart::Running => {}
            StackStart::Failed(_) => return false,
            StackStart::ShuttingDown => return true,
        }
    } else {
        state.opts = change.opts;
        show_no_runtime(state).await;
    }
    state
        .ui
        .success(CODE, format!("Execution mode is now `{}`.", next.as_str()))
        .await;
    false
}

async fn handle_loop_command(state: &TuiWorkerState, arg: &str) {
    const CODE: &str = "LOOP";
    #[cfg(feature = "middleware-core")]
    {
        match oms_middleware_core::parse_loop_command(arg) {
            Ok(parsed) => {
                state
                    .ui
                    .info(CODE, format!("Parsed `/loop` specification: {parsed:?}"))
                    .await;
            }
            Err(error) => {
                state
                    .ui
                    .warning(CODE, format!("Invalid `/loop` command: {error}"))
                    .await;
            }
        }
    }
    #[cfg(not(feature = "middleware-core"))]
    {
        let _ = arg;
        state
            .ui
            .warning(CODE, format_enable_hint("middleware-core", None))
            .await;
    }
}

async fn handle_ttsr_command(state: &TuiWorkerState) {
    const CODE: &str = "TTSR";
    #[cfg(feature = "middleware-core")]
    {
        let Some(live) = &state.active else {
            state.ui.warning(CODE, NO_RUNTIME).await;
            return;
        };
        let mut ids: Vec<&str> = live.stack.ttsr_engine.ordered_rule_ids();
        if let Some(ws_engine) = &live.stack.workspace_ttsr_engine {
            ids.extend(ws_engine.ordered_rule_ids());
        }
        if ids.is_empty() {
            state
                .ui
                .info(
                    CODE,
                    "TTSR rule engine active with 0 loaded rules (add rules in `.oms/ttsr.toml`).",
                )
                .await;
        } else {
            state
                .ui
                .info(
                    CODE,
                    format!("TTSR rules ({}): {}", ids.len(), ids.join(", ")),
                )
                .await;
        }
    }
    #[cfg(not(feature = "middleware-core"))]
    {
        state
            .ui
            .warning(CODE, format_enable_hint("middleware-core", None))
            .await;
    }
}

async fn handle_worktree_command(state: &TuiWorkerState) {
    const CODE: &str = "WORKTREE";
    #[cfg(feature = "worktree")]
    {
        let config = oms_worktree::WorktreeConfig::new(state.opts.data_dir.join("worktrees"));
        match oms_worktree::WorktreeManager::new(config)
            .and_then(|mgr| mgr.list(Some(&state.opts.workspace)))
        {
            Ok(list) if list.is_empty() => {
                state
                    .ui
                    .info(
                        CODE,
                        "No managed worktrees. Create one with `oms-next wt add <branch>`.",
                    )
                    .await;
            }
            Ok(list) => {
                let mut lines = vec![format!("Managed Worktrees ({}):", list.len())];
                for wt in list {
                    let branch = wt
                        .branch
                        .as_ref()
                        .map_or_else(|| "-".to_owned(), ToString::to_string);
                    lines.push(format!("  - `{}` ({branch}, {})", wt.id, wt.path.display()));
                }
                state.ui.info(CODE, lines.join("\n")).await;
            }
            Err(error) => {
                state
                    .ui
                    .warning(CODE, format!("Worktree list failed: {error}"))
                    .await;
            }
        }
    }
    #[cfg(not(feature = "worktree"))]
    {
        state
            .ui
            .warning(CODE, format_enable_hint("worktree", None))
            .await;
    }
}

async fn handle_opt_in_feature_notice(
    state: &TuiWorkerState,
    code: &str,
    feature: &str,
    cli_hint: &str,
) {
    let compiled = crate::modules::compiled_module_features().contains(&feature);
    if compiled {
        state
            .ui
            .info(
                code,
                format!("Module `{feature}` is enabled. Run `{cli_hint}` for full CLI controls."),
            )
            .await;
    } else {
        state
            .ui
            .warning(code, format_enable_hint(feature, None))
            .await;
    }
}
