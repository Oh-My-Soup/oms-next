//! Extended [`TuiAction`](oms_frontend_tui::TuiAction) handlers for branches, `/reload` modes, the
//! context inspector, the Vim mode toggle, the setup wizard and turn retry.

#![forbid(unsafe_code)]

use oms_contracts::BranchId;
use oms_frontend_tui::{ReloadMode, SetupWizardResult};
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    actions::{ActionOutcome, send_tree_nodes},
    commands::NO_RUNTIME,
    model_commands::model_name,
    settings::{SettingValue, add_modules, apply_values, config_path, handle_reload_command},
    stack_switch::{SessionTarget, StackStart},
    startup::{Opening, open_session},
    usage::handle_context_command,
};
use crate::config::{OmsNextConfig, ToolPackPreset};

/// Handle `TuiAction::RetryLastTurn` and `/retry`.
pub(super) async fn handle_retry_action(state: &TuiWorkerState) -> ActionOutcome {
    if state.active.is_none() {
        state.ui.warning("RETRY", NO_RUNTIME).await;
        return ActionOutcome::Continue;
    }
    ActionOutcome::RetryTurn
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

/// Handle `TuiAction::CompleteSetup`. What the wizard has asked for is used and saved like a change
/// in `/settings`. Only the provider and the model wait, because the conversation must not go to
/// another server without `/provider` or `/model`.
pub(super) async fn handle_complete_setup(
    state: &mut TuiWorkerState,
    setup: SetupWizardResult,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ActionOutcome {
    const CODE: &str = "SETUP";
    let values = [
        SettingValue::DefaultProvider(setup.provider.clone()),
        SettingValue::DefaultModel(setup.model_id.clone()),
        SettingValue::ThinkingEffort(setup.thinking_effort),
        SettingValue::ToolPack(ToolPackPreset::parse(&setup.tool_pack)),
        SettingValue::Theme(setup.theme_name),
        SettingValue::SymbolPreset(setup.symbol_preset),
        SettingValue::VimMode(setup.keybinding_profile.vim_enabled()),
    ];
    match apply_values(state, &values, shutdown_rx).await {
        StackStart::Running => {}
        // The user has seen why, and nothing was saved.
        StackStart::Failed(_) => return ActionOutcome::Continue,
        StackStart::ShuttingDown => return ActionOutcome::Ending,
    }

    let now = match &state.active {
        Some(live) => format!(
            "This session stays with {}. `/provider {}` switches.",
            model_name(&live.stack.provider_spec),
            setup.provider
        ),
        None => format!("`/provider {}` starts it.", setup.provider),
    };
    let text = format!(
        "New sessions use `{}` from `{}`. {now}",
        setup.model_id, setup.provider
    );
    state.ui.info(CODE, text).await;
    add_chosen_modules(state, &setup.enabled_modules).await;
    ActionOutcome::Continue
}

/// Add the modules that the wizard has asked for to those of the user.
async fn add_chosen_modules(state: &TuiWorkerState, names: &[String]) {
    const CODE: &str = "SETUP";
    match add_modules(state, names) {
        Ok(added) if added.is_empty() => {}
        Ok(added) => {
            let text = format!(
                "Added to the modules in the config: {}. `oms-next module apply` builds them in.",
                added.join(", ")
            );
            state.ui.info(CODE, text).await;
        }
        Err(problem) => {
            let text = format!("The modules were not added to the config: {problem}");
            state.ui.warning(CODE, text).await;
        }
    }
}
