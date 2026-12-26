//! Slash commands that the worker executes.

use std::time::Duration;

use oms_contracts::{CompactionMode, HostUiRequest, HostUiResponse};
use oms_runtime::CompactionRequest;
use tokio::sync::watch;

use super::{
    APPROVAL_LIMIT, TuiWorkerState,
    actions::{ActionOutcome, send_rewind_entries, send_tree_nodes},
    commands_extra::handle_extra_command,
    export::handle_export_command,
    live_stack::LiveStackHandle,
    model_commands::{
        ModelCommandOutcome, handle_effort_command, handle_model_command, handle_provider_command,
    },
    reports::{
        handle_beads_command, handle_board_command, handle_doctor_command, handle_memory_command,
        handle_status_command, handle_tools_command,
    },
    security::handle_security_command,
    session_commands::{
        handle_branch_command, handle_fork_command, handle_new_command, handle_rename_command,
        handle_resume_command, handle_session_command, handle_tree_command,
    },
    settings::handle_reload_command,
    side_commands::SideCommands,
    stack_switch::{StackChange, StackStart, hot_swap_stack, show_no_runtime},
    ui::{counted, grouped},
    usage::{handle_context_command, handle_usage_command},
    wait_for_shutdown,
};
use crate::{config::ExecutionModeChoice, runtime_stack::scrub_with_redactor};

/// The name of a command in lower case, and what stands behind it.
pub(super) fn split_command(command: &str) -> (String, &str) {
    let command = command.trim();
    let (name, arg) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    (name.to_ascii_lowercase(), arg.trim())
}

/// Run one command. Returns what the worker does next.
pub(super) async fn handle_runtime_command(
    state: &mut TuiWorkerState,
    raw_cmd: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ActionOutcome {
    if SideCommands::include(raw_cmd) {
        SideCommands::of(state).run(raw_cmd).await;
        return ActionOutcome::Continue;
    }
    let (name, arg) = split_command(raw_cmd);
    let ending = match name.as_str() {
        "/model" => matches!(
            Box::pin(handle_model_command(state, arg, shutdown_rx)).await,
            ModelCommandOutcome::Ending
        ),
        "/provider" | "/providers" => {
            Box::pin(handle_provider_command(state, arg, shutdown_rx)).await
        }
        "/effort" | "/think" => Box::pin(handle_effort_command(state, arg, shutdown_rx)).await,
        "/mode" => Box::pin(handle_mode_command(state, arg, shutdown_rx)).await,
        "/plan" => {
            let next_mode = match state.mode() {
                ExecutionModeChoice::Plan => ExecutionModeChoice::Normal,
                ExecutionModeChoice::Normal | ExecutionModeChoice::Explore => {
                    ExecutionModeChoice::Plan
                }
            };
            Box::pin(switch_mode(state, next_mode, shutdown_rx)).await
        }
        "/goal" => Box::pin(handle_goal_command(state, arg, shutdown_rx)).await,
        "/ask" => handle_ask_command(state, arg, shutdown_rx).await,
        "/btw" => handle_btw_command(state, arg, shutdown_rx).await,
        "/resume" => Box::pin(handle_resume_command(state, arg, shutdown_rx)).await,
        "/new" | "/fresh" => Box::pin(handle_new_command(state, shutdown_rx)).await,
        "/branch" => Box::pin(handle_branch_command(state, arg, shutdown_rx)).await,
        "/fork" => Box::pin(handle_fork_command(state, arg, shutdown_rx)).await,
        "/reload" => Box::pin(handle_reload_command(state, shutdown_rx)).await,
        "/rename" => {
            handle_rename_command(state, arg).await;
            false
        }
        "/tree" => {
            handle_tree_command(state).await;
            send_tree_nodes(state).await;
            false
        }
        "/rewind" => {
            send_rewind_entries(state).await;
            false
        }
        "/session" => {
            handle_session_command(state).await;
            false
        }
        "/export" => {
            handle_export_command(state, arg).await;
            false
        }
        "/context" => {
            handle_context_command(state).await;
            false
        }
        "/usage" | "/stats" => {
            handle_usage_command(state).await;
            false
        }
        "/security" | "/permissions" => {
            handle_security_command(state).await;
            false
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
        "/compact" => {
            compact_context(state, "COMPACT", None).await;
            false
        }
        "/doctor" => {
            handle_doctor_command(state).await;
            false
        }
        "/status" => {
            handle_status_command(state).await;
            false
        }
        _ => {
            let handled = Box::pin(handle_extra_command(state, &name, arg, shutdown_rx)).await;
            if let Some(outcome) = handled {
                return outcome;
            }
            state
                .ui
                .warning("CMD", format!("There is no command `{name}`. See `/help`."))
                .await;
            false
        }
    };
    if ending {
        ActionOutcome::Ending
    } else {
        ActionOutcome::Continue
    }
}

async fn handle_mode_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let middleware = if cfg!(feature = "middleware-core") {
            ""
        } else {
            "\nIn plan and explore mode the tools get no right to change anything. The module `middleware-core` would also check each call."
        };
        state
            .ui
            .info(
                "MODE",
                format!(
                    "Mode: {}\nChange it with `/mode normal`, `/mode plan` or `/mode explore`.{middleware}",
                    state.mode().as_str()
                ),
            )
            .await;
        return false;
    }

    let Some(next_mode) = ExecutionModeChoice::parse(arg) else {
        state
            .ui
            .warning(
                "MODE",
                format!("There is no mode `{arg}`. The modes are normal, plan and explore."),
            )
            .await;
        return false;
    };
    Box::pin(switch_mode(state, next_mode, shutdown_rx)).await
}

