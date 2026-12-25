//! Extended [`TuiAction`] handlers for steering queues, branch graphs, `/reload` modes,
//! link browsing, context inspector, `/btw` actions, Vim mode toggle, setup wizard persistence,
//! and coordinator-backed turn retry.

#![forbid(unsafe_code)]

use oms_contracts::BranchId;
use oms_frontend_tui::{ComposerShapeId, InteractiveRuntimeUpdate, ReloadMode, SetupWizardResult};
use oms_sdk::CancelSignal;
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    actions::{ActionOutcome, send_tree_nodes},
    commands::NO_RUNTIME,
    settings::{config_path, handle_reload_command},
    stack_switch::SessionTarget,
    startup::{Opening, open_session},
    usage::handle_context_command,
};
use crate::{config::OmsNextConfig, runtime_stack::scrub_with_redactor};

/// Retry the previous turn directly via `SessionCoordinator::retry_last_turn_cancellable`,
/// falling back to running `state.last_user_prompt` when appropriate.
pub(super) async fn handle_retry_action(state: &mut TuiWorkerState) -> ActionOutcome {
    let Some(live) = state.active.as_mut() else {
        state.ui.warning("RETRY", NO_RUNTIME).await;
        return ActionOutcome::Continue;
    };
    let redactor = live.stack.redactor.clone();
    match live
        .stack
        .coordinator
        .retry_last_turn_cancellable(CancelSignal::never())
        .await
    {
        Ok(summary) => {
            let final_text = scrub_with_redactor(&redactor, &summary.final_text);
            if final_text.trim().is_empty() {
                state
                    .ui
                    .info(
                        "RETRY",
                        format!("Retried turn #{} completed.", summary.turn_id.as_u64()),
                    )
                    .await;
            } else {
                state
                    .ui
                    .success(
                        "RETRY",
                        format!(
                            "Retried turn #{} successfully ({} tokens).",
                            summary.turn_id.as_u64(),
                            summary
                                .usage
                                .input_tokens
                                .saturating_add(summary.usage.output_tokens)
                        ),
                    )
                    .await;
            }
            ActionOutcome::Continue
        }
        Err(error) => {
            let message = scrub_with_redactor(&redactor, &error.to_string());
            if message.contains("no prior user prompt") {
                if let Some(prompt) = state.last_user_prompt.clone() {
                    if !prompt.trim().is_empty() {
                        return ActionOutcome::RunPrompt(prompt);
                    }
                }
            }
            state
                .ui
                .warning("RETRY", format!("Retry refused: {message}"))
                .await;
            ActionOutcome::Continue
        }
    }
}

/// Handle `TuiAction::ReloadConfig`.
pub(super) async fn handle_reload_action(
    state: &mut TuiWorkerState,
    mode: ReloadMode,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ActionOutcome {
    if Box::pin(handle_reload_command(state, shutdown_rx)).await {
        return ActionOutcome::Ending;
    }
    if mode == ReloadMode::Tree {
        send_tree_nodes(state).await;
    }
    ActionOutcome::Continue
}

/// Handle `TuiAction::SwitchBranch`.
pub(super) async fn handle_switch_branch(
    state: &mut TuiWorkerState,
    branch_id: BranchId,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ActionOutcome {
    let Some((session_id, current_branch)) = state.open_session() else {
        state.ui.warning("BRANCH", "No session is open yet.").await;
        return ActionOutcome::Continue;
    };
    if branch_id == current_branch {
        state
            .ui
            .info(
                "BRANCH",
                format!("Already on branch {}.", branch_id.as_u64()),
            )
            .await;
        return ActionOutcome::Continue;
    }
    let target = SessionTarget::Existing {
        session_id,
        branch_id,
    };
    match open_session(state, target, "BRANCH", shutdown_rx).await {
        Opening::ShuttingDown => ActionOutcome::Ending,
        Opening::Running | Opening::HistoryOnly => {
            state
                .ui
                .success(
                    "BRANCH",
                    format!("Switched to branch {}.", branch_id.as_u64()),
                )
                .await;
            send_tree_nodes(state).await;
            ActionOutcome::Continue
        }
        Opening::Failed => ActionOutcome::Continue,
    }
}

/// Handle `TuiAction::OpenContextInspector`.
pub(super) async fn handle_open_context_inspector(state: &TuiWorkerState) -> ActionOutcome {
    handle_context_command(state).await;
    ActionOutcome::Continue
}

/// Handle `TuiAction::ToggleVimMode`.
pub(super) async fn handle_toggle_vim_mode(
    state: &mut TuiWorkerState,
    enabled: bool,
) -> ActionOutcome {
    state.cfg.vim_mode = enabled;
    let label = if enabled { "enabled" } else { "disabled" };
    if let Some(path) = config_path(state) {
        if let Ok(mut saved) = OmsNextConfig::load_from_path(&path) {
            saved.vim_mode = enabled;
            if let Err(error) = saved.save_to_path(&path) {
                state
                    .ui
                    .warning(
                        "VIM",
                        format!("Vim composer mode {label} (save failed: {error})."),
                    )
                    .await;
                return ActionOutcome::Continue;
            }
        }
    }
    state
        .ui
        .info("VIM", format!("Vim composer mode {label}."))
        .await;
    ActionOutcome::Continue
}

/// Handle `TuiAction::CompleteSetup` by persisting non-secret wizard choices to `config.toml`.
pub(super) async fn handle_complete_setup(
    state: &mut TuiWorkerState,
    setup: SetupWizardResult,
) -> ActionOutcome {
    if !setup.provider.trim().is_empty() {
        state.cfg.default_provider = Some(setup.provider.trim().to_owned());
    }
    if !setup.model_id.trim().is_empty() {
        state.cfg.default_model = Some(setup.model_id.trim().to_owned());
    }
    setup
        .thinking_effort
        .as_str()
        .clone_into(&mut state.cfg.thinking_effort);
    if !setup.tool_pack.trim().is_empty() {
        setup.tool_pack.trim().clone_into(&mut state.cfg.tools);
    }
    if !setup.enabled_modules.is_empty() {
        state.cfg.enabled_modules = setup.enabled_modules;
    }
    if !setup.theme_name.trim().is_empty() {
        setup.theme_name.trim().clone_into(&mut state.cfg.theme);
    }
    state.cfg.symbol_preset = Some(setup.symbol_preset.as_str().to_owned());

    let saved_note = if let Some(path) = config_path(state) {
        match state.cfg.save_to_path(&path) {
            Ok(()) => format!("Saved configuration to `{}`.", path.display()),
            Err(error) => format!("Applied for this run (save failed: {error})."),
        }
    } else {
        "Applied for this run (config directory unavailable).".to_owned()
    };

    state
        .ui
        .send(InteractiveRuntimeUpdate::Appearance {
            theme_name: Some(state.cfg.theme.clone()),
            composer_shape: ComposerShapeId::parse(&state.cfg.composer_shape),
        })
        .await;
    state
        .ui
        .success("SETUP", format!("Setup completed. {saved_note}"))
        .await;
    ActionOutcome::Continue
}
