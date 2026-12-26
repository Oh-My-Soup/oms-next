//! Additional TUI slash commands: `/retry`, `/restart`, `/notes`, `/forget-approvals`,
//! `/modelpreset`, `/shake`, `/ttsr` and `/worktree`.

#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "middleware-core")]
use oms_contracts::CompactionMode;
use oms_contracts::{SessionNote, SessionNoteId};
use oms_frontend_tui::ThinkingEffort;
use tokio::sync::watch;

#[cfg(feature = "middleware-core")]
use super::commands::compact_context;
use super::{
    TuiWorkerState,
    actions::ActionOutcome,
    actions_extra::handle_retry_action,
    commands::NO_RUNTIME,
    settings::edit_config_file,
    stack_switch::{StackChange, StackStart, hot_swap_stack, show_no_runtime},
};
#[cfg(not(all(feature = "middleware-core", feature = "worktree")))]
use crate::modules::format_enable_hint;
use crate::{
    model_presets::{ModelPreset, apply_preset_to_launch, parse_preset_spec, validate_preset_name},
    providers::Routing,
    runtime_stack::scrub_with_redactor,
};

/// Run one of these commands. `None` if `name` is not one.
pub(super) async fn handle_extra_command(
    state: &mut TuiWorkerState,
    name: &str,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Option<ActionOutcome> {
    let is_ending = match name {
        "/retry" => return Some(handle_retry_action(state).await),
        "/restart" => Box::pin(handle_restart_command(state, shutdown_rx)).await,
        "/modelpreset" | "/preset" => {
            Box::pin(handle_modelpreset_command(state, arg, shutdown_rx)).await
        }
        "/notes" => {
            handle_notes_command(state, arg).await;
            false
        }
        "/forget-approvals" => {
            handle_forget_approvals_command(state).await;
            false
        }
        "/shake" => {
            handle_shake_command(state, arg).await;
            false
        }
        "/ttsr" => {
            handle_ttsr_command(state).await;
            false
        }
        "/worktree" | "/wt" => {
            handle_worktree_command(state).await;
            false
        }
        _ => return None,
    };
    Some(if is_ending {
        ActionOutcome::Ending
    } else {
        ActionOutcome::Continue
    })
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
    if ["add", "rm", "remove", "del"].contains(&body) {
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

/// Change the presets in use and those in the config file. Returns what to add to the confirmation
/// if the file stays as it was.
fn change_presets(
    state: &mut TuiWorkerState,
    change: impl Fn(&mut BTreeMap<String, ModelPreset>),
) -> String {
    change(&mut state.cfg.model_presets);
    edit_config_file(state, |saved| change(&mut saved.model_presets))
        .err()
        .map_or_default(|problem| format!(" Not saved, so it holds only for now: {problem}"))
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
        let save_note = change_presets(state, |presets| {
            presets.insert(preset_name.clone(), preset.clone());
        });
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
        if state.cfg.model_presets.contains_key(&key) {
            let save_note = change_presets(state, |presets| {
                presets.remove(&key);
            });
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

/// Compact the context with the window of the model in use. The modes of upstream have no
/// counterpart in the runtime.
async fn handle_shake_command(state: &mut TuiWorkerState, arg: &str) {
    const CODE: &str = "SHAKE";
    if !arg.is_empty() {
        let text = format!("`/shake {arg}` is not available. `/shake` alone compacts the context.");
        state.ui.warning(CODE, text).await;
        return;
    }
    #[cfg(feature = "middleware-core")]
    compact_context(state, CODE, Some(CompactionMode::Shake)).await;
    #[cfg(not(feature = "middleware-core"))]
    {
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