async fn switch_mode(
    state: &mut TuiWorkerState,
    next_mode: ExecutionModeChoice,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let mut change = StackChange::none(state);
    change.opts.mode_override = Some(next_mode);
    if state.active.is_some() {
        match hot_swap_stack(state, change, "MODE", shutdown_rx).await {
            StackStart::Running => {}
            StackStart::Failed(_) => return false,
            StackStart::ShuttingDown => return true,
        }
    } else {
        state.opts = change.opts;
        show_no_runtime(state).await;
    }
    let meaning = match next_mode {
        ExecutionModeChoice::Normal => "The agent may use all of its tools.",
        ExecutionModeChoice::Plan | ExecutionModeChoice::Explore => {
            "The agent can read, but not change anything."
        }
    };
    state
        .ui
        .success(
            "MODE",
            format!("Mode is now {}. {meaning}", next_mode.as_str()),
        )
        .await;
    false
}

/// Set or clear the session goal, which is part of the system instructions of the runtime.
async fn handle_goal_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let text = match &state.opts.goal_override {
            Some(goal) => format!("Goal of this session: {goal}\n`/goal clear` removes it."),
            None => "This session has no goal. Set one with `/goal <description>`.".to_owned(),
        };
        state.ui.info("GOAL", text).await;
        return false;
    }

    let is_clearing = ["clear", "none", "off"]
        .iter()
        .any(|word| arg.eq_ignore_ascii_case(word));
    let mut change = StackChange::none(state);
    change.opts.goal_override = (!is_clearing).then(|| arg.to_owned());
    if state.active.is_some() {
        match hot_swap_stack(state, change, "GOAL", shutdown_rx).await {
            StackStart::Running => {}
            StackStart::Failed(_) => return false,
            StackStart::ShuttingDown => return true,
        }
    } else {
        state.opts = change.opts;
    }
    let text = match &state.opts.goal_override {
        Some(goal) => format!("The agent now works towards this goal: {goal}"),
        None => "This session has no goal any more.".to_owned(),
    };
    state.ui.success("GOAL", text).await;
    false
}

