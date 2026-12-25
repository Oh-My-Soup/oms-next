//! Typed `WorkerRequest::Action(TuiAction)` handler for the TUI worker (`R16`).
//!
//! # Security Invariants
//! - Inline `!cmd` and `$code` actions NEVER spawn ambient unconfined host subprocesses bypassing
//!   `oms-runtime` approval, `ModeGateMiddleware`, or `denied_tools` (`R13`/`R16`).
//! - `TuiAction::HostUiResponded` is strictly routed through `UntrustedFrontendUiHandle` in
//!   `InteractiveTuiSession`; if one ever arrives on `WorkerRequest`, it is rejected fail-closed
//!   with an `R16` warning and never touches `TrustedApprovalChannel`.

use oms_contracts::{ContentBlock, MessageRole, SessionId};
use oms_frontend_tui::{
    InteractiveRuntimeUpdate, ModelPickerEntry, RewindEntry, TreeNodeEntry, TreeNodeRole, TuiAction,
};
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    actions_extra::{
        handle_complete_setup, handle_open_context_inspector, handle_reload_action,
        handle_retry_action, handle_switch_branch, handle_toggle_vim_mode,
    },
    commands::NO_RUNTIME,
    model_commands::{handle_effort_command, handle_model_command},
    session_commands::send_session_list,
    settings::config_path,
    stack_switch::SessionTarget,
    startup::{Opening, open_session},
    ui::excerpt,
};
use crate::{
    config::{ExecutionModeChoice, OmsNextConfig},
    providers::discover_provider_statuses_in,
};

/// Result of handling a [`TuiAction`] in the worker loop.
pub(super) enum ActionOutcome {
    /// Continue processing the next worker request.
    Continue,
    /// Execute a prompt turn through the worker's turn pipeline (with side-command multiplexing).
    RunPrompt(String),
    /// The TUI is shutting down.
    Ending,
}

/// Describe a session-bound [`TuiAction`] dropped because a target session failed to open, or
/// return `None` if the action should be preserved across session switches.
pub(super) fn describe_session_bound_action(action: &TuiAction) -> Option<String> {
    match action {
        TuiAction::SubmitInlineShell { command, .. } => Some(format!("!{command}")),
        TuiAction::SubmitInlineEval { code, .. } => Some(format!("${code}")),
        TuiAction::SubmitYieldQueue { text }
        | TuiAction::SubmitSteering { text }
        | TuiAction::EnqueueFollowUp { text } => Some(format!("-> {text}")),
        TuiAction::SubmitContinue => Some(".".to_owned()),
        TuiAction::RetryLastTurn => Some("(retry last turn)".to_owned()),
        TuiAction::TreeJump {
            entry_id,
            branch_id,
        } => Some(format!(
            "(tree jump entry #{entry_id}, branch {})",
            branch_id.as_u64()
        )),
        TuiAction::SwitchBranch { branch_id } => {
            Some(format!("(switch to branch {})", branch_id.as_u64()))
        }
        TuiAction::TreeLabel { entry_id, label } => {
            Some(format!("(tree label #{entry_id}: {label})"))
        }
        TuiAction::RewindTo { entry_id, .. } => Some(format!("(rewind to #{entry_id})")),
        TuiAction::PtyInput { pty_id, .. } | TuiAction::PtyResize { pty_id, .. } => {
            Some(format!("(pty `{pty_id}`)"))
        }
        TuiAction::BtwInject { text } => Some(format!("(btw inject: {text})")),
        TuiAction::BtwBranch { question, .. } => Some(format!("(btw branch: {question})")),
        TuiAction::OpenExternalEditor { .. }
        | TuiAction::Suspend
        | TuiAction::TriggerRewind
        | TuiAction::OpenAgentHub
        | TuiAction::OpenModelPicker { .. }
        | TuiAction::OpenThinkingSelector
        | TuiAction::OpenTranscriptSearch
        | TuiAction::RedrawScreen
        | TuiAction::ToggleLinkHints { .. }
        | TuiAction::ToggleThinking { .. }
        | TuiAction::CycleToolVisibility { .. }
        | TuiAction::HostUiResponded(_)
        | TuiAction::SelectModel { .. }
        | TuiAction::SelectThinkingEffort { .. }
        | TuiAction::DeleteSession { .. }
        | TuiAction::TogglePinSession { .. }
        | TuiAction::PastedSecretDecision { .. }
        | TuiAction::DequeueToComposer { .. }
        | TuiAction::ReloadConfig { .. }
        | TuiAction::OpenBranchGraph
        | TuiAction::OpenLinkBrowser
        | TuiAction::OpenLink { .. }
        | TuiAction::OpenContextInspector
        | TuiAction::ToggleVimMode { .. }
        | TuiAction::CompleteSetup(_) => None,
    }
}