/// Shorten the history that the next requests send, if it needs that. The notices have this `code`.
/// Without a `mode`, the policy of the runtime chooses one.
pub(super) async fn compact_context(
    state: &mut TuiWorkerState,
    code: &str,
    mode: Option<CompactionMode>,
) {
    let Some(live) = state.active.as_mut() else {
        state.ui.warning(code, NO_RUNTIME).await;
        return;
    };

    let context_limit_tokens = live.stack.provider_spec.context_window_tokens.max(1);
    let coordinator = &mut live.stack.coordinator;
    let compacted = match mode {
        Some(mode) => {
            let request = CompactionRequest {
                context_limit_tokens,
                mode,
                focus: None,
                force_below_hysteresis: false,
            };
            coordinator.compact_session_with_options(request).await
        }
        None => coordinator.compact_session(context_limit_tokens).await,
    };
    let result = match compacted {
        Ok(result) => result,
        Err(error) => {
            let text = format!("The context was not compacted: {}", scrub(live, &error));
            state.ui.error(code, text).await;
            return;
        }
    };
    let undelivered = live
        .stack
        .coordinator
        .drain_pending_retention()
        .await
        .err()
        .map(|error| scrub(live, &error));

    if result.messages_before == 0 {
        state
            .ui
            .info(code, "There is nothing to compact yet.")
            .await;
    } else if result.stage_applied == 0 {
        state
            .ui
            .info(
                code,
                format!(
                    "The conversation has about {} tokens, which is below 80% of the context window. Nothing had to change.",
                    grouped(result.before_tokens)
                ),
            )
            .await;
    } else {
        state.set_context_tokens(result.after_tokens).await;
        state
            .ui
            .success(
                code,
                format!(
                    "Compacted the context from about {} to {} tokens, and from {} to {}. The saved session still has every message.",
                    grouped(result.before_tokens),
                    grouped(result.after_tokens),
                    grouped(result.messages_before as u64),
                    counted(result.messages_after as u64, "message"),
                ),
            )
            .await;
    }
    if let Some(problem) = undelivered {
        state
            .ui
            .warning(
                code,
                format!("The memory did not take its last records: {problem}"),
            )
            .await;
    }
}

/// Dispatch a non-security interactive `HostUiRequest` prompt through the `R16`-isolated
/// `HostUiPort` / `HostUiBroker` bridge and report the operator's answer.
async fn handle_ask_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "ASK";
    let prompt = arg.trim();
    if prompt.is_empty() {
        state
            .ui
            .warning(
                CODE,
                "Usage: `/ask <prompt>` to open an interactive dialog.",
            )
            .await;
        return false;
    }

    let id = state.next_host_ui_id;
    state.next_host_ui_id = state.next_host_ui_id.saturating_add(1);
    let request = HostUiRequest::PromptInput {
        request_id: format!("worker-ask-{id}"),
        prompt: prompt.to_owned(),
        placeholder: None,
    };

    let response = tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown_rx) => {
            state.host_ui.dismiss_all();
            return true;
        }
        reply = state.host_ui.request(request, APPROVAL_LIMIT.min(Duration::from_secs(300))) => reply,
    };

    match response {
        Ok(HostUiResponse::InputProvided { value, .. }) => {
            state
                .ui
                .info(CODE, format!("Answered: {}", state.redact(&value)))
                .await;
        }
        Ok(HostUiResponse::OptionSelected { index, .. }) => {
            state
                .ui
                .info(CODE, format!("Selected option #{index}."))
                .await;
        }
        Ok(HostUiResponse::Acknowledged { .. }) => {
            state.ui.info(CODE, "Acknowledged.").await;
        }
        Ok(HostUiResponse::Dismissed { .. }) => {
            state.ui.info(CODE, "Dialog dismissed.").await;
        }
        Err(error) => {
            state.ui.error(CODE, error).await;
        }
    }
    false
}

/// Answer a question without adding it to the session. The journal records that a request was
/// sent.
async fn handle_btw_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "BTW";
    if arg.is_empty() {
        state
            .ui
            .warning(
                CODE,
                "What is the question? `/btw <question>` answers it without adding it to the session.",
            )
            .await;
        return false;
    }
    let Some(live) = state.active.as_mut() else {
        state.ui.warning(CODE, NO_RUNTIME).await;
        return false;
    };

    let answer = tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown_rx) => return true,
        answer = live.stack.coordinator.run_side_question(arg) => answer,
    };
    match answer {
        Ok(text) if text.trim().is_empty() => {
            state
                .ui
                .warning(CODE, "The model answered with nothing.")
                .await;
        }
        Ok(text) => state.ui.info(CODE, text).await,
        Err(error) => {
            let text = format!("The question was not answered: {}", scrub(live, &error));
            state.ui.error(CODE, text).await;
        }
    }
    false
}

/// The answer to a command that needs a model while none runs.
pub(super) const NO_RUNTIME: &str =
    "No model is running. Start one with `/provider <name>`, or see `/provider`.";

/// The text of an error without the secrets of the session.
pub(super) fn scrub(live: &LiveStackHandle, error: &impl ToString) -> String {
    scrub_with_redactor(&live.stack.redactor, &error.to_string())
}