/// Dispatch one typed [`TuiAction`] received over `WorkerRequest::Action`.
pub(super) async fn handle_tui_action(
    state: &mut TuiWorkerState,
    action: TuiAction,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ActionOutcome {
    match action {
        TuiAction::SubmitInlineShell {
            command,
            exclude_from_context,
        } => handle_inline_shell(state, &command, exclude_from_context).await,
        TuiAction::SubmitInlineEval {
            code,
            exclude_from_context,
        } => handle_inline_eval(state, &code, exclude_from_context).await,
        TuiAction::SubmitYieldQueue { text }
        | TuiAction::SubmitSteering { text }
        | TuiAction::EnqueueFollowUp { text }
        | TuiAction::BtwInject { text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                ActionOutcome::Continue
            } else {
                ActionOutcome::RunPrompt(trimmed.to_owned())
            }
        }
        TuiAction::DequeueToComposer { text, .. } => {
            state
                .ui
                .send(InteractiveRuntimeUpdate::ExternalEditApplied(text))
                .await;
            ActionOutcome::Continue
        }
        TuiAction::SubmitContinue => {
            if state.active.is_none() {
                state.ui.warning("CONTINUE", NO_RUNTIME).await;
                return ActionOutcome::Continue;
            }
            ActionOutcome::RunPrompt("Continue.".to_owned())
        }
        TuiAction::RetryLastTurn => handle_retry_action(state).await,
        TuiAction::OpenModelPicker { .. } | TuiAction::OpenAgentHub => {
            send_model_picker_entries(state).await;
            ActionOutcome::Continue
        }
        TuiAction::SelectModel {
            model_id,
            provider,
            persistent,
            ..
        } => handle_select_model(state, &provider, &model_id, persistent, shutdown_rx).await,
        TuiAction::SelectThinkingEffort { effort } => {
            if Box::pin(handle_effort_command(state, effort.as_str(), shutdown_rx)).await {
                ActionOutcome::Ending
            } else {
                ActionOutcome::Continue
            }
        }
        TuiAction::TriggerRewind => {
            send_rewind_entries(state).await;
            ActionOutcome::Continue
        }
        TuiAction::RewindTo {
            entry_id,
            restored_prompt,
            ..
        } => {
            state
                .ui
                .send(InteractiveRuntimeUpdate::ExternalEditApplied(
                    restored_prompt,
                ))
                .await;
            state
                .ui
                .info(
                    "REWIND",
                    format!("Restored prompt from entry #{entry_id} into the composer."),
                )
                .await;
            ActionOutcome::Continue
        }
        TuiAction::TreeJump {
            entry_id,
            branch_id,
        } => {
            let Some((session_id, current_branch)) = state.open_session() else {
                state.ui.warning("TREE", "No session is open yet.").await;
                return ActionOutcome::Continue;
            };
            if branch_id == current_branch {
                state
                    .ui
                    .info(
                        "TREE",
                        format!(
                            "Already on branch {} (entry #{entry_id}).",
                            branch_id.as_u64()
                        ),
                    )
                    .await;
                return ActionOutcome::Continue;
            }
            let target = SessionTarget::Existing {
                session_id,
                branch_id,
            };
            match open_session(state, target, "TREE", shutdown_rx).await {
                Opening::ShuttingDown => ActionOutcome::Ending,
                Opening::Running | Opening::HistoryOnly => {
                    state
                        .ui
                        .success(
                            "TREE",
                            format!(
                                "Switched to branch {} at entry #{entry_id}.",
                                branch_id.as_u64()
                            ),
                        )
                        .await;
                    send_tree_nodes(state).await;
                    ActionOutcome::Continue
                }
                Opening::Failed => ActionOutcome::Continue,
            }
        }
        TuiAction::TreeLabel { entry_id, label } => {
            let trimmed = label.trim();
            if trimmed.is_empty() {
                state.tree_labels.remove(&entry_id);
                state
                    .ui
                    .info("TREE", format!("Cleared label on entry #{entry_id}."))
                    .await;
            } else {
                state.tree_labels.insert(entry_id, trimmed.to_owned());
                state
                    .ui
                    .success("TREE", format!("Labeled entry #{entry_id} as `{trimmed}`."))
                    .await;
            }
            send_tree_nodes(state).await;
            ActionOutcome::Continue
        }
        TuiAction::DeleteSession { session_id } => {
            handle_delete_session_action(state, session_id).await;
            ActionOutcome::Continue
        }
        TuiAction::TogglePinSession { session_id, pinned } => {
            if pinned {
                state.pinned_sessions.insert(session_id);
            } else {
                state.pinned_sessions.remove(&session_id);
            }
            let verb = if pinned { "Pinned" } else { "Unpinned" };
            state
                .ui
                .info(
                    "SESSION",
                    format!("{verb} session #{}.", session_id.as_u64()),
                )
                .await;
            let _ = send_session_list(state).await;
            ActionOutcome::Continue
        }
        TuiAction::PtyInput { pty_id, .. } | TuiAction::PtyResize { pty_id, .. } => {
            state
                .ui
                .warning(
                    "PTY",
                    format!("No interactive PTY console `{pty_id}` is attached in this worker."),
                )
                .await;
            ActionOutcome::Continue
        }
        TuiAction::PastedSecretDecision {
            detected_kind,
            allow_paste,
        } => {
            let outcome = if allow_paste {
                "allowed into composer"
            } else {
                "blocked from composer"
            };
            state
                .ui
                .info(
                    "SECURITY",
                    format!("Pasted secret guard ({detected_kind}): {outcome}."),
                )
                .await;
            ActionOutcome::Continue
        }
        TuiAction::HostUiResponded(_) => {
            // R16 defense-in-depth: HostUi responses MUST travel strictly through
            // UntrustedFrontendUiHandle and are never accepted on WorkerRequest.
            state
                .ui
                .warning(
                    "SECURITY",
                    "Rejected HostUiResponse on worker queue (R16: must route via UntrustedFrontendUiHandle).",
                )
                .await;
            ActionOutcome::Continue
        }
        TuiAction::OpenExternalEditor { .. } => {
            state
                .ui
                .info(
                    "EDITOR",
                    "External editor (`Ctrl+G`) is handled directly by an interactive TTY session.",
                )
                .await;
            ActionOutcome::Continue
        }
        TuiAction::ReloadConfig { mode } => {
            Box::pin(handle_reload_action(state, mode, shutdown_rx)).await
        }
        TuiAction::OpenBranchGraph => {
            send_tree_nodes(state).await;
            ActionOutcome::Continue
        }
        TuiAction::SwitchBranch { branch_id } => {
            Box::pin(handle_switch_branch(state, branch_id, shutdown_rx)).await
        }
        TuiAction::OpenLink { url, label } => {
            let clean_url = oms_admin::terminal_text::clean_terminal_text(&url);
            let clean_label = oms_admin::terminal_text::clean_terminal_text(&label);
            state
                .ui
                .info("LINK", format!("{clean_label}: {clean_url}"))
                .await;
            ActionOutcome::Continue
        }
        TuiAction::OpenContextInspector => handle_open_context_inspector(state).await,
        TuiAction::BtwBranch { question, answer } => {
            let combined = format!(
                "Follow up from side note.\nQuestion: {}\nAnswer: {}",
                question.trim(),
                answer.trim()
            );
            ActionOutcome::RunPrompt(combined)
        }
        TuiAction::ToggleVimMode { enabled } => handle_toggle_vim_mode(state, enabled).await,
        TuiAction::CompleteSetup(result) => handle_complete_setup(state, result).await,
        TuiAction::Suspend
        | TuiAction::OpenThinkingSelector
        | TuiAction::OpenTranscriptSearch
        | TuiAction::OpenLinkBrowser
        | TuiAction::RedrawScreen
        | TuiAction::ToggleLinkHints { .. }
        | TuiAction::ToggleThinking { .. }
        | TuiAction::CycleToolVisibility { .. } => ActionOutcome::Continue,
    }
}

fn is_shell_denied(state: &TuiWorkerState) -> bool {
    state
        .cfg
        .denied_tools
        .iter()
        .any(|name| name.trim().eq_ignore_ascii_case("shell"))
}

async fn handle_inline_shell(
    state: &TuiWorkerState,
    command: &str,
    exclude_from_context: bool,
) -> ActionOutcome {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return ActionOutcome::Continue;
    }
    if state.mode() != ExecutionModeChoice::Normal {
        state
            .ui
            .warning(
                "SHELL",
                format!(
                    "Inline shell execution is disabled in `{}` mode (R13).",
                    state.mode().as_str()
                ),
            )
            .await;
        return ActionOutcome::Continue;
    }
    if is_shell_denied(state) {
        state
            .ui
            .warning(
                "SHELL",
                "Inline shell execution is blocked because `shell` is listed in `denied_tools`.",
            )
            .await;
        return ActionOutcome::Continue;
    }
    if exclude_from_context {
        state
            .ui
            .warning(
                "SHELL",
                "Context-excluded `!!` shell execution is disabled so every command runs under OMS confinement and R16 approval; use `!<command>` inside a session turn.",
            )
            .await;
        return ActionOutcome::Continue;
    }
    if state.active.is_none() {
        state.ui.warning("SHELL", NO_RUNTIME).await;
        return ActionOutcome::Continue;
    }
    ActionOutcome::RunPrompt(format!(
        "Run the following shell command using the `shell` tool and report its output verbatim:\n```sh\n{trimmed}\n```"
    ))
}

async fn handle_inline_eval(
    state: &TuiWorkerState,
    code: &str,
    exclude_from_context: bool,
) -> ActionOutcome {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return ActionOutcome::Continue;
    }
    if state.mode() != ExecutionModeChoice::Normal {
        state
            .ui
            .warning(
                "EVAL",
                format!(
                    "Inline evaluation is disabled in `{}` mode (R13).",
                    state.mode().as_str()
                ),
            )
            .await;
        return ActionOutcome::Continue;
    }
    if is_shell_denied(state) {
        state
            .ui
            .warning(
                "EVAL",
                "Inline evaluation is blocked because `shell` is listed in `denied_tools`.",
            )
            .await;
        return ActionOutcome::Continue;
    }
    if exclude_from_context {
        state
            .ui
            .warning(
                "EVAL",
                "Context-excluded `$$` evaluation is disabled so every command runs under OMS confinement and R16 approval; use `$<code>` inside a session turn.",
            )
            .await;
        return ActionOutcome::Continue;
    }
    if state.active.is_none() {
        state.ui.warning("EVAL", NO_RUNTIME).await;
        return ActionOutcome::Continue;
    }
    ActionOutcome::RunPrompt(format!(
        "Evaluate the following snippet using an authorized confined tool and report the result:\n```\n{trimmed}\n```"
    ))
}

async fn handle_select_model(
    state: &mut TuiWorkerState,
    provider: &str,
    model_id: &str,
    persistent: bool,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> ActionOutcome {
    let target = if provider.trim().is_empty() {
        model_id.trim().to_owned()
    } else {
        format!("{}/{}", provider.trim(), model_id.trim())
    };
    if target.is_empty() {
        return ActionOutcome::Continue;
    }
    let is_ending = Box::pin(handle_model_command(state, &target, shutdown_rx)).await;
    if is_ending {
        return ActionOutcome::Ending;
    }
    if persistent {
        if let Some(path) = config_path(state) {
            match OmsNextConfig::load_from_path(&path) {
                Ok(mut saved) => {
                    if !provider.trim().is_empty() {
                        saved.default_provider = Some(provider.trim().to_owned());
                    }
                    saved.default_model = Some(model_id.trim().to_owned());
                    match saved.save_to_path(&path) {
                        Ok(()) => {
                            state
                                .cfg
                                .default_provider
                                .clone_from(&saved.default_provider);
                            state.cfg.default_model.clone_from(&saved.default_model);
                        }
                        Err(error) => {
                            state
                                .ui
                                .warning(
                                    "MODEL",
                                    format!("Switched model for this run, but failed saving config: {error}"),
                                )
                                .await;
                        }
                    }
                }
                Err(error) => {
                    state
                        .ui
                        .warning(
                            "MODEL",
                            format!(
                                "Switched model for this run, but failed reading config: {error}"
                            ),
                        )
                        .await;
                }
            }
        }
    }
    ActionOutcome::Continue
}

/// Populate the TUI Model Picker/Hub overlay with compiled/ready provider default models.
pub(super) async fn send_model_picker_entries(state: &TuiWorkerState) {
    let active_pair = state.active.as_ref().map(|live| {
        (
            live.stack.provider_spec.provider_id.as_str(),
            live.stack.provider_spec.model_id.as_str(),
        )
    });
    let statuses = discover_provider_statuses_in(
        state.opts.oms_agent_dir.as_deref(),
        Some(&state.opts.data_dir),
    );
    let mut entries: Vec<ModelPickerEntry> = statuses
        .into_iter()
        .filter(|status| status.compiled)
        .map(|status| {
            let provider_name = status.kind.as_str().to_owned();
            let is_active = active_pair.is_some_and(|(prov, model)| {
                prov == provider_name && model == status.default_model
            });
            ModelPickerEntry {
                display_name: format!("{provider_name}/{}", status.default_model),
                model_id: status.default_model,
                provider: provider_name,
                context_window: status.kind.default_context_window(),
                input_cost_per_million: None,
                output_cost_per_million: None,
                supports_thinking: true,
                supports_vision: true,
                assigned_roles: Vec::new(),
                is_active,
            }
        })
        .collect();
    if let Some(live) = &state.active {
        let spec = &live.stack.provider_spec;
        if !entries
            .iter()
            .any(|entry| entry.provider == spec.provider_id && entry.model_id == spec.model_id)
        {
            entries.insert(
                0,
                ModelPickerEntry {
                    model_id: spec.model_id.clone(),
                    display_name: spec.display_name.clone(),
                    provider: spec.provider_id.clone(),
                    context_window: spec.context_window_tokens,
                    input_cost_per_million: None,
                    output_cost_per_million: None,
                    supports_thinking: true,
                    supports_vision: true,
                    assigned_roles: Vec::new(),
                    is_active: true,
                },
            );
        }
    }
    state
        .ui
        .send(InteractiveRuntimeUpdate::Models(entries))
        .await;
}

/// Populate the TUI `/rewind` overlay from the active session transcript.
pub(super) async fn send_rewind_entries(state: &TuiWorkerState) {
    let entries: Vec<RewindEntry> = match &state.active {
        Some(live) => live
            .stack
            .coordinator
            .transcript()
            .iter()
            .filter(|msg| msg.role == MessageRole::User)
            .rev()
            .map(|msg| {
                let prompt_text = msg
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let summary = excerpt(&prompt_text, 80);
                RewindEntry {
                    entry_id: msg.entry_id,
                    turn_id: msg.turn_id,
                    prompt_text,
                    attachments: Vec::new(),
                    summary,
                    timestamp_ms: msg.created_at_unix_ms,
                }
            })
            .collect(),
        None => Vec::new(),
    };
    state
        .ui
        .send(InteractiveRuntimeUpdate::RewindPoints(entries))
        .await;
}

/// Populate the TUI `/tree` overlay from the active session transcript.
pub(super) async fn send_tree_nodes(state: &TuiWorkerState) {
    let Some(live) = &state.active else {
        return;
    };
    let branch_id = live.stack.branch_id;
    let transcript = live.stack.coordinator.transcript();
    let last_id = transcript.last().map(|msg| msg.entry_id);
    let nodes: Vec<TreeNodeEntry> = transcript
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            let text = msg
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");
            let role = match msg.role {
                MessageRole::User => TreeNodeRole::User,
                MessageRole::Assistant => TreeNodeRole::Assistant,
                MessageRole::Tool => TreeNodeRole::Tool,
                MessageRole::System | MessageRole::Developer => TreeNodeRole::BranchPoint,
            };
            TreeNodeEntry {
                entry_id: msg.entry_id,
                parent_entry_id: msg.parent_entry_id,
                branch_id,
                depth: idx.min(64),
                role,
                summary: excerpt(&text, 72),
                label: state.tree_labels.get(&msg.entry_id).cloned(),
                is_current: last_id == Some(msg.entry_id),
                timestamp_ms: msg.created_at_unix_ms,
            }
        })
        .collect();
    state
        .ui
        .send(InteractiveRuntimeUpdate::TreeNodes(nodes))
        .await;
}

async fn handle_delete_session_action(state: &TuiWorkerState, session_id: SessionId) {
    if state
        .open_session()
        .is_some_and(|(active_id, _)| active_id == session_id)
    {
        state
            .ui
            .warning(
                "SESSION",
                format!(
                    "Cannot delete active session #{}; switch to another session first.",
                    session_id.as_u64()
                ),
            )
            .await;
        return;
    }
    state
        .ui
        .info(
            "SESSION",
            format!(
                "Session #{} deletion is disabled from the picker to preserve the durable WAL audit log.",
                session_id.as_u64()
            ),
        )
        .await;
}

#[cfg(feature = "provider-ollama")]
#[cfg(test)]
mod tests {
    use oms_contracts::HostUiResponse;
    use oms_frontend_tui::{NoticeLevel, ThinkingEffort};

    use super::*;
    use crate::tui::test_worker::{TestWorker, notices};

    // Verifies R13 inline-shell policy boundaries and R16 host-UI channel isolation.
    #[tokio::test]
    async fn inline_shell_and_worker_host_ui_actions_enforce_policy_and_channel_isolation() {
        let mut worker = TestWorker::new("tui-actions");
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        // R16: HostUiResponded must never be accepted over WorkerRequest::Action.
        let outcome = handle_tui_action(
            &mut worker.state,
            TuiAction::HostUiResponded(HostUiResponse::Acknowledged {
                request_id: "forged-1".to_owned(),
            }),
            &mut shutdown_rx,
        )
        .await;
        assert!(matches!(outcome, ActionOutcome::Continue));
        let received = notices(worker.updates());
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].level, NoticeLevel::Warning);
        assert!(received[0].message.contains("R16"), "{received:?}");

        // R13: Inline shell blocked when `shell` is in `denied_tools`.
        worker.state.cfg.denied_tools = vec!["shell".to_owned()];
        let outcome = handle_tui_action(
            &mut worker.state,
            TuiAction::SubmitInlineShell {
                command: "echo hi".to_owned(),
                exclude_from_context: false,
            },
            &mut shutdown_rx,
        )
        .await;
        assert!(matches!(outcome, ActionOutcome::Continue));
        let received = notices(worker.updates());
        assert!(
            received
                .iter()
                .any(|notice| notice.message.contains("denied_tools")),
            "{received:?}"
        );

        // R13: Inline shell blocked in `plan` mode.
        worker.state.cfg.denied_tools.clear();
        worker.state.opts.mode_override = Some(ExecutionModeChoice::Plan);
        let outcome = handle_tui_action(
            &mut worker.state,
            TuiAction::SubmitInlineShell {
                command: "echo hi".to_owned(),
                exclude_from_context: false,
            },
            &mut shutdown_rx,
        )
        .await;
        assert!(matches!(outcome, ActionOutcome::Continue));
        let received = notices(worker.updates());
        assert!(
            received
                .iter()
                .any(|notice| notice.message.contains("plan")),
            "{received:?}"
        );

        // SelectThinkingEffort updates current effort cleanly.
        let outcome = handle_tui_action(
            &mut worker.state,
            TuiAction::SelectThinkingEffort {
                effort: ThinkingEffort::Medium,
            },
            &mut shutdown_rx,
        )
        .await;
        assert!(matches!(outcome, ActionOutcome::Continue));
        assert_eq!(worker.state.current_effort, ThinkingEffort::Medium);

        // OpenModelPicker publishes compiled model entries to the UI.
        let _ = worker.updates();
        let outcome = handle_tui_action(
            &mut worker.state,
            TuiAction::OpenModelPicker { persistent: false },
            &mut shutdown_rx,
        )
        .await;
        assert!(matches!(outcome, ActionOutcome::Continue));
        assert!(worker.updates().iter().any(
            |update| matches!(update, InteractiveRuntimeUpdate::Models(list) if !list.is_empty())
        ));

        worker.close().await;
    }

    #[tokio::test]
    async fn session_pin_orders_session_list_and_session_switches_clear_prompt_and_tree_labels() {
        let mut worker = TestWorker::new("tui-session-state");
        worker.start().await;
        let first_session = worker.stack().session_id;
        worker.prompt("first prompt").await;
        worker.state.last_user_prompt = Some("first prompt".to_owned());
        worker.state.tree_labels.insert(1, "root".to_owned());

        // Switching via `/new` clears `last_user_prompt` and `tree_labels`.
        worker.run("/new").await;
        let second_session = worker.stack().session_id;
        assert_ne!(first_session, second_session);
        assert_eq!(worker.state.last_user_prompt, None);
        assert!(worker.state.tree_labels.is_empty());

        worker.prompt("second prompt").await;
        worker.state.last_user_prompt = Some("second prompt".to_owned());
        worker.state.tree_labels.insert(2, "second".to_owned());

        // Pinning the older session moves it to the top of `send_session_list`.
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let _ = worker.updates();
        let outcome = handle_tui_action(
            &mut worker.state,
            TuiAction::TogglePinSession {
                session_id: first_session,
                pinned: true,
            },
            &mut shutdown_rx,
        )
        .await;
        assert!(matches!(outcome, ActionOutcome::Continue));
        let listed_ids: Vec<SessionId> = worker
            .updates()
            .into_iter()
            .find_map(|update| match update {
                InteractiveRuntimeUpdate::Sessions { sessions, .. } => {
                    Some(sessions.into_iter().map(|entry| entry.session_id).collect())
                }
                _ => None,
            })
            .expect("expected Sessions update after TogglePinSession");
        assert_eq!(listed_ids.first().copied(), Some(first_session));

        // Switching via `/resume` clears `last_user_prompt` and `tree_labels`.
        worker
            .run(&format!("/resume {}", first_session.as_u64()))
            .await;
        assert_eq!(worker.state.last_user_prompt, None);
        assert!(worker.state.tree_labels.is_empty());

        // Switching via `/fork` clears `last_user_prompt` and `tree_labels`.
        worker.state.last_user_prompt = Some("stale".to_owned());
        worker.state.tree_labels.insert(3, "stale".to_owned());
        worker.run("/fork").await;
        assert_eq!(worker.state.last_user_prompt, None);
        assert!(worker.state.tree_labels.is_empty());

        // Switching via `TreeJump` to another branch clears `last_user_prompt` and `tree_labels`.
        worker.run("/branch new").await;
        let new_branch = worker.stack().branch_id;
        let orig_branch = oms_contracts::BranchId::initial();
        assert_ne!(new_branch, orig_branch);
        worker.state.last_user_prompt = Some("on-new-branch".to_owned());
        worker
            .state
            .tree_labels
            .insert(4, "branch-label".to_owned());
        let outcome = handle_tui_action(
            &mut worker.state,
            TuiAction::TreeJump {
                entry_id: 1,
                branch_id: orig_branch,
            },
            &mut shutdown_rx,
        )
        .await;
        assert!(matches!(outcome, ActionOutcome::Continue));
        assert_eq!(worker.state.last_user_prompt, None);
        assert!(worker.state.tree_labels.is_empty());

        worker.close().await;
    }

    #[tokio::test]
    async fn worker_ask_command_dispatches_through_retained_host_ui_broker() {
        use oms_contracts::EngineEvent;

        let worker = TestWorker::new("tui-ask-broker");
        let (dir, mut state, mut updates) = worker.into_parts();
        let broker = std::sync::Arc::clone(state.host_ui.broker());
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let responder = tokio::spawn(async move {
            while let Some(update) = updates.recv().await {
                if let InteractiveRuntimeUpdate::Engine(EngineEvent::HostUiRequested(req)) = update
                {
                    let req_id = oms_frontend_tui::request_id_of(&req).to_owned();
                    assert!(broker.deliver(HostUiResponse::InputProvided {
                        request_id: req_id,
                        value: "approved-label".to_owned(),
                    }));
                    break;
                }
            }
            updates
        });

        let ending = crate::tui::commands::handle_runtime_command(
            &mut state,
            "/ask Enter label",
            &mut shutdown_rx,
        )
        .await;
        assert!(!ending);
        let mut updates = responder.await.unwrap();
        let seen = notices(std::iter::from_fn(|| updates.try_recv().ok()).collect());
        assert!(
            seen.iter()
                .any(|notice| notice.code == "ASK" && notice.message.contains("approved-label")),
            "{seen:?}"
        );

        crate::tui::live_stack::teardown_live_stack(state.active.take()).await;
        drop(state);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
